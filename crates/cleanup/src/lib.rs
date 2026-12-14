//! how the benchmark and conformance harnesses give back the store paths a job added: one `nix
//! store delete` over what's still there, each of its parts under the caller's mark, and the wait
//! for the daemon's workers to let go of their temporary roots before a collection.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// a part of a store delete, which a caller's mark times as a step of its own, so a reading tells
/// the walk over what the job added from the daemon's work, and both from the wait for the
/// blocking pool before them, which is the delete's wall outside its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletePart {
    /// every path the job added looked for in the store, one `stat` each, so only those still
    /// there are named.
    Check,
    /// the delete's process started.
    Start,
    /// the paths written to its standard input and the input closed.
    Name,
    /// its exit waited for: the one daemon call it makes, split into the four parts below by the
    /// lines the daemon logs as it goes, which the command passes on to its stderr.
    Daemon,
    /// the names handed to the daemon and the collector's lock taken, which waits for any
    /// collection already running.
    Lock,
    /// the roots found, the root directories and every process's open files and maps, up to the
    /// first deletion.
    Roots,
    /// what's named walked and deleted, one log line a path. a delete whose every named path is
    /// live logs none, and its walk falls in the roots.
    Paths,
    /// `.links` swept: every entry in it looked at, however few the job added, so its cost
    /// follows the store's size.
    Links,
}

impl DeletePart {
    /// the daemon's parts in the order it goes through them.
    const DAEMON: [Self; 4] = [Self::Lock, Self::Roots, Self::Paths, Self::Links];

    /// the part's name, as a job step's mark names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Check => "clean: store delete: check",
            Self::Start => "clean: store delete: start",
            Self::Name => "clean: store delete: name",
            Self::Daemon => "clean: store delete: daemon",
            Self::Lock => "clean: store delete: lock",
            Self::Roots => "clean: store delete: roots",
            Self::Paths => "clean: store delete: paths",
            Self::Links => "clean: store delete: links",
        }
    }

    /// what a line of the delete's stderr says the daemon has moved on to, if anything: the
    /// lines Lix 2.95.4's `LocalStore::collectGarbage` logs at its default level, in
    /// `lix/libstore/gc.cc`, as it finishes taking the lock, starts deleting and starts the
    /// sweep, and its closing note once the sweep is over.
    fn moved_on(line: &str) -> Option<Progress> {
        [
            ("finding garbage collector roots", Progress::To(Self::Roots)),
            (PER_PATH, Progress::To(Self::Paths)),
            ("deleting unused links", Progress::To(Self::Links)),
            ("note: currently hard linking saves", Progress::Done),
        ]
        .into_iter()
        .find_map(|(starts, progress)| line.starts_with(starts).then_some(progress))
    }
}

/// how the daemon's line for each path it deletes begins.
const PER_PATH: &str = "deleting '";

/// where the daemon's work has got to, by its log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    To(DeletePart),
    /// past its last part: what's left is the command's summary and its exit.
    Done,
}

impl Progress {
    fn rank(self) -> usize {
        match self {
            Self::To(part) => DeletePart::DAEMON
                .iter()
                .position(|daemon| *daemon == part)
                .expect("progress is only ever to one of the daemon's parts"),
            Self::Done => DeletePart::DAEMON.len(),
        }
    }
}

/// deletes the store paths a job added once its record is written, in one call, off the async
/// workers: every deleting call sweeps the store's whole `.links` directory (CppNix 2.35.3,
/// `LocalStore::collectGarbage` in `src/libstore/gc.cc`, for `gcDeleteSpecific`), so it's one
/// per job, never one per path. a path something still roots, such as a kept result, stays, and
/// one already gone isn't named.
pub async fn delete_added(added: Vec<String>) -> Result<(), String> {
    delete_added_by(added, delete_command(), |_| ()).await
}

/// [`delete_added`] by `command`, each part of it under the mark `mark` starts, so a caller times
/// the parts and a test can plant the command and read the marks.
pub async fn delete_added_by<M: 'static>(
    added: Vec<String>,
    command: Command,
    mark: fn(DeletePart) -> M,
) -> Result<(), String> {
    shikumi_parallel::blocking(move || {
        let checking = mark(DeletePart::Check);
        let there: Vec<String> = added
            .into_iter()
            .filter(|name| Path::new(name).exists())
            .collect();
        drop(checking);
        match there.is_empty() {
            true => Ok(()),
            false => delete_with(command, &there, mark),
        }
    })
    .await
}

