//! a job step's marks on stderr, and a counted step's cgroup of its own, which the step's own
//! process makes under the job's cgroup, moves into, empties, reads and removes.

use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

use shikumi_contract::Text;

use super::*;

/// what begins every step cgroup's directory name under the job's cgroup, which tells it from any
/// other cgroup made there.
pub const STEP_DIR_PREFIX: &str = "shikumi-step-";

/// the variable the recorder gives its command: the job's cgroup's path under the cgroup v2
/// mount, which a counted step's cgroup is made in, or empty for a record with no job cgroup. a
/// process without it isn't under a recorder.
pub const JOB_CGROUP_VAR: &str = "SHIKUMI_CORES_JOB_CGROUP";

/// how many rounds a step's end moves the processes left in its cgroup out before it gives up on
/// emptying it: each round moves every process listed, so only a tree that forks faster than it's
/// moved outlasts them.
const EMPTY_ROUNDS: usize = 100;

/// how many directory names a step tries after the one it wanted was taken.
const MAKE_TRIES: usize = 1000;

/// how many bytes of a step's name its cgroup's directory name carries, for a reader of the
/// cgroup tree; the pid and counter before it are what keep it unique.
const SLUG_BYTES: usize = 40;

/// the job's cgroup a recorder named in [`JOB_CGROUP_VAR`], as a counted step reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobVar(String);

impl JobVar {
    /// none for a process that isn't under a recorder.
    pub fn from_env() -> Option<Self> {
        std::env::var_os(JOB_CGROUP_VAR).map(|value| Self(value.to_string_lossy().into_owned()))
    }
}

/// `cores step`: runs `command` as a counted step named `name` and returns how it exited. under no
/// recorder it runs uncounted, saying so on one line.
pub fn step(name: String, command: &[String]) -> Result<Exit, String> {
    let name = Text::new(name).map_err(|e| format!("a step's name {e}"))?;
    let (program, args) = command
        .split_first()
        .ok_or("a step needs a command to run")?;
    let marked = match JobVar::from_env() {
        Some(job) => {
            let marked = Marked::counted(name, &job);
            if let Some(reason) = marked.uncounted() {
                say(format_args!(
                    "cores step: {} runs uncounted: {reason}",
                    marked.name
                ));
            }
            Some(marked)
        }
        None => {
            say(format_args!(
                "cores step: not under `cores record`, so {name} runs uncounted"
            ));
            None
        }
    };
    let status = Command::new(program).args(args).status();
    // the step ends before a failure to start is reported, so its cgroup is never left behind.
    drop(marked);
    Ok(Exit::from(
        status.map_err(|e| format!("running {program}: {e}"))?,
    ))
}

/// a job step of this process's, marked started when it's made and ended when it's dropped, so a
/// step a failure cuts short still ends where the failure did.
#[derive(Debug)]
#[must_use = "a step ends when its mark is dropped"]
pub struct Marked {
    name: Text,
    state: MarkState,
}

#[derive(Debug)]
enum MarkState {
    /// a mark alone, counting nothing.
    Mark,
    Counting(Counting),
    /// a counted step that runs where its process was, its start mark having said why.
    Uncounted(Uncounted),
    Ended,
}

/// a counted step's cgroup, as full paths, while this process runs in it.
#[derive(Debug)]
struct Counting {
    job: std::path::PathBuf,
    step: std::path::PathBuf,
    dir: Text,
}

impl Marked {
    pub fn start(name: Text) -> Self {
        Self::mark(name, None)
    }

    /// a flush step, whose start mark carries what the kernel had yet to write as it began.
    pub fn flushing(name: Text, writeback: Writeback) -> Self {
        Self::mark(name, Some(writeback))
    }

    fn mark(name: Text, writeback: Option<Writeback>) -> Self {
        emit(&StepMark {
            edge: Edge::Start,
            name: name.clone(),
            cgroup: None,
            writeback,
        });
        Self {
            name,
            state: MarkState::Mark,
        }
    }

