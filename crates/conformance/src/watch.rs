//! what a run says on stderr as it goes, so a run that stops says where it stopped: a line as each
//! step starts, and a line as each store operation starts and as it ends or is dropped, numbered so
//! operations running side by side pair up. a store operation still unanswered past [`DEADLINE`]
//! fails the run, naming its step and operation. the deadline only makes a hang visible: it sits
//! far above any operation's time, and a run that reaches it still fails its check. one still
//! unanswered past [`STALL`] first prints the machine's file locks and processes, once, so a hang
//! names what it waits on while whatever holds it is still there.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use shikumi_derivation::{OutputName, StoreDerivation, StorePath};
use shikumi_transport::{
    BuildTarget, ClientOptions, GcRoot, LocalRoots, NarReader, PathInfo, SourceNar, StoreTransport,
    Told, TransportError, Trust,
};

/// how long one store operation may go unanswered. a whole run of every transport takes a small
/// part of it, so only an operation that will never answer reaches it.
const DEADLINE: Duration = Duration::from_secs(600);

/// how long an operation goes unanswered before the run prints what the machine holds: far above
/// any operation's time, far below the deadline.
const STALL: Duration = Duration::from_secs(60);

/// the stores whose adds a stall report says the state of, by what the run calls each.
static WATCHED_ADDS: Mutex<Vec<(&'static str, shikumi_transport::Watching)>> =
    Mutex::new(Vec::new());

/// has a stall report say which await each of `store`'s adds is at, under `name`.
pub(crate) fn watch_adds(name: &'static str, store: shikumi_transport::Watching) {
    WATCHED_ADDS
        .lock()
        .expect("no panic holds the watched adds")
        .push((name, store));
}

/// the step the run is in, which every operation names.
static STEP: Mutex<&'static str> = Mutex::new("start");

/// the next operation's number.
static NEXT: AtomicU64 = AtomicU64::new(0);

/// when the run's first line was written, which every line counts from.
static STARTED: OnceLock<Instant> = OnceLock::new();

fn seconds() -> f64 {
    STARTED.get_or_init(Instant::now).elapsed().as_secs_f64()
}

/// says the run has started the step `name`, which the operations after it name.
pub(crate) fn step(name: &'static str) {
    *STEP.lock().expect("no panic holds the step's name") = name;
    eprintln!("conformance: {:.3}s step {name}", seconds());
}

fn current() -> &'static str {
    *STEP.lock().expect("no panic holds the step's name")
}

/// an operation under way, which says how it ended: answered, or dropped by its caller first.
struct Running {
    number: u64,
    started: Instant,
    answered: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        let how = if self.answered { "end" } else { "dropped" };
        eprintln!(
            "conformance: {:.3}s op {} {how} after {} ms",
            seconds(),
            self.number,
            self.started.elapsed().as_millis()
        );
    }
}

/// runs `operation`'s future `run`, saying when it starts and ends, and fails it past
/// [`DEADLINE`].
async fn watched<R>(
    operation: &'static str,
    run: impl Future<Output = Result<R, TransportError>>,
) -> Result<R, TransportError> {
    within(DEADLINE, operation, run).await
}

/// [`watched`] with the deadline `deadline`.
async fn within<R>(
    deadline: Duration,
    operation: &'static str,
    run: impl Future<Output = Result<R, TransportError>>,
) -> Result<R, TransportError> {
    let step = current();
    let mut running = Running {
        number: NEXT.fetch_add(1, Ordering::Relaxed),
        started: Instant::now(),
        answered: false,
    };
    eprintln!(
        "conformance: {:.3}s op {} {step} {operation} start",
        seconds(),
        running.number
    );
    let mut run = std::pin::pin!(run);
    let number = running.number;
    let answer = tokio::time::timeout(deadline, async {
        tokio::select! {
            answer = &mut run => return answer,
            () = tokio::time::sleep(STALL), if deadline > STALL => stalled(step, operation, number),
        }
        run.await
    })
    .await;
    running.answered = true;
    answer.unwrap_or_else(|_| {
        Err(TransportError::Daemon {
            endpoint: format!("this run's store, in the step {step}"),
            operation,
            message: format!("no answer in {} ms", deadline.as_millis()),
            log: Vec::new(),
        })
    })
}