/// one `nix store delete --skip-live` naming `names`, absolute store paths, on its standard input.
/// a named path that's still live is skipped, not an error, so a failure is the call's own.
pub fn delete_named(names: &[String]) -> Result<(), String> {
    delete_with(delete_command(), names, |_| ())
}

/// the command [`delete_named`] runs, which reads what to delete from its standard input.
pub fn delete_command() -> Command {
    let mut command = Command::new("nix");
    command.args([
        "--extra-experimental-features",
        "nix-command",
        "store",
        "delete",
        "--skip-live",
        "--stdin",
    ]);
    command
}

/// runs `command` as [`delete_named`] runs its delete, each part under the mark `mark` starts.
fn delete_with<M>(
    mut command: Command,
    names: &[String],
    mark: fn(DeletePart) -> M,
) -> Result<(), String> {
    use std::io::Write as _;
    let starting = mark(DeletePart::Start);
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("running nix store delete: {e}"))?;
    drop(starting);
    let naming = mark(DeletePart::Name);
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let names: String = names.iter().map(|name| format!("{name}\n")).collect();
    let written = stdin.write_all(names.as_bytes());
    drop(stdin);
    drop(naming);
    let waiting = mark(DeletePart::Daemon);
    let stderr = child.stderr.take().expect("stderr is piped");
    // stdout goes nowhere, so reading stderr to its end can't leave the command blocked on a
    // full pipe.
    let said = follow(std::io::BufReader::new(stderr), mark);
    let status = child
        .wait()
        .map_err(|e| format!("waiting for nix store delete: {e}"))?;
    drop(waiting);
    written.map_err(|e| format!("naming the candidates to nix store delete: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "nix store delete --skip-live failed: {}",
            said.trim_end()
        ))
    }
}

/// reads the delete's stderr to its end, marking each of the daemon's parts as its lines say it
/// starts, and returns what it said apart from its per-path lines, for an error to quote. a
/// part's mark ends as the next starts, and only a line that moves the daemon on starts one, so
/// a log the daemon doesn't write as [`DeletePart::moved_on`] reads it leaves its time in the part
/// before.
fn follow<M>(stderr: impl std::io::BufRead, mark: fn(DeletePart) -> M) -> String {
    let mut at = Progress::To(DeletePart::Lock);
    let mut open = Some(mark(DeletePart::Lock));
    let mut said = String::new();
    for line in stderr.split(b'\n') {
        // a read that fails ends the log, and the pipe closes as it returns, so the command
        // can't block writing to it, and its exit still says how the delete went.
        let Ok(line) = line else { break };
        let line = String::from_utf8_lossy(&line);
        let moved = DeletePart::moved_on(&line).filter(|to| to.rank() > at.rank());
        if let Some(to) = moved {
            drop(open.take());
            at = to;
            if let Progress::To(part) = to {
                open = Some(mark(part));
            }
        }
        if !line.starts_with(PER_PATH) {
            said.push_str(&line);
            said.push('\n');
        }
    }
    drop(open);
    said
}

/// where [`settle`] reads the machine: the daemon's directory of each worker's temporary roots,
/// one file named by the worker's pid, and the process table that says which pids are alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workers {
    pub temproots: PathBuf,
    pub processes: PathBuf,
}

impl Workers {
    /// the daemon's and the kernel's, on the machine this runs on.
    pub fn of_machine() -> Self {
        Self {
            temproots: PathBuf::from("/nix/var/nix/temproots"),
            processes: PathBuf::from("/proc"),
        }
    }
}

/// how long a closed connection's worker gets to exit.
const SETTLE: Duration = Duration::from_secs(30);

