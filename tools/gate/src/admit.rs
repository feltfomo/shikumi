//! which of the flake's checks run when. a check that declares `memory`, in MiB on its attribute
//! set as `nix/conformance.nix` does for its VM tests, runs in a Nix build of its own once
//! `admits` lets it start. every other check, and every derivation a declared check needs before
//! its own, runs in one build from the start.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitStatus};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::memory::{Machine, mib};

/// a check the flake defines, by its name and its derivation's store path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Check {
    pub(crate) name: String,
    pub(crate) derivation: String,
}

/// a check that declares its memory, in bytes, with the derivations its own needs, which build
/// with the undeclared checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Declared {
    pub(crate) name: String,
    pub(crate) derivation: String,
    pub(crate) memory: u64,
    pub(crate) prerequisites: Vec<String>,
}

/// the flake's checks as the gate runs them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Checks {
    pub(crate) undeclared: Vec<Check>,
    pub(crate) declared: Vec<Declared>,
}

impl Checks {
    /// the checks from [`LISTING`]'s output, a `<name> <MiB> <derivation>` line each, 0 for none
    /// declared. a declared check's prerequisites are read after, by [`Checks::needing`].
    pub(crate) fn parse(listing: &str) -> Result<Checks, String> {
        let mut checks = Checks::default();
        for line in listing.lines().filter(|line| !line.is_empty()) {
            let mut fields = line.split(' ');
            let (name, memory, derivation) = match (
                fields.next(),
                fields.next().and_then(|memory| memory.parse::<u64>().ok()),
                fields.next(),
                fields.next(),
            ) {
                (Some(name), Some(memory), Some(derivation), None)
                    if derivation.ends_with(".drv") =>
                {
                    (name, memory, derivation)
                }
                _ => {
                    return Err(format!(
                        "the checks' listing has a line that isn't `<name> <MiB> <derivation>`: \
                         {line}"
                    ));
                }
            };
            let (name, derivation) = (name.to_owned(), derivation.to_owned());
            if memory == 0 {
                checks.undeclared.push(Check { name, derivation });
            } else {
                checks.declared.push(Declared {
                    name,
                    derivation,
                    memory: memory * 1024 * 1024,
                    prerequisites: Vec::new(),
                });
            }
        }
        Ok(checks)
    }

    /// every check's derivation, undeclared and declared.
    pub(crate) fn derivations(&self) -> Vec<String> {
        self.undeclared
            .iter()
            .map(|check| check.derivation.clone())
            .chain(self.declared.iter().map(|check| check.derivation.clone()))
            .collect()
    }

    /// gives each declared check the input derivations `inputs` reads from its derivation. those
    /// are every derivation its own build needs. they build with the undeclared checks, so the
    /// check starts on its own build once it's admitted.
    pub(crate) fn needing(
        mut self,
        inputs: impl Fn(&str) -> Result<Vec<String>, String>,
    ) -> Result<Checks, String> {
        for declared in &mut self.declared {
            declared.prerequisites = inputs(&declared.derivation)?
                .into_iter()
                .filter(|path| path.ends_with(".drv"))
                .collect();
        }
        Ok(self)
    }
}

/// applied to the current system's checks, prints each one's name, its declared memory in MiB and
/// its derivation. the derivation's context is dropped as it's printed, since the gate builds it
/// by its path.
pub(crate) const LISTING: &str = "checks: builtins.concatStringsSep \"\" (builtins.attrValues \
    (builtins.mapAttrs (name: check: builtins.unsafeDiscardStringContext \
    \"${name} ${toString (check.memory or 0)} ${check.drvPath}\\n\") checks))";

/// one Nix the gate runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Job {
    /// every output evaluated and checked, nothing built.
    Evaluate,
    /// the derivations of the checks that declare no memory, and of everything the admitted
    /// declared checks need before their own, in one build.
    Undeclared(Vec<String>),
    Declared(Declared),
}