    /// a step counted in a cgroup of its own under `job`'s: this whole process moves into it, so
    /// everything it starts until the mark is dropped runs there, and moves back at the end. where
    /// the cgroup can't be made or used, the step runs where the process is, and its start mark
    /// says why. a step's processes that outlive it are moved to the job's cgroup at its end.
    pub fn counted(name: Text, job: &JobVar) -> Self {
        let (state, cgroup) = match enter(job, &name, &NEXT_STEP) {
            Ok(counting) => {
                let made = StepCgroup::Made {
                    dir: counting.dir.clone(),
                };
                (MarkState::Counting(counting), made)
            }
            Err(reason) => (
                MarkState::Uncounted(reason.clone()),
                StepCgroup::Uncounted { dir: None, reason },
            ),
        };
        emit(&StepMark {
            edge: Edge::Start,
            name: name.clone(),
            cgroup: Some(cgroup),
            writeback: None,
        });
        Self { name, state }
    }

    /// why a counted step runs uncounted, if it does.
    pub fn uncounted(&self) -> Option<&Uncounted> {
        match &self.state {
            MarkState::Uncounted(reason) => Some(reason),
            MarkState::Mark | MarkState::Counting(_) | MarkState::Ended => None,
        }
    }

    /// ends the step on this thread, a counted one through [`close`], and returns what the end
    /// mark said of its cgroup: none for a mark alone, an uncounted step or one already ended.
    fn end(&mut self) -> Option<StepCgroup> {
        match std::mem::replace(&mut self.state, MarkState::Ended) {
            MarkState::Ended => None,
            MarkState::Mark | MarkState::Uncounted(_) => {
                emit(&StepMark {
                    edge: Edge::End,
                    name: self.name.clone(),
                    cgroup: None,
                    writeback: None,
                });
                None
            }
            MarkState::Counting(counting) => Some(close(&self.name, &counting)),
        }
    }

    /// ends the step on this thread, which a caller on an async runtime runs on its blocking
    /// pool, since a counted step's end moves processes between cgroups.
    pub fn finish(mut self) {
        self.end();
    }
}

impl Drop for Marked {
    /// a counted step dropped on an async runtime's thread, as an error or a cancel cuts one
    /// short, would block that thread on its cgroup moves, so its end goes to the runtime's
    /// blocking pool. dropping the runtime waits for that job, and one the runtime never starts
    /// still ends the step as it's dropped, through [`Ending`].
    fn drop(&mut self) {
        if matches!(self.state, MarkState::Counting(_))
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let MarkState::Counting(counting) =
                std::mem::replace(&mut self.state, MarkState::Ended)
            else {
                unreachable!("the state was just matched as counting")
            };
            let ending = Ending {
                name: self.name.clone(),
                counting: Some(counting),
            };
            drop(shikumi_parallel::start_blocking(move || drop(ending)));
            return;
        }
        self.end();
    }
}

/// a counted step's end handed off by [`Marked`]'s drop, which closes the step as it's dropped,
/// wherever that is, and never hands it on again.
struct Ending {
    name: Text,
    counting: Option<Counting>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        if let Some(counting) = self.counting.take() {
            close(&self.name, &counting);
        }
    }
}

/// a counted step's end: its process leaves its cgroup, every process left in it is moved to the
/// job's, the empty cgroup is read, the end mark carries that read, and only then is the cgroup
/// removed, so the read is the last CPU it ever counts.
fn close(name: &Text, counting: &Counting) -> StepCgroup {
    let cgroup = leave(counting);
    emit(&StepMark {
        edge: Edge::End,
        name: name.clone(),
        cgroup: Some(cgroup.clone()),
        writeback: None,
    });
    // a cgroup that couldn't be emptied stays for the processes in it.
    let emptied = !matches!(
        cgroup,
        StepCgroup::Uncounted {
            reason: Uncounted::NotEmptied { .. },
            ..
        }
    );
    if emptied && let Err(e) = std::fs::remove_dir(&counting.step) {
        say(format_args!(
            "cores step: {} stays: {e}",
            counting.step.display()
        ));
    }
    cgroup
}