/// waits until no live daemon worker has a temporary roots file. a worker's temporary roots keep
/// what its client added through a collection, and a client sees its connection close before the
/// worker has exited, so a collection started at once could keep units the record expects
/// deleted. the files are the daemon's and unreadable to this user, but their names are pids,
/// which the process table says are alive or not. what it waited for is logged, so a cell that
/// still keeps too much has its evidence.
pub fn settle(workers: &Workers) -> Result<(), String> {
    let started = Instant::now();
    loop {
        let entries = match std::fs::read_dir(&workers.temproots) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(format!("listing {}: {error}", workers.temproots.display()));
            }
        };
        let live: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|pid| pid.bytes().all(|b| b.is_ascii_digit()))
            .filter(|pid| workers.processes.join(pid).exists())
            .collect();
        if live.is_empty() {
            if started.elapsed() > Duration::from_millis(1) {
                eprintln!(
                    "waited {} ms for daemon workers to exit",
                    started.elapsed().as_millis()
                );
            }
            return Ok(());
        }
        if started.elapsed() >= SETTLE {
            return Err(format!(
                "daemon workers {} still hold temporary roots after {} s, so a collection now would keep what they hold",
                live.join(", "),
                SETTLE.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    /// one log of marks for each test that reads them, since tests share the process.
    static DELETE_MARKS: [std::sync::Mutex<Vec<String>>; 3] =
        [const { std::sync::Mutex::new(Vec::new()) }; 3];

    /// a delete part's mark that logs its start and its end in log `LOG`, from whichever thread
    /// the delete runs on.
    struct Noted<const LOG: usize>(DeletePart);

    impl<const LOG: usize> Noted<LOG> {
        fn start(part: DeletePart) -> Self {
            DELETE_MARKS[LOG]
                .lock()
                .unwrap()
                .push(format!("start {}", part.name()));
            Self(part)
        }

        fn taken() -> Vec<String> {
            std::mem::take(&mut *DELETE_MARKS[LOG].lock().unwrap())
        }
    }

    impl<const LOG: usize> Drop for Noted<LOG> {
        fn drop(&mut self) {
            DELETE_MARKS[LOG]
                .lock()
                .unwrap()
                .push(format!("end {}", self.0.name()));
        }
    }

    /// a planted delete that reads its names to their end and then logs `log` on stderr, as the
    /// daemon's lines reach `nix store delete`'s, and exits with `status`, with shell builtins
    /// alone.
    fn planted_delete(log: &[&str], status: u8) -> Command {
        let mut planted = Command::new("/bin/sh");
        planted
            .arg("-c")
            .arg(r#"while IFS= read -r _; do :; done; printf '%s\n' "$@" >&2; exit "$0""#)
            .arg(status.to_string())
            .args(log);
        planted
    }

    /// what Lix logs for a delete of two dead paths, in order, with a contended lock.
    const DAEMON_LOG: [&str; 7] = [
        "waiting for the big garbage collector lock...",
        "finding garbage collector roots...",
        "deleting '/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a'",
        "deleting '/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-b'",
        "deleting unused links...",
        "note: currently hard linking saves 0.00 MiB",
        "2 store paths deleted, 0.00 MiB freed",
    ];

    // the daemon's wall is split by what it logs: its lock until it says it's finding roots, the
    // roots until its first deletion, the paths until it starts on `.links`, and the sweep until
    // its closing note, the four in turn inside the wait for it. only the first of its per-path
    // lines moves it on, and the time after the note is the wait's own.
    #[test]
    fn a_store_delete_marks_the_daemon_s_parts_as_its_log_reaches_them() {
        let directory = tempfile::tempdir().unwrap();
        let there = directory.path().join("there");
        std::fs::write(&there, "x").unwrap();
        let added = vec![there.to_string_lossy().into_owned()];
        block_on(delete_added_by(
            added,
            planted_delete(&DAEMON_LOG, 0),
            Noted::<1>::start,
        ))
        .unwrap();
        let marks = Noted::<1>::taken();
        let daemon: Vec<&str> = marks
            .iter()
            .map(String::as_str)
            .skip_while(|mark| *mark != "start clean: store delete: daemon")
            .collect();
        assert_eq!(
            daemon,
            [
                "start clean: store delete: daemon",
                "start clean: store delete: lock",
                "end clean: store delete: lock",
                "start clean: store delete: roots",
                "end clean: store delete: roots",
                "start clean: store delete: paths",
                "end clean: store delete: paths",
                "start clean: store delete: links",
                "end clean: store delete: links",
                "end clean: store delete: daemon",
            ],
            "the daemon's wait wasn't split by its log: {marks:#?}"
        );
    }

    // a delete that fails says what the command logged, every line but the one per path it
    // deleted, which in a round's delete would bury the error under thousands.
    #[test]
    fn a_failed_store_delete_quotes_its_log_without_its_paths() {
        let directory = tempfile::tempdir().unwrap();
        let there = directory.path().join("there");
        std::fs::write(&there, "x").unwrap();
        let mut log = DAEMON_LOG.to_vec();
        log.push("error: the planted delete failed");
        let failed = block_on(delete_added_by(
            vec![there.to_string_lossy().into_owned()],
            planted_delete(&log, 1),
            Noted::<2>::start,
        ));
        let expected: Vec<&str> = log
            .iter()
            .copied()
            .filter(|line| !line.starts_with("deleting '"))
            .collect();
        assert_eq!(
            failed,
            Err(format!(
                "nix store delete --skip-live failed: {}",
                expected.join("\n")
            ))
        );
    }

    // a store delete marks each of its parts in turn, each ending before the next starts, so a
    // reading splits its wall between the walk over what the job added, the command's start, the
    // names it's handed and the daemon's work; and the walk names only what's still there. a
    // daemon that logs nothing leaves its whole wait in its lock.
    #[test]
    fn a_store_delete_marks_its_walk_its_start_its_names_and_the_daemon_in_turn() {
        let directory = tempfile::tempdir().unwrap();
        let (there, gone, named) = (
            directory.path().join("there"),
            directory.path().join("gone"),
            directory.path().join("named"),
        );
        std::fs::write(&there, "x").unwrap();
        // a planted delete that writes the names it reads to `named`, with shell builtins alone.
        let mut planted = Command::new("/bin/sh");
        planted
            .arg("-c")
            .arg(r#"while IFS= read -r line; do printf '%s\n' "$line"; done > "$0""#)
            .arg(&named);
        let added = [&there, &gone].map(|path| path.to_string_lossy().into_owned());
        block_on(delete_added_by(added.to_vec(), planted, Noted::<0>::start)).unwrap();
        assert_eq!(
            Noted::<0>::taken(),
            [
                "start clean: store delete: check",
                "end clean: store delete: check",
                "start clean: store delete: start",
                "end clean: store delete: start",
                "start clean: store delete: name",
                "end clean: store delete: name",
                "start clean: store delete: daemon",
                "start clean: store delete: lock",
                "end clean: store delete: lock",
                "end clean: store delete: daemon",
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&named).unwrap(),
            format!("{}\n", there.display()),
            "the delete was handed other names than the added paths still there"
        );
    }

    /// a machine of the test's own: a temporary-roots directory and a process table.
    fn planted_workers(directory: &Path) -> Workers {
        let workers = Workers {
            temproots: directory.join("temproots"),
            processes: directory.join("proc"),
        };
        std::fs::create_dir(&workers.temproots).unwrap();
        std::fs::create_dir(&workers.processes).unwrap();
        workers
    }

    // a worker's roots file whose pid the process table lists holds the wait until the worker
    // is gone from the table; one whose pid it doesn't list, or a name that isn't a pid, never
    // does, and a daemon with no roots directory has nothing to wait for.
    #[test]
    fn settling_waits_for_the_workers_the_process_table_lists() {
        let directory = tempfile::tempdir().unwrap();
        let workers = planted_workers(directory.path());
        for name in ["101", "202", "socket"] {
            std::fs::write(workers.temproots.join(name), "").unwrap();
        }
        std::fs::create_dir(workers.processes.join("101")).unwrap();
        let exiting = workers.processes.join("101");
        let removing = exiting.clone();
        let remover = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            std::fs::remove_dir(&removing).unwrap();
        });
        settle(&workers).unwrap();
        // the worker's entry is gone once settling returns, whenever the remover's thread runs
        // next: a time the remover took after removing it could fall after settling saw it gone.
        assert!(
            !exiting.exists(),
            "settling returned while a listed worker still held its roots"
        );
        remover.join().unwrap();
        let missing = Workers {
            temproots: directory.path().join("none"),
            processes: workers.processes.clone(),
        };
        assert_eq!(settle(&missing), Ok(()));
    }
}