/// prints what every process on the machine holds and waits in, for an operation still unanswered
/// past [`STALL`]: each file lock from `/proc/locks`, with the inode and pid that hold or wait for
/// it, and each process's pid, parent, state, name and kernel wait channel. the run's user reads
/// all of it, the daemon's workers' included.
fn stalled(step: &str, operation: &str, number: u64) {
    eprintln!(
        "conformance: {:.3}s op {number} {step} {operation} unanswered for {} s; what the machine holds:",
        seconds(),
        STALL.as_secs()
    );
    let mut locked = std::collections::BTreeSet::new();
    match std::fs::read_to_string("/proc/locks") {
        Ok(locks) => {
            for line in locks.lines() {
                eprintln!("conformance: lock {line}");
                // the sixth field is the file, as major:minor:inode.
                if let Some(inode) = line
                    .split_ascii_whitespace()
                    .nth(5)
                    .and_then(|file| file.rsplit(':').next()?.parse::<u64>().ok())
                {
                    locked.insert(inode);
                }
            }
        }
        Err(error) => eprintln!("conformance: /proc/locks: {error}"),
    }
    // which file each lock is on, among the store's path locks and Nix's state, the places a
    // daemon worker locks: the VMs' daemons keep the default store.
    let lock_files = std::fs::read_dir("/nix/store")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".lock"))
        .map(|entry| entry.path());
    let state_files = ["/nix/var/nix/db", "/nix/var/nix/temproots", "/nix/var/nix"]
        .into_iter()
        .flat_map(|dir| std::fs::read_dir(dir).into_iter().flatten().flatten())
        .map(|entry| entry.path());
    for path in lock_files.chain(state_files) {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && locked.contains(&meta.ino())
        {
            eprintln!(
                "conformance: locked inode {} is {}",
                meta.ino(),
                path.display()
            );
        }
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let mut pids: Vec<u32> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect();
    pids.sort_unstable();
    for pid in pids {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some((name, mut rest)) = stat_fields(&stat) else {
            continue;
        };
        let (state, parent) = (rest.next().unwrap_or("?"), rest.next().unwrap_or("?"));
        let wchan = std::fs::read_to_string(format!("/proc/{pid}/wchan")).unwrap_or_default();
        eprintln!("conformance: process {pid} parent {parent} {state} {name} waits in {wchan}");
    }
    // each watched store's adds by the await they're at, and its operations slots: an add the
    // daemon never answers is reading, one that never got a connection is acquiring.
    for (name, store) in WATCHED_ADDS
        .lock()
        .expect("no panic holds the watched adds")
        .iter()
    {
        let now = store.now();
        eprintln!(
            "conformance: store {name} adds acquiring {} sending {} (on a source {}, on the socket {}) reading {}, bytes sent {}, slots free {}, idle connections {}",
            now.acquiring,
            now.sending,
            now.source,
            now.writing,
            now.reading,
            now.bytes,
            now.free_slots,
            now.idle
        );
    }
    // the process's NAR producers: a reader waiting for one while every one waits for a reader
    // nobody reads is an add that streams no more bytes and never ends.
    let producers = shikumi_transport::producers_now();
    eprintln!(
        "conformance: NAR producers bound {} free {} readers waiting {} producers blocked on a full channel {}",
        producers.bound, producers.free, producers.waiting, producers.blocked
    );
    // this process's own threads, whose wait channels it may read where the daemon's are hidden
    // from it: whether the client is sending, or waiting on the daemon or on itself.
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return;
    };
    for task in tasks.flatten() {
        let at = task.path();
        let stat = std::fs::read_to_string(at.join("stat")).unwrap_or_default();
        let Some((name, mut rest)) = stat_fields(&stat) else {
            continue;
        };
        let state = rest.next().unwrap_or("?");
        let wchan = std::fs::read_to_string(at.join("wchan")).unwrap_or_default();
        let syscall = std::fs::read_to_string(at.join("syscall")).unwrap_or_default();
        eprintln!(
            "conformance: thread {} {state} {name} waits in {wchan} syscall {}",
            task.file_name().to_string_lossy(),
            syscall.trim()
        );
    }
}