/// the counter every step cgroup this process makes takes its number from.
static NEXT_STEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// makes the step's cgroup under `job`'s and moves this process into it, or says why not.
fn enter(
    job: &JobVar,
    name: &Text,
    next: &std::sync::atomic::AtomicU64,
) -> Result<Counting, Uncounted> {
    let path = job.0.as_str();
    if path.is_empty() {
        return Err(Uncounted::NoJobCgroup);
    }
    if path == "/" {
        return Err(Uncounted::JobIsRoot);
    }
    // a step whose process is elsewhere, inside another step's cgroup above all, stays there:
    // moving it out would take its CPU from the cgroup that holds it.
    let own = own_cgroup().map_err(|error| Uncounted::OutsideJob { at: error })?;
    if own != path {
        return Err(Uncounted::OutsideJob {
            at: Text::new(own).expect("a cgroup path starts with a slash"),
        });
    }
    let job_dir = std::path::PathBuf::from(format!("{CGROUP_ROOT}{path}"));
    let (dir, step) = make_step_dir(&job_dir, name.as_str(), next).map_err(|e| {
        let error = reason_text(format!("making a cgroup in {}: {e}", job_dir.display()));
        match e.raw_os_error() {
            Some(libc::EROFS) => Uncounted::ReadOnly { error },
            Some(libc::EACCES | libc::EPERM) => Uncounted::PermissionDenied { error },
            _ => Uncounted::MakeFailed { error },
        }
    })?;
    if let Err(e) = move_into(&step, &std::process::id()) {
        let _ = std::fs::remove_dir(&step);
        return Err(Uncounted::MoveRefused {
            error: reason_text(format!("writing {}/cgroup.procs: {e}", step.display())),
        });
    }
    Ok(Counting {
        job: job_dir,
        step,
        dir,
    })
}

/// takes this process out of its step's cgroup, and everything else left in it, then reads it.
fn leave(counting: &Counting) -> StepCgroup {
    let uncounted = |reason| StepCgroup::Uncounted {
        dir: Some(counting.dir.clone()),
        reason,
    };
    if let Err(error) = empty(counting) {
        return uncounted(Uncounted::NotEmptied {
            error: reason_text(error),
        });
    }
    let stat = counting.step.join("cpu.stat");
    match std::fs::read(&stat) {
        Ok(body) => match usage_usec(&body) {
            Some(usage_usec) => StepCgroup::Read {
                dir: counting.dir.clone(),
                usage_usec,
            },
            None => uncounted(Uncounted::ReadFailed {
                error: reason_text(format!("{} has no usage_usec line", stat.display())),
            }),
        },
        Err(e) => uncounted(Uncounted::ReadFailed {
            error: reason_text(format!("reading {}: {e}", stat.display())),
        }),
    }
}

/// moves this process, then every process still listed in the step's cgroup, to the job's.
fn empty(counting: &Counting) -> Result<(), String> {
    let back = |pid: &dyn std::fmt::Display| {
        move_into(&counting.job, pid).map_err(|e| {
            format!(
                "writing {pid} to {}/cgroup.procs: {e}",
                counting.job.display()
            )
        })
    };
    back(&std::process::id())?;
    let procs = counting.step.join("cgroup.procs");
    let emptied = drain(
        || std::fs::read_to_string(&procs).map_err(|e| format!("reading {}: {e}", procs.display())),
        |pid| match back(&pid) {
            // a process that exited since the listing is out already.
            Err(_) if !Path::new(&format!("/proc/{pid}")).exists() => Ok(()),
            moved => moved,
        },
    )?;
    match emptied {
        true => Ok(()),
        false => Err(format!(
            "processes were still listed in {} after {EMPTY_ROUNDS} rounds of moving them out",
            procs.display()
        )),
    }
}