/// the undeclared job's derivations. they're the undeclared checks', then each admitted declared
/// check's prerequisites, each once. a refused check's aren't built.
fn undeclared_job(undeclared: &[Check], admitted: &VecDeque<Declared>) -> Vec<String> {
    let mut derivations: Vec<String> = undeclared
        .iter()
        .map(|check| check.derivation.clone())
        .collect();
    let mut seen: std::collections::BTreeSet<&str> =
        derivations.iter().map(String::as_str).collect();
    let mut prerequisites = Vec::new();
    for declared in admitted {
        for path in &declared.prerequisites {
            if seen.insert(path) {
                prerequisites.push(path.clone());
            }
        }
    }
    derivations.extend(prerequisites);
    derivations
}

/// the room the declared checks are admitted into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Room {
    /// the machine as the gate read it at its start.
    Read(Machine),
    /// the machine couldn't be read, so the declared checks run one at a time, which always
    /// finishes.
    Unread,
}

/// why a declared check isn't started yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    /// the declared checks running hold this much of the room.
    Room { held: u64 },
    /// the memory available now is this, below the check's, while a build of the gate's runs.
    Available { now: u64 },
    /// the memory available now can't be read while a build of the gate's runs.
    AvailableUnread,
    /// it's above the room, so it runs only once nothing else of the gate's does.
    Alone,
    /// the machine wasn't read, so it runs once no other declared check does.
    OneAtATime,
}

/// whether a declared check of `memory` bytes starts now, or why it waits. `held` is what the
/// declared checks running hold. `others` is whether any build of the gate's runs. `available` is
/// what's available now, if it reads.
///
/// a check starts while it fits the room the machine had as the gate started, beside the declared
/// checks already running. the memory available now has to cover it too, since that sees what the
/// undeclared checks' build actually holds. a check above the room waits until nothing else of
/// the gate's runs. with nothing of the gate's running there's nothing to wait for. what's short
/// is then another program's, and the room read at the start already counted it.
fn admits(
    memory: u64,
    held: u64,
    others: bool,
    room: Room,
    available: Option<u64>,
) -> Option<Wait> {
    let Room::Read(machine) = room else {
        return (held > 0).then_some(Wait::OneAtATime);
    };
    if memory > machine.memory {
        return others.then_some(Wait::Alone);
    }
    if held + memory > machine.memory {
        return Some(Wait::Room { held });
    }
    match available {
        _ if !others => None,
        None => Some(Wait::AvailableUnread),
        Some(now) if now < memory => Some(Wait::Available { now }),
        Some(_) => None,
    }
}

fn said(check: &Declared, wait: Wait, room: Room) -> String {
    let wanted = mib(check.memory);
    let start = match room {
        Room::Read(machine) => mib(machine.memory),
        Room::Unread => 0,
    };
    let name = &check.name;
    match wait {
        Wait::Room { held } => format!(
            "gate: {name} ({wanted} MiB) waits for memory: the declared checks running hold {} of {start} MiB",
            mib(held)
        ),
        Wait::Available { now } => format!(
            "gate: {name} ({wanted} MiB) waits for memory: {} MiB is available, with the gate's builds holding the rest",
            mib(now)
        ),
        Wait::AvailableUnread => format!(
            "gate: {name} ({wanted} MiB) waits for the gate's builds: the memory available now can't be read"
        ),
        Wait::Alone => format!(
            "gate: {name} ({wanted} MiB) is above the {start} MiB available as the gate started, so it waits to run alone"
        ),
        Wait::OneAtATime => format!(
            "gate: {name} ({wanted} MiB) waits for the declared check running: the machine's memory wasn't read, so they run one at a time"
        ),
    }
}

/// what the run loop hears.
enum Heard {
    Line(Vec<u8>, Duration),
    Closed,
    Exited(u32, io::Result<ExitStatus>),
}

/// what the gate runs Nix with. it starts a job's command, and reads the memory available now, if
/// that reads.
pub(crate) trait Runner {
    fn start(&self, job: &Job) -> io::Result<Child>;
    fn available(&self) -> Option<u64>;
}

/// how long the loop waits for a line or an exit before reading the memory available again.
const TICK: Duration = Duration::from_secs(1);