/// a process's or thread's name from its /proc `stat`, and the fields after it, state first. the
/// name is in parentheses and may hold spaces and parentheses itself, so it ends at the last `)`.
fn stat_fields(stat: &str) -> Option<(&str, std::str::SplitAsciiWhitespace<'_>)> {
    let (before, after) = stat.rsplit_once(')')?;
    let (_, name) = before.split_once('(')?;
    Some((name, after.split_ascii_whitespace()))
}

/// a store whose every operation is watched as [`watched`] says.
#[derive(Debug)]
pub(crate) struct Watched<T>(T);

impl<T> Watched<T> {
    pub(crate) fn new(store: T) -> Self {
        Self(store)
    }

    pub(crate) fn inner(&self) -> &T {
        &self.0
    }

    pub(crate) fn into_inner(self) -> T {
        self.0
    }
}

impl<T: StoreTransport + Sync> StoreTransport for Watched<T> {
    type Hold = T::Hold;

    async fn trust(&self) -> Result<Trust, TransportError> {
        watched("trust", self.0.trust()).await
    }

    async fn open(&self) -> Result<(), TransportError> {
        watched("open", self.0.open()).await
    }

    async fn options(&self) -> Result<ClientOptions, TransportError> {
        watched("options", self.0.options()).await
    }

    fn local(&self) -> bool {
        self.0.local()
    }

    fn operations(&self) -> Option<std::num::NonZeroUsize> {
        self.0.operations()
    }

    fn local_roots(&self) -> Option<LocalRoots> {
        self.0.local_roots()
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        watched("add-derivations", self.0.add_derivations(derivations)).await
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        watched("add-sources", self.0.add_sources(sources)).await
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        watched("build", self.0.build(targets, told)).await
    }

    async fn check(&self, targets: &[BuildTarget]) -> Result<Vec<bool>, TransportError> {
        watched("check", self.0.check(targets)).await
    }

    async fn hold(
        &self,
        hold: &Self::Hold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        watched("hold", self.0.hold(hold, paths)).await
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        watched("query-valid", self.0.query_valid(paths)).await
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        watched("query-path-info", self.0.query_path_info(paths)).await
    }

    // a reader opens nothing until it's read, and what it reads is the add's that takes it, so
    // the add is the operation that's watched.
    fn read_nar(&self, info: &PathInfo) -> NarReader {
        self.0.read_nar(info)
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        watched("add-roots", self.0.add_roots(roots)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // an operation that answers gives its answer back untouched; one that never answers fails
    // once its deadline passes, and the failure names the step it was in and the operation, so a
    // run that hangs says where.
    #[test]
    fn an_unanswered_operation_fails_naming_its_step_and_operation() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            step("a-step");
            let deadline = Duration::from_millis(50);
            let answered = within(deadline, "build", async { Ok(7) }).await;
            assert_eq!(answered.unwrap(), 7);
            let unanswered: Result<(), _> =
                within(deadline, "add-sources", std::future::pending()).await;
            let said = unanswered
                .expect_err("an operation that never answered passed")
                .to_string();
            assert!(
                said.contains("a-step") && said.contains("add-sources"),
                "the failure doesn't name its step and operation: {said}"
            );
        });
    }

    // a name holding a space and a `)` stays whole, and the state is the field after it.
    #[test]
    fn a_stat_s_name_ends_at_its_last_parenthesis() {
        let (name, mut rest) = stat_fields("12 (a ) b) S 1 12").unwrap();
        assert_eq!(name, "a ) b");
        assert_eq!((rest.next(), rest.next()), (Some("S"), Some("1")));
    }
}