/// moves out every process `listed` names, round after round, and says whether a listing came
/// back empty within [`EMPTY_ROUNDS`] rounds.
fn drain(
    mut listed: impl FnMut() -> Result<String, String>,
    mut move_out: impl FnMut(&str) -> Result<(), String>,
) -> Result<bool, String> {
    for _ in 0..EMPTY_ROUNDS {
        let pids = listed()?;
        if pids.trim().is_empty() {
            return Ok(true);
        }
        for pid in pids.split_whitespace() {
            move_out(pid)?;
        }
    }
    // the last round's moves may have emptied it.
    Ok(listed()?.trim().is_empty())
}

/// moves process `pid` into the cgroup at `dir`, in one write: cgroup v2 moves every thread of
/// the process together.
fn move_into(dir: &Path, pid: &dyn std::fmt::Display) -> io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("cgroup.procs"))?
        .write_all(pid.to_string().as_bytes())
}

/// this process's cgroup v2 path, or why it can't be read.
fn own_cgroup() -> Result<String, Text> {
    let body = std::fs::read("/proc/self/cgroup")
        .map_err(|e| reason_text(format!("/proc/self/cgroup can't be read: {e}")))?;
    cgroup_path(&body)
        .map(str::to_owned)
        .ok_or_else(|| reason_text("/proc/self/cgroup has no cgroup v2 line".to_owned()))
}

fn reason_text(reason: String) -> Text {
    Text::new(reason).expect("a reason is never blank")
}