/// runs the evaluation, then the checks, admitting the declared ones by memory, and hands each
/// line any Nix writes to `line` with when it came. the status is the first failure's, in the
/// order the builds started, or a failure of the gate's own when a check was refused. a failing
/// check leaves the rest to run, so a red gate names every check that fails. only a failed
/// evaluation, which leaves nothing to build, or a signal starts nothing more.
pub(crate) fn run(
    listing: impl FnOnce() -> Result<Checks, String> + Send,
    room: Room,
    runner: &impl Runner,
    started: Instant,
    line: &mut dyn FnMut(&[u8], Duration),
    say: &mut dyn FnMut(&str),
) -> io::Result<ExitStatus> {
    let (tx, rx) = mpsc::channel();
    let mut failed: Option<ExitStatus> = None;
    let mut open = 0usize;
    let total = match room {
        Room::Read(machine) => machine.total,
        Room::Unread => u64::MAX,
    };
    shikumi_parallel::thread::beside(|scope| {
        let evaluated = start(scope, runner, &Job::Evaluate, &tx, started)?;
        open += 1;
        // the listing evaluates every check's derivation, as the evaluation does, so beside it its
        // time hides in the evaluation's rather than holding every core idle at the gate's start.
        // nothing is built before the evaluation ends, so that's when its result is needed.
        let mut listing = Some(scope.start("gate-listing", listing)?);
        let mut running = vec![(evaluated, 0u64)];
        let mut evaluation = Some(Instant::now());
        let mut refused: Vec<Declared> = Vec::new();
        let mut queue: VecDeque<Declared> = VecDeque::new();
        let mut undeclared: Option<Vec<String>> = None;
        let mut last_wait: Option<(String, Wait)> = None;
        let mut unevaluated = false;
        loop {
            let stopped = unevaluated || crate::signals::received();
            if evaluation.is_none() && !stopped {
                if let Some(listed) = listing.take() {
                    let checks = listed
                        .join()
                        .map_err(|_| listing_failed("the listing panicked"))?
                        .map_err(|error| listing_failed(&error))?;
                    let admitted;
                    // a check above all the gate may use is refused by name.
                    (refused, admitted) = checks
                        .declared
                        .into_iter()
                        .partition(|check| check.memory > total);
                    queue = admitted.into_iter().collect();
                    for check in &refused {
                        say(&format!(
                            "gate: {} declares {} MiB, more than the {} MiB this gate may use, so \
                         it's refused",
                            check.name,
                            mib(check.memory),
                            mib(total)
                        ));
                    }
                    undeclared = Some(undeclared_job(&checks.undeclared, &queue))
                        .filter(|derivations| !derivations.is_empty());
                }
                if let Some(names) = undeclared.take() {
                    let child = start(scope, runner, &Job::Undeclared(names), &tx, started)?;
                    open += 1;
                    running.push((child, 0));
                }
                while let Some(check) = queue.front() {
                    let held = running.iter().map(|(_, memory)| memory).sum();
                    match admits(
                        check.memory,
                        held,
                        !running.is_empty(),
                        room,
                        runner.available(),
                    ) {
                        None => {
                            let check = queue.pop_front().expect("the front was just read");
                            let child =
                                start(scope, runner, &Job::Declared(check.clone()), &tx, started)?;
                            open += 1;
                            running.push((child, check.memory));
                            last_wait = None;
                        }
                        Some(wait) => {
                            if last_wait.as_ref() != Some(&(check.name.clone(), wait)) {
                                say(&said(check, wait, room));
                                last_wait = Some((check.name.clone(), wait));
                            }
                            break;
                        }
                    }
                }
            }
            let stopped = unevaluated || crate::signals::received();
            if running.is_empty()
                && open == 0
                && (queue.is_empty() && undeclared.is_none() || stopped)
            {
                break;
            }
            match rx.recv_timeout(TICK) {
                Ok(Heard::Line(bytes, at)) => line(&bytes, at),
                Ok(Heard::Closed) => open -= 1,
                Ok(Heard::Exited(pid, status)) => {
                    crate::signals::reaped(pid);
                    running.retain(|(child, _)| *child != pid);
                    let status = status?;
                    if let Some(at) = evaluation.take() {
                        unevaluated = !status.success();
                        let seconds = at.elapsed().as_secs_f64();
                        say(&if unevaluated {
                            format!(
                                "gate: the evaluation failed in {seconds:.1} s, so nothing is built"
                            )
                        } else {
                            format!("gate: every output evaluated in {seconds:.1} s")
                        });
                    }
                    if !status.success() && failed.is_none() {
                        failed = Some(status);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    unreachable!("the loop holds a sender")
                }
            }
        }
        Ok(match failed {
            Some(status) => status,
            None if !refused.is_empty() || !queue.is_empty() => ExitStatus::from_raw(1 << 8),
            None => ExitStatus::from_raw(0),
        })
    })
}

fn listing_failed(error: &str) -> io::Error {
    io::Error::other(format!("listing the flake's checks: {error}"))
}

/// starts `job` and gives its pid. its stderr and its exit go to the loop on two threads of
/// `scope`, which waits for both, so a job's relays end with the gate's run.
fn start(
    scope: shikumi_parallel::thread::Scope<'_, '_>,
    runner: &impl Runner,
    job: &Job,
    tx: &mpsc::Sender<Heard>,
    started: Instant,
) -> io::Result<u32> {
    let mut child = runner
        .start(job)
        .map_err(|error| io::Error::new(error.kind(), format!("running nix: {error}")))?;
    let pid = child.id();
    crate::signals::started(pid);
    let stderr = child.stderr.take().expect("a job's stderr is piped");
    let lines = tx.clone();
    scope.start("gate-stderr", move || {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if lines
                        .send(Heard::Line(line.clone(), started.elapsed()))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = lines.send(Heard::Closed);
    })?;
    let exits = tx.clone();
    scope.start("gate-exit", move || {
        let _ = exits.send(Heard::Exited(pid, child.wait()));
    })?;
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use super::*;

    const MIB: u64 = 1024 * 1024;

    /// stand-ins for Nix. each job sleeps as a script and writes when it ran to `log`. while it
    /// runs it holds its memory in a file of its own under `held/`, which `available` subtracts,
    /// as the machine's MemAvailable sees what a build holds. the undeclared build holds `holding`
    /// MiB and ends after `sleeps`. a declared check holds what it declares for three times that.
    /// a machine that isn't read reads nothing available either. a check whose name starts with
    /// `failing` fails, as a red build does. every job started is kept in `jobs`.
    struct Planted {
        dir: PathBuf,
        room: Room,
        holding: u64,
        sleeps: f64,
        /// how long the evaluation runs.
        evaluates: f64,
        jobs: std::sync::Mutex<Vec<Job>>,
    }

    impl Planted {
        fn log(&self) -> PathBuf {
            self.dir.join("log")
        }
    }

    impl Runner for Planted {
        fn start(&self, job: &Job) -> io::Result<Child> {
            self.jobs.lock().unwrap().push(job.clone());
            let (name, hold, sleep) = match job {
                Job::Evaluate => ("evaluate".to_owned(), 0, self.evaluates),
                Job::Undeclared(_) => ("undeclared".to_owned(), self.holding, self.sleeps),
                Job::Declared(check) => (check.name.clone(), check.memory / MIB, self.sleeps * 3.0),
            };
            let held = self.dir.join("held");
            fs::create_dir_all(&held)?;
            let held = held.join(&name);
            // the hold is in place before the job counts as started, as a build's memory is once
            // Nix runs it, and released after its end is logged, so `available` never reads a
            // running job as holding nothing.
            fs::write(&held, hold.to_string())?;
            let script = format!(
                "echo start {name} >> {log}; sleep {sleep}; \
                 echo end {name} >> {log}; rm {held}; echo line-{name} >&2; \
                 case {name} in failing*) exit 1;; esac",
                held = held.display(),
                log = self.log().display(),
            );
            Command::new("sh")
                .args(["-c", &script])
                .stderr(Stdio::piped())
                .spawn()
        }

        fn available(&self) -> Option<u64> {
            let Room::Read(machine) = self.room else {
                return None;
            };
            let held: u64 = fs::read_dir(self.dir.join("held"))
                .into_iter()
                .flatten()
                .filter_map(|entry| fs::read_to_string(entry.ok()?.path()).ok())
                .filter_map(|text| text.trim().parse::<u64>().ok())
                .sum();
            Some(machine.memory.saturating_sub(held * MIB))
        }
    }

    fn declared(name: &str, mib: u64) -> Declared {
        Declared {
            name: name.to_owned(),
            derivation: format!("/nix/store/{name}.drv"),
            memory: mib * MIB,
            prerequisites: Vec::new(),
        }
    }

    fn check(name: &str) -> Check {
        Check {
            name: name.to_owned(),
            derivation: format!("/nix/store/{name}.drv"),
        }
    }

    /// the run's starts and ends, in order, and the most declared memory that overlapped.
    fn read_log(log: &Path, sizes: &[Declared]) -> (Vec<String>, u64) {
        let text = fs::read_to_string(log).unwrap();
        let mut held = 0;
        let mut most = 0;
        for line in text.lines() {
            let (what, name) = line.split_once(' ').unwrap();
            let size = sizes
                .iter()
                .find(|check| check.name == name)
                .map_or(0, |check| check.memory);
            if what == "start" {
                held += size;
                most = most.max(held);
            } else {
                held -= size;
            }
        }
        (text.lines().map(str::to_owned).collect(), most)
    }

    fn ran(planted: &Planted, checks: Checks) -> (ExitStatus, Vec<String>, Vec<String>) {
        let mut said = Vec::new();
        let mut lines = Vec::new();
        let status = run(
            || Ok(checks),
            planted.room,
            planted,
            Instant::now(),
            &mut |line, _| lines.push(String::from_utf8_lossy(line).trim().to_owned()),
            &mut |text| said.push(text.to_owned()),
        )
        .unwrap();
        assert!(
            lines.iter().any(|line| line == "line-evaluate"),
            "{lines:?}"
        );
        (status, said, lines)
    }

    // four 10 GiB checks against 24,000 MiB of room run two at a time. the first starts beside the
    // undeclared build, which holds 8,000 MiB. the second fits the room but waits for that build
    // to let its memory go. the third waits for room while two hold 20,480 MiB.
    #[test]
    fn declared_checks_run_as_the_room_and_the_undeclared_build_allow() {
        let dir = tempfile::tempdir().unwrap();
        let planted = Planted {
            dir: dir.path().to_owned(),
            room: Room::Read(Machine {
                memory: 24_000 * MIB,
                total: 31_744 * MIB,
            }),
            holding: 8_000,
            sleeps: 0.3,
            evaluates: 0.0,
            jobs: Default::default(),
        };
        let sizes: Vec<Declared> = ["a", "b", "c", "d"]
            .map(|name| declared(name, 10_240))
            .into();
        let checks = Checks {
            undeclared: vec![check("format")],
            declared: sizes.clone(),
        };
        let (status, said, lines) = ran(&planted, checks);
        assert!(status.success());
        let (log, most) = read_log(&planted.log(), &sizes);
        assert!(
            most <= 24_000 * MIB,
            "{} MiB overlapped: {log:?}",
            most / MIB
        );
        assert!(most >= 20_480 * MIB, "the room was never filled: {log:?}");
        assert_eq!(log.first().map(String::as_str), Some("start evaluate"));
        // the undeclared build and the first check start together, so only the declared order is
        // fixed.
        let starts: Vec<&str> = log
            .iter()
            .filter_map(|line| line.strip_prefix("start "))
            .filter(|name| *name != "undeclared")
            .collect();
        assert_eq!(starts, ["evaluate", "a", "b", "c", "d"]);
        assert!(
            said.iter().any(
                |line| line.starts_with("gate: b (10240 MiB) waits for memory: ")
                    && line.contains("MiB is available, with the gate's builds holding the rest")
            ),
            "{said:?}"
        );
        assert!(
            said.iter().any(|line| line
                == "gate: c (10240 MiB) waits for memory: the declared checks running hold 20480 of 24000 MiB"),
            "{said:?}"
        );
        for name in ["undeclared", "a", "b", "c", "d"] {
            assert!(
                lines.iter().any(|line| *line == format!("line-{name}")),
                "{name}: {lines:?}"
            );
        }
    }

    // a check above the room but within what the gate may use runs alone. one above that is
    // refused by name, the others still run, and the gate's status is a failure.
    #[test]
    fn a_check_above_the_room_runs_alone_and_one_above_the_machine_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let planted = Planted {
            dir: dir.path().to_owned(),
            room: Room::Read(Machine {
                memory: 24_000 * MIB,
                total: 31_744 * MIB,
            }),
            holding: 0,
            sleeps: 0.2,
            evaluates: 0.0,
            jobs: Default::default(),
        };
        let sizes = vec![
            declared("big", 30_000),
            declared("huge", 40_000),
            declared("small", 2_000),
        ];
        let checks = Checks {
            undeclared: vec![check("format")],
            declared: sizes.clone(),
        };
        let (status, said, _) = ran(&planted, checks);
        assert!(!status.success());
        assert!(
            said.contains(&"gate: huge declares 40000 MiB, more than the 31744 MiB this gate may use, so it's refused".to_owned()),
            "{said:?}"
        );
        assert!(
            said.contains(&"gate: big (30000 MiB) is above the 24000 MiB available as the gate started, so it waits to run alone".to_owned()),
            "{said:?}"
        );
        let (log, _) = read_log(&planted.log(), &sizes);
        let big = log.iter().position(|line| line == "start big").unwrap();
        let alone_after = log
            .iter()
            .position(|line| line == "end undeclared")
            .unwrap();
        assert!(alone_after < big, "big didn't run alone: {log:?}");
        let small = log.iter().position(|line| line == "start small").unwrap();
        assert!(
            log.iter().position(|line| line == "end big").unwrap() < small,
            "{log:?}"
        );
        assert!(!log.iter().any(|line| line.ends_with(" huge")), "{log:?}");
    }

    // a machine whose memory can't be read runs its declared checks one at a time, each saying
    // why it waits, since admitting them all at once could outrun the machine with their VMs.
    #[test]
    fn an_unread_machine_runs_the_declared_checks_one_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let planted = Planted {
            dir: dir.path().to_owned(),
            room: Room::Unread,
            holding: 0,
            sleeps: 0.1,
            evaluates: 0.0,
            jobs: Default::default(),
        };
        let sizes: Vec<Declared> = ["a", "b", "c"].map(|name| declared(name, 10_240)).into();
        let checks = Checks {
            undeclared: vec![check("format")],
            declared: sizes.clone(),
        };
        let (status, said, _) = ran(&planted, checks);
        assert!(status.success());
        let (log, most) = read_log(&planted.log(), &sizes);
        assert_eq!(most, 10_240 * MIB, "declared checks overlapped: {log:?}");
        assert!(
            said.contains(&"gate: b (10240 MiB) waits for the declared check running: the machine's memory wasn't read, so they run one at a time".to_owned()),
            "{said:?}"
        );
    }

    // a failing check doesn't stop the gate starting the others, so a red gate names every check
    // that fails, as `--keep-going` does inside one Nix, and leaves none unbuilt and unnamed.
    #[test]
    fn a_failing_check_leaves_the_rest_to_run_and_the_gate_red() {
        let dir = tempfile::tempdir().unwrap();
        let planted = Planted {
            dir: dir.path().to_owned(),
            room: Room::Read(Machine {
                memory: 12_000 * MIB,
                total: 31_744 * MIB,
            }),
            holding: 0,
            sleeps: 0.1,
            evaluates: 0.0,
            jobs: Default::default(),
        };
        let sizes = vec![
            declared("failing-a", 10_240),
            declared("b", 10_240),
            declared("failing-c", 10_240),
            declared("d", 10_240),
        ];
        let checks = Checks {
            undeclared: vec![check("format")],
            declared: sizes.clone(),
        };
        let (status, _, _) = ran(&planted, checks);
        assert!(!status.success());
        let (log, _) = read_log(&planted.log(), &sizes);
        for name in ["failing-a", "b", "failing-c", "d"] {
            assert!(
                log.contains(&format!("end {name}")),
                "{name} didn't run: {log:?}"
            );
        }
    }

    #[test]
    fn the_listing_reads_each_check_s_declared_memory_and_derivation() {
        let checks = Checks::parse(
            "conformance-x 10240 /nix/store/conformance-x.drv\nformat 0 /nix/store/format.drv\n",
        )
        .unwrap();
        assert_eq!(checks.undeclared, [check("format")]);
        assert_eq!(checks.declared, [declared("conformance-x", 10_240)]);
        for line in [
            "format\n",
            "format 0\n",
            "format 0 /nix/store/format\n",
            "format 0 /a.drv more\n",
        ] {
            assert!(Checks::parse(line).is_err(), "{line:?} was read");
        }
    }

    // a declared check's prerequisites build with the undeclared checks from the start, each once,
    // and its own build is the one derivation left, so once it's admitted it starts on its VM test
    // rather than on what the VM test needs. a refused check's aren't built.
    #[test]
    fn a_declared_check_s_prerequisites_build_with_the_undeclared_checks() {
        let dir = tempfile::tempdir().unwrap();
        let planted = Planted {
            dir: dir.path().to_owned(),
            room: Room::Read(Machine {
                memory: 24_000 * MIB,
                total: 31_744 * MIB,
            }),
            holding: 0,
            sleeps: 0.05,
            evaluates: 0.0,
            jobs: Default::default(),
        };
        let inputs = |derivation: &str| -> Result<Vec<String>, String> {
            Ok(match derivation {
                "/nix/store/a.drv" => vec![
                    "/nix/store/driver-a.drv".to_owned(),
                    "/nix/store/shared.drv".to_owned(),
                    "/nix/store/source".to_owned(),
                ],
                "/nix/store/b.drv" => vec!["/nix/store/shared.drv".to_owned()],
                _ => vec!["/nix/store/driver-huge.drv".to_owned()],
            })
        };
        let checks = Checks {
            undeclared: vec![check("format")],
            declared: vec![
                declared("a", 10_240),
                declared("b", 10_240),
                declared("huge", 40_000),
            ],
        }
        .needing(inputs)
        .unwrap();
        let (status, _, _) = ran(&planted, checks);
        assert!(!status.success(), "the refused check left the gate green");
        let jobs = planted.jobs.into_inner().unwrap();
        let undeclared: Vec<&Vec<String>> = jobs
            .iter()
            .filter_map(|job| match job {
                Job::Undeclared(derivations) => Some(derivations),
                _ => None,
            })
            .collect();
        assert_eq!(
            undeclared,
            [&vec![
                "/nix/store/format.drv".to_owned(),
                "/nix/store/driver-a.drv".to_owned(),
                "/nix/store/shared.drv".to_owned(),
            ]]
        );
        let declared: Vec<&str> = jobs
            .iter()
            .filter_map(|job| match job {
                Job::Declared(check) => Some(check.derivation.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(declared, ["/nix/store/a.drv", "/nix/store/b.drv"]);
    }

    // the listing runs beside the evaluation, not before it. both evaluate every check, and a
    // listing the evaluation waited on would hold every core idle at the gate's start. the
    // listing here waits a moment, then finds the evaluation started and not yet ended.
    #[test]
    fn the_listing_runs_while_the_evaluation_does() {
        let dir = tempfile::tempdir().unwrap();
        let planted = Planted {
            dir: dir.path().to_owned(),
            room: Room::Unread,
            holding: 0,
            sleeps: 0.0,
            evaluates: 2.0,
            jobs: Default::default(),
        };
        let log = planted.log();
        let mut seen = String::new();
        let status = run(
            || {
                let waited = Command::new("sleep").arg("0.3").status();
                assert!(waited.is_ok_and(|status| status.success()));
                seen = fs::read_to_string(&log).unwrap_or_default();
                Ok(Checks::default())
            },
            planted.room,
            &planted,
            Instant::now(),
            &mut |_, _| {},
            &mut |_| {},
        )
        .unwrap();
        assert!(status.success());
        assert!(
            seen.contains("start evaluate") && !seen.contains("end evaluate"),
            "the listing didn't run while the evaluation did; it saw: {seen:?}"
        );
    }
}