/// makes a step cgroup's directory under `parent`, named by [`step_dir_name`] with the next
/// number from `next`; a name already taken, by a process that had this one's pid before, or by
/// anything else, is passed over, so two steps never share a cgroup.
fn make_step_dir(
    parent: &Path,
    name: &str,
    next: &std::sync::atomic::AtomicU64,
) -> io::Result<(Text, std::path::PathBuf)> {
    let pid = std::process::id();
    let mut tries = 0;
    loop {
        let dir = step_dir_name(
            pid,
            next.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            name,
        );
        let path = parent.join(&dir);
        match std::fs::create_dir(&path) {
            Ok(()) => {
                return Ok((
                    Text::new(dir).expect("a step's directory name isn't blank"),
                    path,
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < MAKE_TRIES => tries += 1,
            Err(e) => return Err(e),
        }
    }
}

/// a step cgroup's directory name: [`STEP_DIR_PREFIX`], the making process's pid and its number
/// for the step, then up to [`SLUG_BYTES`] of the step's name in lowercase ASCII letters and
/// digits, every other run of characters a single `-`. pid and number are digits alone, so they
/// read back from the name whatever the step's name holds, and the name is never `.` or `..`,
/// never holds a `/` or a newline, and fits a cgroup's name.
fn step_dir_name(pid: u32, number: u64, name: &str) -> String {
    let mut dir = format!("{STEP_DIR_PREFIX}{pid}-{number}");
    let mut slug = String::new();
    for c in name.chars() {
        if slug.len() >= SLUG_BYTES {
            break;
        }
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_end_matches('-');
    if !slug.is_empty() {
        dir.push('-');
        dir.push_str(slug);
    }
    dir
}

/// writes `mark` on stderr in one write, so another thread's line can't land inside it. a mark
/// that can't be written is lost rather than failing the work it marks.
fn emit(mark: &StepMark) {
    to_stderr(&mark.line());
}

/// one line of a bar's or a step's own on stderr, written as its marks are.
pub(crate) fn say(line: std::fmt::Arguments<'_>) {
    to_stderr(&format!("{line}\n"));
}

/// writes `text` to stderr whether or not anything still reads it. `eprintln!` panics on a stderr
/// whose reader is gone, as a bar piped into a reader that stopped early has, and a bar that
/// panics mid-round ends before its rounds' close deletes what they added.
fn to_stderr(text: &str) {
    let _ = io::stderr().lock().write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Read;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;
    use crate::cores::fixtures::*;

    // a step whose job cgroup is missing, the root, or not where its process is runs uncounted,
    // and says which.
    #[test]
    fn a_step_without_a_job_cgroup_it_can_use_says_why() {
        let name = Text::new("s").unwrap();
        let next = std::sync::atomic::AtomicU64::new(0);
        let enter = |job: &str| enter(&JobVar(job.to_owned()), &name, &next).map(|_| ());
        assert_eq!(enter(""), Err(Uncounted::NoJobCgroup));
        assert_eq!(enter("/"), Err(Uncounted::JobIsRoot));
        assert!(matches!(
            enter("/no/such/job.scope"),
            Err(Uncounted::OutsideJob { .. })
        ));
        // a record without a job cgroup can't name a step's.
        let lines = vec![
            Line::Header(header()),
            counted(1, Edge::Start, "s", made("shikumi-step-1-0-s")),
            end_at(1),
        ];
        assert!(Record::from_lines(lines).is_err_and(|e| e.contains("names a step cgroup")));
    }

    // a step's cgroup's name is the same safe shape whatever the step is called, two steps never
    // get the same one, and a name already taken is passed over.
    #[test]
    fn a_step_s_cgroup_name_is_unique_and_safe_whatever_the_step_is_called() {
        let long = "x".repeat(300);
        let names = [
            "",
            " ",
            "a/b",
            "../..",
            ".",
            "\n\0",
            "cgroup.procs",
            "cpu.stat",
            long.as_str(),
            "Round 3 build cold cargo",
            "日本語",
            "---",
            "1-2-3",
        ];
        let mut seen = std::collections::HashSet::new();
        for (number, name) in names.iter().enumerate() {
            for pid in [1, 12, 123] {
                let dir = step_dir_name(pid, number as u64, name);
                assert!(dir.starts_with(STEP_DIR_PREFIX), "{dir:?}");
                assert!(dir.len() <= 255, "{dir:?}");
                assert!(
                    dir.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                    "{dir:?}"
                );
                let mut fields = dir[STEP_DIR_PREFIX.len()..].split('-');
                assert_eq!(fields.next(), Some(pid.to_string().as_str()), "{dir:?}");
                assert_eq!(fields.next(), Some(number.to_string().as_str()), "{dir:?}");
                assert!(seen.insert(dir.clone()), "{dir:?} came twice");
            }
        }
        assert_eq!(
            step_dir_name(5, 0, "Round 3: build cold/cargo!"),
            "shikumi-step-5-0-round-3-build-cold-cargo"
        );
        let parent = tempfile::tempdir().unwrap();
        let pid = std::process::id();
        std::fs::create_dir(parent.path().join(step_dir_name(pid, 0, "a"))).unwrap();
        std::fs::write(parent.path().join(step_dir_name(pid, 1, "a")), "").unwrap();
        let next = std::sync::atomic::AtomicU64::new(0);
        let (dir, path) = make_step_dir(parent.path(), "a", &next).unwrap();
        assert_eq!(dir.as_str(), step_dir_name(pid, 2, "a"));
        assert!(path.is_dir());
        let (again, _) = make_step_dir(parent.path(), "a", &next).unwrap();
        assert_eq!(again.as_str(), step_dir_name(pid, 3, "a"));
    }

    // a real counted step in this test's own cgroup: the process moves into the step's cgroup,
    // a command run there is counted in it, a process left running at the end is moved back to
    // the job's cgroup, and the end reads the emptied cgroup and removes it. a host whose cgroup
    // this test can't use says why and checks nothing more.
    #[test]
    fn a_counted_step_reads_its_emptied_cgroup_at_its_end_and_removes_it() {
        let own = match own_cgroup() {
            Ok(own) => own,
            Err(why) => {
                eprintln!("no cgroup v2 here: {why}");
                return;
            }
        };
        let mut marked = Marked::counted(Text::new("real step").unwrap(), &JobVar(own.clone()));
        if let Some(reason) = marked.uncounted() {
            eprintln!("no step cgroup on this host: {reason}");
            return;
        }
        let MarkState::Counting(counting) = &marked.state else {
            panic!("a counted step without a reason runs in its cgroup: {marked:?}");
        };
        let (step, dir) = (counting.step.clone(), counting.dir.clone());
        assert_eq!(own_cgroup().unwrap(), format!("{own}/{dir}"));
        let spun = Command::new("sh")
            .args(["-c", "i=0; while [ $i -lt 300000 ]; do i=$((i+1)); done"])
            .status()
            .unwrap();
        assert!(spun.success());
        let mut survivor = Command::new("sleep").arg("30").spawn().unwrap();
        let ended = marked.end();
        let survivor_at = std::fs::read(format!("/proc/{}/cgroup", survivor.id())).unwrap();
        survivor.kill().unwrap();
        survivor.wait().unwrap();
        let Some(StepCgroup::Read {
            dir: read,
            usage_usec,
        }) = ended
        else {
            panic!("the step's end reads its cgroup: {ended:?}");
        };
        assert_eq!(read, dir);
        assert!(usage_usec > 0, "the spinning shell's CPU is in the read");
        assert_eq!(
            own_cgroup().unwrap(),
            own,
            "the process is back in the job's cgroup"
        );
        assert_eq!(
            cgroup_path(&survivor_at),
            Some(own.as_str()),
            "the survivor was moved out"
        );
        assert!(!step.exists(), "{} was removed", step.display());
        assert_eq!(marked.end(), None, "a step ends once");
    }

    // a step's cgroup that the last round of moves emptied is empty, not left behind: what the
    // last round did is read once more before the end gives up on it.
    #[test]
    fn a_cgroup_the_last_round_emptied_is_emptied() {
        let moves = std::cell::Cell::new(0);
        let listed = || {
            Ok(match moves.get() < EMPTY_ROUNDS {
                true => "7\n".to_owned(),
                false => String::new(),
            })
        };
        let move_out = |_: &str| {
            moves.set(moves.get() + 1);
            Ok(())
        };
        assert_eq!(drain(listed, move_out), Ok(true));
        assert_eq!(drain(|| Ok("7\n".to_owned()), |_| Ok(())), Ok(false));
    }

    // a counted step dropped on an async runtime's thread, as an error or a cancel cuts one
    // short, ends off that thread: the runtime goes on while the step's first move out waits on
    // a job cgroup whose `cgroup.procs` is a FIFO nobody has opened, and the end still lands.
    #[test]
    fn a_counted_step_dropped_on_a_runtime_ends_off_its_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (job, step) = (dir.path().join("job"), dir.path().join("step"));
        std::fs::create_dir_all(&job).unwrap();
        std::fs::create_dir_all(&step).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            job.join("cgroup.procs"),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        std::fs::write(step.join("cgroup.procs"), "").unwrap();
        std::fs::write(step.join("cpu.stat"), "usage_usec 5\n").unwrap();
        let marked = Marked {
            name: Text::new("cut short").unwrap(),
            state: MarkState::Counting(Counting {
                job: job.clone(),
                step,
                dir: Text::new("step").unwrap(),
            }),
        };
        let (went_on, runtime_went_on) = mpsc::channel::<()>();
        let fifo = job.join("cgroup.procs");
        let reader = std::thread::spawn(move || {
            let free = runtime_went_on
                .recv_timeout(Duration::from_secs(30))
                .is_ok();
            let mut moved = String::new();
            File::open(&fifo)
                .unwrap()
                .read_to_string(&mut moved)
                .unwrap();
            (free, moved)
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            drop(marked);
            // a reader that gave up waiting has stopped listening, and says so itself.
            let _ = went_on.send(());
        });
        // dropping the runtime waits for its blocking jobs, the step's end among them.
        drop(runtime);
        let (free, moved) = reader.join().unwrap();
        assert!(free, "the step's end held the runtime's thread");
        assert_eq!(
            moved,
            std::process::id().to_string(),
            "the step never ended"
        );
    }
}
