//! late adds: what a build hands its worktree when it returns before its last paths are in the
//! store, the worktree's ingest owner that adds them, and the settling by which a later build adds
//! the ones it reads first. what a build promises when it returns, the owner's lifetime and what
//! survives a crash, the locks that keep one adder per path and one generation writer at a time,
//! and the compiling lock that keeps the owner's adds off the worktree's compilers, are in
//! docs/explanation/architecture.md, under Execution.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use shikumi_derivation::{References, StoreDir, StoreName, StorePath};
use shikumi_outputs::{Generation, Generations, Rooted};
use shikumi_parallel::blocking;
use shikumi_state::lock;
use shikumi_state::turns::Turns;
use shikumi_state::{Database, Pending, Staged, StateError, Write};
use shikumi_trace::{Chain, Moment, Resource, Step, Trace, monotonic_ns};
use shikumi_transport::{SourceNar, StoreTransport};

use crate::EngineError;
use crate::lane::Lane;

/// beside a worktree's generations, the lock that serializes writing its named generation.
const LOCK: &str = "ingest.lock";
/// beside a worktree's generations, the directory of each pending path's lock.
const ADDING: &str = "adding";
/// in a build's handing directory, where its run directories go whole as it hands them over.
const RUNS: &str = "runs";
/// beside a worktree's generations, the lock a build holds shared from its run's setup until its
/// units are done, and its owner takes as a [`Lane`] for each chunk it adds and each piece of
/// its sweep: the owner's adds, the daemon's work for them among it, wait for the worktree's
/// compilers rather than run beside them.
const COMPILING: &str = "compiling.lock";
/// the most paths an owner adds in one chunk, which bounds how long a build waits for it.
const YIELDING_CHUNK: usize = 32;
/// how long a build waits for its worktree's compiling lock before it goes on beside the owner's
/// step in progress: a step the filesystem stalls costs a build this much at most, and an
/// ordinary one ends well inside it.
const PATIENCE: std::time::Duration = std::time::Duration::from_millis(50);

/// takes the descriptor `fd`, which the build that started this owner left open across its exec,
/// as this process's own. it's closed across any exec of this process's, so a program the owner
/// starts never holds a key's lock or a daemon connection the build handed over.
///
/// # Safety
///
/// `fd` has to be a descriptor this process owns and nothing else in it uses.
pub unsafe fn adopt(fd: std::os::fd::RawFd) -> io::Result<std::os::fd::OwnedFd> {
    // SAFETY: F_GETFD only reads the flags of whatever is at `fd`, and fails if nothing is.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFD only sets the flags of the descriptor just found open.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller promises `fd` is this process's and unused elsewhere, and it's open.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
}

/// the compiling lock of the worktree whose generations are in `roots`, which a build holds shared
/// while its units run, as a path.
pub fn compiling_lock(roots: &Path) -> PathBuf {
    roots.join(COMPILING)
}

/// the compiling lock of the worktree whose generations are in `roots`.
fn compiling_turns(roots: &Path) -> Turns {
    Turns::at(&compiling_lock(roots))
}

/// the compiling lane of the worktree whose generations are in `roots`, which its owner takes a
/// chunk at a time, giving way between steps to a build that waits.
fn compiling_lane(roots: &Path) -> Lane {
    Lane::new(compiling_turns(roots))
}

/// holds the worktree's compiling lock shared, for a build whose units are about to run, until
/// it's dropped: past the owner's step in progress, if one is, or, if that step is still running
/// after [`PATIENCE`], beside it, with no other piece of the owner's starting until it's dropped.
pub(crate) async fn compiling(
    generations: &Generations,
) -> Result<shikumi_state::turns::Shared, EngineError> {
    let turns = compiling_turns(generations.dir());
    blocking(move || turns.share_within(PATIENCE))
        .await
        .map_err(|source| EngineError::Io {
            path: compiling_lock(generations.dir()),
            source,
        })
}

/// who's adding, which says whether each chunk waits for the worktree's compilers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Adder {
    /// the worktree's owner, which takes the compiling lane for each chunk.
    Owner,
    /// a build adding what it reads, which holds that lane shared itself, or is about to.
    Build,
}

/// the most paths an adder locks and adds at once: each lock is an open file, so it's half the
/// descriptors the process can hold open without its table growing, read when the adder starts,
/// which leaves the rest for its connections and files whatever a handover's size, and keeps a
/// raised limit from growing the table behind the adder's threads.
fn lockable() -> usize {
    (shikumi_descriptors::room() / 2).max(1)
}
/// in a build's handing directory, the lock its build holds while it lives.
const LIVE: &str = ".live";
/// beside a worktree's generations, the lock every owner holds shared while it runs, until what
/// it did is written down, and a wait for the worktree's owners takes whole.
const RUNNING: &str = "running.lock";

/// the most NAR bytes a build hands its worktree's owner, its adds in flight and its snapshots
/// together. their bytes are on disk already, so this bounds how long a later build can wait on
/// what it reads, not what the handover keeps; past it the build adds them itself.
const LATE: u64 = 1 << 30;

/// why a pending path wasn't added. its record goes with its staged copy, and the unit that made
/// it runs again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Discarded {
    /// the store refused it, as it refuses bytes that don't give the path they were recorded
    /// under: a staged copy changed, or one a crash left part written.
    Refused(String),
    /// it refers to a path the store doesn't have and nothing pending gives.
    Lost(StorePath),
    /// it refers to a pending path that was discarded.
    Under(StorePath),
    /// the kept tree it's read from has no lock to keep it, so its bytes could be changing.
    Unkept(PathBuf),
    /// its staged copy isn't there, as when its build died between recording it and moving it.
    Gone(PathBuf),
    /// its worktree is gone.
    Orphaned,
}

impl fmt::Display for Discarded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(f, "the store refused its staged copy: {why}"),
            Self::Lost(path) => write!(f, "it refers to {path}, which the store doesn't have"),
            Self::Under(path) => write!(f, "it refers to {path}, which was discarded"),
            Self::Unkept(lock) => write!(f, "its kept tree's lock {} is gone", lock.display()),
            Self::Gone(copy) => write!(f, "its staged copy {} isn't there", copy.display()),
            Self::Orphaned => f.write_str("its worktree is gone"),
        }
    }
}

/// a pending path that wasn't added, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discard {
    pub path: StorePath,
    pub why: Discarded,
}

impl fmt::Display for Discard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} was pending and isn't added: {}", self.path, self.why)
    }
}

/// what adding pending paths did.
#[derive(Debug, Default)]
pub struct LateAdds {
    pub added: Vec<StorePath>,
    pub discarded: Vec<Discard>,
    /// the NAR bytes sent for the units' outputs, and for the sources they refer to, which a
    /// build that waited would have sent itself; a snapshot's count as neither.
    pub output_bytes: u64,
    pub source_bytes: u64,
}

impl LateAdds {
    fn extend(&mut self, other: LateAdds) {
        self.added.extend(other.added);
        self.discarded.extend(other.discarded);
        self.output_bytes += other.output_bytes;
        self.source_bytes += other.source_bytes;
    }
}

/// what a build hands its worktree: a directory of its own under the state directory's pending
/// one, made at its first use and kept by its lock while the build lives, the worktree's
/// generations, and the worktree's ingest lock, held from the first record to the last.
#[derive(Debug)]
pub(crate) struct Handing {
    /// the directory, and the same under the state directory's pending one on disk, for outputs
    /// that ran on disk once the memory filesystem the first is on filled, made and kept by its
    /// lock from their first.
    dir: crate::WorkPlace,
    generations: Generations,
    begun: tokio::sync::OnceCell<HandingLocks>,
    begun_on_disk: tokio::sync::OnceCell<File>,
    /// the NAR bytes handed over so far, within [`LATE`].
    bytes: AtomicU64,
    /// every path recorded pending, with where its bytes are.
    recorded: std::sync::Mutex<BTreeMap<StorePath, PathBuf>>,
    /// whether the build handed its runs' keeps to the owner, whose publishes then go in the
    /// generation the owner writes.
    keeps: std::sync::atomic::AtomicBool,
}

/// what a handing holds once begun: the worktree's ingest lock and its own directory's, with
/// when the begin that took them asked for the ingest lock and was granted it, if it had to wait.
#[derive(Debug)]
struct HandingLocks {
    _ingest: File,
    _live: File,
    waited: Option<(u64, u64)>,
}

impl Handing {
    /// a build's handing for the worktree whose generations are `generations`, under `pending`,
    /// the state directory's place for pending paths.
    pub(crate) fn new(late: &crate::Late, generations: Generations) -> Self {
        let name = format!("{}-{}", std::process::id(), monotonic_ns());
        Self {
            dir: late.pending.join(&name),
            generations,
            begun: tokio::sync::OnceCell::new(),
            begun_on_disk: tokio::sync::OnceCell::new(),
            bytes: AtomicU64::new(0),
            recorded: std::sync::Mutex::default(),
            keeps: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// whether [`Handing::begin`] has taken the worktree's ingest lock.
    pub(crate) fn begun(&self) -> bool {
        self.begun.initialized()
    }

    /// says the build handed its runs' keeps to the owner. [`Handing::begin`] comes first.
    pub(crate) fn hand_keeps(&self) {
        self.keeps.store(true, Ordering::SeqCst);
    }

    /// the build's directory for what it hands over.
    pub(crate) fn dir(&self) -> &Path {
        &self.dir.dir
    }

    /// where the build's run directories go whole as it hands them over, in its directory on
    /// each one's filesystem.
    pub(crate) fn runs(&self) -> crate::WorkPlace {
        self.dir.map(|dir| dir.join(RUNS))
    }

    /// makes the build's directory on disk and takes its lock, once, before any output there is
    /// recorded, a wait for it recorded in `trace`. [`Handing::begin`] comes first.
    pub(crate) async fn begin_on_disk(&self, trace: &Trace) -> Result<(), EngineError> {
        let Some(disk) = self.dir.disk.clone() else {
            return Ok(());
        };
        self.begun_on_disk
            .get_or_try_init(|| async {
                let (at, on_wait) = (disk.clone(), trace.lock_waits().on_wait());
                blocking(move || {
                    std::fs::create_dir_all(&at)?;
                    lock::take(&at.join(LIVE), on_wait)
                })
                .await
                .map_err(|source| EngineError::Io { path: disk, source })
            })
            .await
            .map(drop)
    }

    /// takes `bytes` of the handover's room, if they fit.
    pub(crate) fn reserve(&self, bytes: u64) -> bool {
        let mut taken = self.bytes.load(Ordering::SeqCst);
        loop {
            let Some(total) = taken.checked_add(bytes).filter(|total| *total <= LATE) else {
                return false;
            };
            match self
                .bytes
                .compare_exchange_weak(taken, total, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return true,
                Err(now) => taken = now,
            }
        }
    }

    /// whether the build left the owner anything: a path recorded pending, or its runs' keeps.
    pub(crate) fn handed(&self) -> bool {
        !self.taken().is_empty() || self.keeps.load(Ordering::SeqCst)
    }

    /// every path the build recorded pending, with where its bytes are.
    pub(crate) fn recorded(&self) -> BTreeMap<StorePath, PathBuf> {
        self.taken().clone()
    }

    fn taken(&self) -> std::sync::MutexGuard<'_, BTreeMap<StorePath, PathBuf>> {
        self.recorded
            .lock()
            .expect("no panic holds the handing's records")
    }

    /// takes the worktree's ingest lock, says the worktree has paths on their way and makes the
    /// build's directory, once, before any path is recorded, so a crash after a record finds it.
    /// a wait for either lock is recorded in `trace`, and a wait for the ingest lock on `chain`
    /// too, as [`ingest_lock`] puts it, since another build's owner holds that one.
    pub(crate) async fn begin(
        &self,
        (trace, chain): (&Trace, &mut Chain),
    ) -> Result<(), EngineError> {
        let called = monotonic_ns();
        let locks = self
            .begun
            .get_or_try_init(|| async {
                let (generations, dir) = (self.generations.clone(), self.dir.dir.clone());
                let waits = trace.lock_waits().clone();
                blocking(move || {
                    let mut asked = None;
                    let on_wait = waits.on_wait();
                    let ingest = lock::take(&generations.dir().join(LOCK), |at| {
                        asked = Some(monotonic_ns());
                        on_wait(at)
                    })?;
                    let waited = asked.map(|asked| (asked, monotonic_ns()));
                    generations.begin_pending()?;
                    std::fs::create_dir_all(&dir)?;
                    let live = lock::take(&dir.join(LIVE), waits.on_wait())?;
                    Ok(HandingLocks {
                        _ingest: ingest,
                        _live: live,
                        waited,
                    })
                })
                .await
                .map_err(|source| EngineError::Io {
                    path: self.generations.dir().to_owned(),
                    source,
                })
            })
            .await?;
        // a caller that came while the first was still waiting for the lock waited for the same
        // grant, from its own call; one that came after the grant waited for nothing.
        if let Some((asked, granted)) = locks.waited
            && called < granted
        {
            chain.queued(Resource::Ingest, called.max(asked), granted);
        }
        Ok(())
    }

    /// records `pending` for the worktree, in one transaction after what `first` writes. its
    /// bytes are moved where the records say after this, so a crash between leaves a record whose
    /// bytes the store refuses, never bytes no record names.
    pub(crate) async fn record(
        &self,
        database: &Database,
        pending: Vec<Pending>,
        first: impl FnOnce(&Write<'_>) -> Result<(), StateError> + Send + 'static,
    ) -> Result<(), EngineError> {
        self.taken().extend(
            pending
                .iter()
                .map(|pending| (pending.path.clone(), pending.staged.at().to_owned())),
        );
        let worktree = self.generations.dir().to_owned();
        database
            .write_blocking(move |write| {
                first(write)?;
                write.record_pending(&worktree, &pending)
            })
            .await?;
        Ok(())
    }

    /// names what the worktree's next generation roots, for its owner to write once the paths
    /// recorded pending are in the store.
    pub(crate) async fn root(&self, rooted: Rooted) -> Result<(), EngineError> {
        let generations = self.generations.clone();
        blocking(move || generations.record_pending(&rooted))
            .await
            .map_err(|source| EngineError::Io {
                path: self.generations.dir().to_owned(),
                source,
            })
    }
}

/// writes `rooted` as the worktree's next generation, the one way anything writes one, under the
/// worktree's ingest lock, which the caller holds. what the write added goes in `trace`.
pub(crate) async fn write_generation<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    generations: &Generations,
    (rooted, valid): (Rooted, &BTreeSet<StorePath>),
    hold: &T::Hold,
    (trace, chain): (&Trace, &mut Chain),
) -> Result<Generation, EngineError> {
    let written = trace
        .time_step(
            chain,
            Step::Rooting,
            None,
            generations.write_known(
                store,
                dir,
                rooted,
                hold,
                valid,
                trace.lock_waits().on_wait(),
            ),
        )
        .await?;
    crate::added(trace, dir, &written.added);
    // every printed link here was made by a build that named its set under this lock before this
    // writer took it, and the set written is the last one named, so each link's paths are rooted
    // now or its build was superseded by a later one of the worktree's.
    let clearing = generations.clone();
    blocking(move || clearing.clear_printed())
        .await
        .map_err(|source| EngineError::Io {
            path: generations.dir().to_owned(),
            source,
        })?;
    Ok(written.generation)
}

/// roots `printed`, what a build that hands its last adds to the worktree's owner printed or
/// linked for the person at a store path, until the worktree's next generation is written, so a
/// collection between the build's return and its owner's hold, or one after an owner that never
/// ran, takes none of it. `printed` has to be valid and held by the caller. the root's three steps
/// follow `chain`, the build's end, as spans of their own: holding its manifest tree, adding what
/// the store lacked of it, and rooting it. the trace names the manifests it added.
pub async fn root_printed<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    generations: &Generations,
    printed: BTreeSet<StorePath>,
    (trace, chain): (&Trace, &mut Chain),
) -> Result<(), EngineError> {
    static ROOTED: AtomicU64 = AtomicU64::new(0);
    if printed.is_empty() {
        return Ok(());
    }
    // the name keeps one process's builds, and different processes' builds, apart; nothing
    // orders by it.
    let name = format!(
        "{}-{}",
        std::process::id(),
        ROOTED.fetch_add(1, Ordering::Relaxed)
    );
    let hold = T::Hold::default();
    let held = async {
        let mut root = generations
            .printed(dir, printed, &name)
            .await
            .map_err(|source| EngineError::Io {
                path: generations.dir().to_owned(),
                source,
            })?;
        root.hold(store, &hold).await?;
        Ok::<_, EngineError>(root)
    };
    let mut root = trace.time_step(chain, Step::Hold, None, held).await?;
    let added = trace
        .time_step(chain, Step::OutputAdd, None, root.add(store, dir))
        .await?;
    crate::added(trace, dir, &added);
    trace
        .time_step(chain, Step::Rooting, None, root.root(store))
        .await?;
    drop(hold);
    Ok(())
}

/// after a build that handed nothing over wrote its generation, under the worktree's ingest lock:
/// what an earlier build named is older than it, so the owner mustn't write it. the worktree
/// still says it has paths on their way while any row is left.
pub(crate) async fn supersede(
    database: &Database,
    generations: &Generations,
) -> Result<(), EngineError> {
    if !generations.has_pending() {
        return Ok(());
    }
    let left = !rows_of(database, generations.dir()).await?.is_empty();
    let superseded = generations.clone();
    blocking(move || {
        if left {
            superseded.supersede_pending()
        } else {
            superseded.clear_pending()
        }
    })
    .await
    .map_err(|source| EngineError::Io {
        path: generations.dir().to_owned(),
        source,
    })
}

/// the worktree's ingest lock, taken on the blocking pool, its wait recorded on `chain` and, with
/// the lock's path, in `trace`.
pub(crate) async fn ingest_lock(
    generations: &Generations,
    (trace, chain): (&Trace, &mut Chain),
) -> Result<File, EngineError> {
    let path = generations.dir().join(LOCK);
    let (at, on_wait) = (path.clone(), trace.lock_waits().on_wait());
    let (file, waited) = blocking(move || {
        let mut asked = None;
        let file = lock::take(&at, |at| {
            asked = Some(monotonic_ns());
            on_wait(at)
        })?;
        Ok::<_, io::Error>((file, asked.map(|asked| (asked, monotonic_ns()))))
    })
    .await
    .map_err(|source| EngineError::Io { path, source })?;
    if let Some((asked, granted)) = waited {
        chain.queued(Resource::Ingest, asked, granted);
    }
    Ok(file)
}

/// waits until every owner of the worktree whose generations are `generations` has finished and
/// written down what it did.
pub async fn wait(generations: &Generations) -> Result<(), EngineError> {
    let path = generations.dir().join(RUNNING);
    let at = path.clone();
    blocking(move || lock::take(&at, |_| {}))
        .await
        .map(drop)
        .map_err(|source| EngineError::Io { path, source })
}

/// a worktree's ingest owner, holding temporary roots on everything its pending paths refer to
/// that's in the store already, and a shared lock on every kept tree a pending source is read
/// from. the build that handed them over still holds both when it calls [`Owner::hold`], so
/// nothing they name can go in between.
#[derive(Debug)]
pub struct Owner<T: StoreTransport> {
    store: Arc<T>,
    database: Database,
    dir: StoreDir,
    generations: Generations,
    /// the state directory's places for pending paths, in memory and on disk, which the owner
    /// sweeps of what nothing names.
    pending: Vec<PathBuf>,
    hold: T::Hold,
    /// what the pending rows refer to outside them that the store had when the owner held it.
    valid: BTreeSet<StorePath>,
    trees: Trees,
    running: File,
    /// the snapshots the owner published for the runs a build handed it, added or found in the
    /// store, which go in the generation it writes.
    published: Vec<StorePath>,
}

/// what an owner's keeps of a build's runs came to: the work products their sessions kept from
/// their seeds, and what went wrong, which costs speed and fails nothing.
#[derive(Debug, Default)]
pub struct KeptRuns {
    pub reused: u64,
    pub warnings: Vec<String>,
}

/// the kept trees pending sources are read from: the shared locks taken on them, and the locks
/// that couldn't be.
#[derive(Debug, Default)]
struct Trees {
    _held: Vec<File>,
    gone: BTreeSet<PathBuf>,
}

/// what an owner did. it keeps the worktree's ingest lock until it's dropped, so whoever ran the
/// owner can write down what it did before anything waiting on the lock reads it.
#[derive(Debug)]
pub struct Ingested {
    pub added: LateAdds,
    /// the generation it wrote, if the last build named one.
    pub generation: Option<Generation>,
    _locked: File,
    running: File,
}

/// an owner's share of the worktree's running lock, which a wait for the worktree's owners waits
/// out: held while the owner removes what keeping sessions set aside, once it has let the
/// worktree's ingest lock go, so a build waits for none of it and a wait for the owner waits for
/// all of it.
#[derive(Debug)]
pub struct Running {
    _held: File,
}

impl Running {
    /// the open lock file, whose holder keeps the share for as long as it's open: a child
    /// process given it keeps the share after its parent has gone.
    pub fn into_file(self) -> File {
        self._held
    }
}

impl Ingested {
    /// lets the worktree's ingest lock go and keeps the running lock.
    pub fn into_running(self) -> Running {
        Running {
            _held: self.running,
        }
    }
}

/// takes a share of the running lock of the worktree whose generations are `generations`, for a
/// remover started on its own.
pub async fn running(generations: &Generations) -> Result<Running, EngineError> {
    let path = generations.dir().join(RUNNING);
    let at = path.clone();
    blocking(move || lock::share(&at))
        .await
        .map(|held| Running { _held: held })
        .map_err(|source| EngineError::Io { path, source })
}

impl<T: StoreTransport + Send + Sync + 'static> Owner<T> {
    /// takes what the worktree whose generations are in `roots` has pending into an owner's
    /// keeping: the kept trees' locks, then temporary roots on what its paths refer to. `pending`
    /// is the state directory's place for pending paths.
    pub async fn hold(
        store: Arc<T>,
        database: Database,
        dir: StoreDir,
        roots: &Path,
        pending: Vec<PathBuf>,
    ) -> Result<Self, EngineError> {
        let generations = generations_at(roots).await?;
        let running = {
            let at = roots.join(RUNNING);
            blocking(move || lock::share(&at))
                .await
                .map_err(|source| EngineError::Io {
                    path: roots.join(RUNNING),
                    source,
                })?
        };
        let rows = rows_of(&database, roots).await?;
        let trees = keep_trees(&rows).await;
        let hold = T::Hold::default();
        let valid = store.hold(&hold, &outside(&rows)).await?;
        Ok(Self {
            store,
            database,
            dir,
            generations,
            pending,
            hold,
            valid,
            trees,
            running,
            published: Vec::new(),
        })
    }

    /// keeps the session of each run a build handed over at once, whatever the worktree's
    /// compilers are doing, then publishes those that publish, each a piece of the worktree's
    /// compiling lane, so a build of the worktree that starts meets the piece in progress at most.
    /// why the keeps don't wait is in docs/explanation/architecture.md, under Execution's rule
    /// against file work beside a compiler. a key's lock goes as its slot is kept, and a publish
    /// takes it again. each keep and each publish is a span of the run's in `trace`, ending as the
    /// key's lock goes. a snapshot it added goes in `trace` as added; one the store had is rooted
    /// all the same, and named nowhere.
    pub async fn keep_runs(&mut self, keeps: Vec<crate::HandedKeep>, trace: &Trace) -> KeptRuns {
        let mut kept = KeptRuns::default();
        let Some(sessions) = keeps.first().map(|keep| keep.sessions().to_owned()) else {
            return kept;
        };
        let lane = compiling_lane(self.generations.dir());
        let Kept {
            reused,
            publishes,
            warnings,
            timed,
        } = blocking(move || keep_all(&sessions, keeps)).await;
        kept.reused = reused;
        kept.warnings = warnings;
        // the keeps and the publishes after them follow one another, so a publish's wait for the
        // lane shows as the gap before it.
        let mut chain = Chain::start();
        for (name, start_ns, end_ns) in &timed {
            run_span(trace, &mut chain, name, *start_ns, *end_ns);
        }
        for publish in publishes {
            let held = {
                let lane = lane.clone();
                blocking(move || lane.hold()).await
            };
            let piece = match held {
                Ok(piece) => piece,
                Err(error) => {
                    kept.warnings
                        .push(format!("waiting for the worktree's compilers: {error}"));
                    break;
                }
            };
            let name = publish.name().clone();
            let start = trace.now();
            let published = publish
                .publish(&*self.store, &self.hold, &self.database, &self.dir)
                .await;
            run_span(trace, &mut chain, &name, start, trace.now());
            drop(piece);
            match published {
                Ok(Some(published)) => {
                    crate::added(trace, &self.dir, published.added());
                    self.published.push(published.into_path());
                }
                Ok(None) => {}
                Err(error) => kept
                    .warnings
                    .push(format!("publishing a kept session: {error}")),
            }
        }
        kept
    }

    /// adds every path pending for the worktree, its own and any a build records meanwhile, each
    /// under its path's lock; then, under the worktree's ingest lock, writes the generation the
    /// last build named and clears it, once no row is left; then sweeps what nothing names. what
    /// it did goes in `trace`, the lock's wait on `chain`.
    pub async fn run(self, trace: &Trace, chain: &mut Chain) -> Result<Ingested, EngineError> {
        let mut added = LateAdds::default();
        let roots = self.generations.dir().to_owned();
        let locked = loop {
            let rows = rows_of(&self.database, &roots).await?;
            if rows.is_empty() {
                // what was named is written only once nothing is left, which no lock holder can
                // change: a build records its rows under the lock.
                let locked = ingest_lock(&self.generations, (trace, chain)).await?;
                if rows_of(&self.database, &roots).await?.is_empty() {
                    break locked;
                }
                continue;
            }
            let adding = Adding {
                store: &*self.store,
                known: &self.valid,
                database: &self.database,
                dir: &self.dir,
                roots: &roots,
                hold: &self.hold,
                gone_trees: &self.trees.gone,
                adder: Adder::Owner,
            };
            added.extend(adding.add(rows, trace, chain).await?);
        };
        let named = {
            let generations = self.generations.clone();
            blocking(move || generations.pending())
                .await
                .map_err(|source| EngineError::Io {
                    path: roots.clone(),
                    source,
                })?
        };
        let generation = match named.and_then(|named| named.rooted) {
            Some(mut rooted) => {
                // the snapshots the owner published for the build that named the set.
                rooted.snapshots.extend(self.published.iter().cloned());
                let live: Vec<StorePath> = rooted.live().into_iter().collect();
                let valid = self.store.hold(&self.hold, &live).await?;
                let rooted = Rooted {
                    outputs: rooted.outputs.intersection(&valid).cloned().collect(),
                    snapshots: rooted.snapshots.intersection(&valid).cloned().collect(),
                };
                let generation = write_generation(
                    &*self.store,
                    &self.dir,
                    &self.generations,
                    (rooted, &valid),
                    &self.hold,
                    (trace, chain),
                )
                .await?;
                Some(generation)
            }
            None => None,
        };
        let generations = self.generations.clone();
        blocking(move || generations.clear_pending())
            .await
            .map_err(|source| EngineError::Io {
                path: roots.clone(),
                source,
            })?;
        added.extend(sweep_in_lane(&roots, &self.database, &self.pending).await?);
        Ok(Ingested {
            added,
            generation,
            _locked: locked,
            running: self.running,
        })
    }
}

/// the generations at `roots`, with the keep count the build that named one gave, or the
/// default where nothing's named.
async fn generations_at(roots: &Path) -> Result<Generations, EngineError> {
    let at = roots.to_owned();
    blocking(move || {
        let default = Generations::new(&at, std::num::NonZeroUsize::MIN);
        let keep = default
            .pending()?
            .map_or_else(|| default.keep(), |named| named.keep);
        Ok(Generations::new(&at, keep))
    })
    .await
    .map_err(|source: io::Error| EngineError::Io {
        path: roots.to_owned(),
        source,
    })
}

async fn rows_of(database: &Database, roots: &Path) -> Result<Vec<Pending>, EngineError> {
    let roots = roots.to_owned();
    Ok(database
        .read_blocking(move |read| read.pending(&roots))
        .await?)
}

/// the store paths `rows` refer to that none of them gives.
fn outside(rows: &[Pending]) -> Vec<StorePath> {
    let pending: HashSet<&StorePath> = rows.iter().map(|row| &row.path).collect();
    rows.iter()
        .flat_map(|row| row.references.iter())
        .filter(|reference| !pending.contains(reference))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// shared locks on every kept tree a pending source of `rows` is read from; a lock that's gone is
/// named, and the rows read from it are discarded rather than read from a tree that may change.
async fn keep_trees(rows: &[Pending]) -> Trees {
    let locks: BTreeSet<PathBuf> = rows
        .iter()
        .filter_map(|row| match &row.staged {
            Staged::Source { lock, .. } => Some(lock.clone()),
            Staged::Output(_) | Staged::Snapshot { .. } => None,
        })
        .collect();
    blocking(move || {
        let mut trees = Trees::default();
        for lock in locks {
            let shared = File::open(&lock).and_then(|file| file.lock_shared().map(|()| file));
            match shared {
                Ok(file) => trees._held.push(file),
                Err(_) => {
                    trees.gone.insert(lock);
                }
            }
        }
        trees
    })
    .await
}

/// adds pending paths of one worktree, each under its lock.
struct Adding<'a, T: StoreTransport> {
    store: &'a T,
    /// paths `hold` already holds and the store has, which aren't asked again.
    known: &'a BTreeSet<StorePath>,
    database: &'a Database,
    dir: &'a StoreDir,
    /// the worktree, by its generations' directory.
    roots: &'a Path,
    hold: &'a T::Hold,
    gone_trees: &'a BTreeSet<PathBuf>,
    adder: Adder,
}

impl<T: StoreTransport + Send + Sync + 'static> Adding<'_, T> {
    /// adds `rows`, the rows it discards first and each other after the pending rows among them
    /// it refers to, as many at once as it may lock: it takes each of a chunk's locks, in path
    /// order, reads the chunk's rows again under them, since another adder may have taken some,
    /// and adds what's left in one hold and one add, rather than a level at a time, each waiting
    /// on the one before; then it lets the locks go before the next chunk. so an adder holds at
    /// most [`lockable`] locks and never waits for one while it holds another chunk's; a build
    /// that wants one path waits for the add that path is in.
    async fn add(
        &self,
        rows: Vec<Pending>,
        trace: &Trace,
        chain: &mut Chain,
    ) -> Result<LateAdds, EngineError> {
        let mut added = LateAdds::default();
        let (kept, discarded) = self.sort(rows, trace, chain).await?;
        let (dropping, mut why): (Vec<Pending>, HashMap<StorePath, Discarded>) = discarded
            .into_iter()
            .map(|(row, why)| {
                let path = row.path.clone();
                (row, (path, why))
            })
            .unzip();
        // a path discarded or refused takes every row above it with it, which comes after it.
        let mut refused: HashSet<StorePath> = why.keys().cloned().collect();
        let lockable = match self.adder {
            Adder::Owner => lockable().min(YIELDING_CHUNK),
            Adder::Build => lockable(),
        };
        let lane = compiling_lane(self.roots);
        let mut order = dropping
            .into_iter()
            .chain(levels(kept).into_iter().flatten())
            .peekable();
        while order.peek().is_some() {
            let _chunk =
                match self.adder {
                    Adder::Owner => {
                        let lane = lane.clone();
                        Some(blocking(move || lane.hold()).await.map_err(|source| {
                            EngineError::Io {
                                path: compiling_lock(self.roots),
                                source,
                            }
                        })?)
                    }
                    Adder::Build => None,
                };
            let chunk: Vec<Pending> = order.by_ref().take(lockable).collect();
            let mut paths: Vec<StorePath> = chunk.iter().map(|row| row.path.clone()).collect();
            paths.sort();
            let _locks = self.lock(&paths, (trace, chain)).await?;
            let left: HashSet<StorePath> = rows_of(self.database, self.roots)
                .await?
                .into_iter()
                .map(|row| row.path)
                .collect();
            let (discard, add): (Vec<Pending>, Vec<Pending>) = chunk
                .into_iter()
                .filter(|row| left.contains(&row.path))
                .partition(|row| {
                    why.contains_key(&row.path)
                        || row.references.iter().any(|path| refused.contains(path))
                });
            for row in &discard {
                let because = why.remove(&row.path).unwrap_or_else(|| {
                    let below = row
                        .references
                        .iter()
                        .find(|path| refused.contains(*path))
                        .expect("a row above a refused one refers to it");
                    Discarded::Under(below.clone())
                });
                refused.insert(row.path.clone());
                added.discarded.push(Discard {
                    path: row.path.clone(),
                    why: because,
                });
            }
            self.done(&discard).await?;
            let before = added.discarded.len();
            self.add_chunk(add, &mut added, trace, chain).await?;
            refused.extend(
                added.discarded[before..]
                    .iter()
                    .map(|discard| discard.path.clone()),
            );
        }
        Ok(added)
    }

    /// the adding locks of `paths`, which are in path order, waiting while another adder holds
    /// any; a wait goes on `chain`, since what that adder was adding is in the store or
    /// discarded once it's over, and each lock's own in `trace`.
    async fn lock(
        &self,
        paths: &[StorePath],
        (trace, chain): (&Trace, &mut Chain),
    ) -> Result<Vec<File>, EngineError> {
        let adding = self.roots.join(ADDING);
        let waits = trace.lock_waits().clone();
        let names: Vec<String> = paths
            .iter()
            .map(|path| path.base_name().to_owned())
            .collect();
        let (locks, waited) = blocking(move || {
            let mut asked = None;
            let locks = names
                .iter()
                .map(|name| {
                    lock::take(&adding.join(name), |at| {
                        asked.get_or_insert_with(monotonic_ns);
                        waits.on_wait()(at)
                    })
                })
                .collect::<io::Result<Vec<File>>>()
                .map_err(|source| EngineError::Io {
                    path: adding,
                    source,
                })?;
            Ok::<_, EngineError>((locks, asked.map(|asked| (asked, monotonic_ns()))))
        })
        .await?;
        if let Some((asked, granted)) = waited {
            chain.queued(Resource::Ingest, asked, granted);
        }
        Ok(locks)
    }

    /// `rows` split into those to add and those to discard, with why: a row read from a kept
    /// tree whose lock is gone, one referring to a path the store doesn't have that no row gives,
    /// and every row above a discarded one.
    async fn sort(
        &self,
        rows: Vec<Pending>,
        trace: &Trace,
        chain: &mut Chain,
    ) -> Result<(Vec<Pending>, Vec<(Pending, Discarded)>), EngineError> {
        let asked: Vec<StorePath> = outside(&rows)
            .into_iter()
            .filter(|path| !self.known.contains(path))
            .collect();
        let mut valid = self.known.clone();
        if !asked.is_empty() {
            valid.extend(
                trace
                    .time_step(chain, Step::Hold, None, self.store.hold(self.hold, &asked))
                    .await?,
            );
        }
        let mut why: HashMap<StorePath, Discarded> = HashMap::new();
        for row in &rows {
            if let Staged::Source { lock, .. } = &row.staged
                && self.gone_trees.contains(lock)
            {
                why.insert(row.path.clone(), Discarded::Unkept(lock.clone()));
            }
        }
        let staged: Vec<PathBuf> = rows.iter().map(|row| row.staged.at().to_owned()).collect();
        let there: Vec<bool> = blocking(move || {
            staged
                .iter()
                .map(|copy| copy.symlink_metadata().is_ok())
                .collect()
        })
        .await;
        for (row, there) in rows.iter().zip(there) {
            if !there {
                why.entry(row.path.clone())
                    .or_insert_with(|| Discarded::Gone(row.staged.at().to_owned()));
            }
        }
        let pending: HashSet<&StorePath> = rows.iter().map(|row| &row.path).collect();
        for row in &rows {
            if let Some(lost) = row
                .references
                .iter()
                .find(|reference| !pending.contains(reference) && !valid.contains(*reference))
            {
                why.entry(row.path.clone())
                    .or_insert_with(|| Discarded::Lost(lost.clone()));
            }
        }
        // a discard reaches every row above it, once each, through a map from each path to the
        // rows that refer to it.
        let mut above: HashMap<&StorePath, Vec<&StorePath>> = HashMap::new();
        for row in &rows {
            for reference in row.references.iter().filter(|r| pending.contains(r)) {
                above.entry(reference).or_default().push(&row.path);
            }
        }
        let mut reached: Vec<StorePath> = why.keys().cloned().collect();
        while let Some(path) = reached.pop() {
            for over in above.get(&path).into_iter().flatten() {
                if !why.contains_key(*over) {
                    why.insert((*over).clone(), Discarded::Under(path.clone()));
                    reached.push((*over).clone());
                }
            }
        }
        let (kept, discarded): (Vec<Pending>, Vec<Pending>) = rows
            .into_iter()
            .partition(|row| !why.contains_key(&row.path));
        let discarded = discarded
            .into_iter()
            .map(|row| {
                let because = why.remove(&row.path).expect("a discarded row has its why");
                (row, because)
            })
            .collect();
        Ok((kept, discarded))
    }

    /// adds the rows the store lacks of `chunk`, which come after the rows they refer to, in one
    /// hold and one add; if the store refuses the add, each alone, in order, so one changed copy
    /// discards only its own path and the rows above it. a held row the store has already is one
    /// its build stopped adding that landed once the build had let go: the build held it missing
    /// last, so it's named added here, where it's found, and nowhere else. an unheld row the store
    /// has may be a path it had before the build, so it's forgotten with its copy and named
    /// nowhere.
    async fn add_chunk(
        &self,
        chunk: Vec<Pending>,
        added: &mut LateAdds,
        trace: &Trace,
        chain: &mut Chain,
    ) -> Result<(), EngineError> {
        let paths: Vec<StorePath> = chunk.iter().map(|row| row.path.clone()).collect();
        let valid = trace
            .time_step(chain, Step::Hold, None, self.store.hold(self.hold, &paths))
            .await?;
        let (present, missing): (Vec<Pending>, Vec<Pending>) =
            chunk.into_iter().partition(|row| valid.contains(&row.path));
        let (present, had): (Vec<Pending>, Vec<Pending>) =
            present.into_iter().partition(|row| row.held);
        self.done(&had).await?;
        if missing.is_empty() {
            return self.landed(present, Vec::new(), added, trace).await;
        }
        let mut sources = Vec::with_capacity(missing.len());
        for row in &missing {
            sources.push(source(row, self.dir).await?);
        }
        let batch = trace
            .time_step(
                chain,
                Step::OutputAdd,
                None,
                self.store.add_sources(sources),
            )
            .await;
        let sent = match batch {
            Ok(()) => missing,
            Err(_) => {
                let mut landed = Vec::with_capacity(missing.len());
                let mut failed: HashSet<StorePath> = HashSet::new();
                for row in missing {
                    if let Some(below) = row.references.iter().find(|path| failed.contains(*path)) {
                        added.discarded.push(Discard {
                            path: row.path.clone(),
                            why: Discarded::Under(below.clone()),
                        });
                        failed.insert(row.path.clone());
                        self.done(std::slice::from_ref(&row)).await?;
                        continue;
                    }
                    let one = vec![source(&row, self.dir).await?];
                    match self.store.add_sources(one).await {
                        Ok(()) => landed.push(row),
                        Err(error) => {
                            added.discarded.push(Discard {
                                path: row.path.clone(),
                                why: Discarded::Refused(error.to_string()),
                            });
                            failed.insert(row.path.clone());
                            self.done(std::slice::from_ref(&row)).await?;
                        }
                    }
                }
                landed
            }
        };
        self.landed(present, sent, added, trace).await
    }

    /// names `present`, the rows found in the store, and `sent`, the rows this adder's add put
    /// there, as added, counts the bytes it sent, records each snapshot among them, and forgets
    /// them all.
    async fn landed(
        &self,
        present: Vec<Pending>,
        sent: Vec<Pending>,
        added: &mut LateAdds,
        trace: &Trace,
    ) -> Result<(), EngineError> {
        for row in &sent {
            match row.staged {
                Staged::Output(_) => added.output_bytes += row.nar_size,
                Staged::Source { .. } => added.source_bytes += row.nar_size,
                Staged::Snapshot { .. } => {}
            }
        }
        let mut landed = present;
        landed.extend(sent);
        if landed.is_empty() {
            return Ok(());
        }
        let paths: Vec<StorePath> = landed.iter().map(|row| row.path.clone()).collect();
        crate::added(trace, self.dir, &paths);
        added.added.extend(paths);
        // a snapshot is recorded only once it's in the store, as one published in a build is.
        let snapshots: Vec<_> = landed
            .iter()
            .filter_map(|row| row.staged.snapshot(&row.path))
            .collect();
        if !snapshots.is_empty() {
            self.database
                .write_blocking(move |write| {
                    snapshots
                        .iter()
                        .try_for_each(|snapshot| write.record_snapshot(snapshot))
                })
                .await?;
        }
        self.done(&landed).await
    }

    /// forgets `rows` and removes the bytes they were staged as, apart from kept source trees,
    /// which aren't the owner's.
    async fn done(&self, rows: &[Pending]) -> Result<(), EngineError> {
        if rows.is_empty() {
            return Ok(());
        }
        let paths: Vec<StorePath> = rows.iter().map(|row| row.path.clone()).collect();
        let roots = self.roots.to_owned();
        self.database
            .write_blocking(move |write| write.forget_pending(&roots, &paths))
            .await?;
        let staged: Vec<PathBuf> = rows.iter().filter_map(owned_copy).collect();
        blocking(move || remove_staged(&staged))
            .await
            .map_err(|(path, source)| EngineError::Io { path, source })
    }
}

/// the staged copy a row owns, which goes with its row: an output's or a snapshot's, never a
/// kept source tree.
fn owned_copy(row: &Pending) -> Option<PathBuf> {
    match &row.staged {
        Staged::Output(dir) => Some(dir.clone()),
        Staged::Snapshot { nar, .. } => Some(nar.clone()),
        Staged::Source { .. } => None,
    }
}

/// adds, for a build, the pending paths of its worktree among `wanted`, the ones it reads, with
/// the pending paths they refer to, waiting on each while another adder has it, into `hold`,
/// which the build keeps until it has held what it read. nothing else pending is waited for,
/// apart from the generation an owner is writing once nothing is left to add, which the build's
/// guards read. nothing pending costs one stat; otherwise its reads of the pending rows and of the
/// generation named are state steps of `chain`'s sequence.
pub(crate) async fn settle<T: StoreTransport + Send + Sync + 'static>(
    store: &T,
    database: &Database,
    dir: &StoreDir,
    generations: &Generations,
    (wanted, hold): (&BTreeSet<StorePath>, &T::Hold),
    (trace, chain): (&Trace, &mut Chain),
) -> Result<LateAdds, EngineError> {
    if !generations.has_pending() {
        return Ok(LateAdds::default());
    }
    let roots = generations.dir().to_owned();
    let rows = trace
        .time_step(chain, Step::State, None, rows_of(database, &roots))
        .await?;
    let needed = closure(rows, wanted);
    let added = if needed.is_empty() {
        LateAdds::default()
    } else {
        let trees = keep_trees(&needed).await;
        let known = store.hold(hold, &outside(&needed)).await?;
        let adding = Adding {
            store,
            known: &known,
            database,
            dir,
            roots: &roots,
            hold,
            gone_trees: &trees.gone,
            adder: Adder::Build,
        };
        adding.add(needed, trace, chain).await?
    };
    let owner_writes = async {
        let named = {
            let generations = generations.clone();
            blocking(move || generations.pending())
                .await
                .map_err(|source| EngineError::Io {
                    path: roots.clone(),
                    source,
                })?
        };
        Ok::<_, EngineError>(
            named.is_some_and(|named| named.rooted.is_some())
                && rows_of(database, &roots).await?.is_empty(),
        )
    };
    if trace
        .time_step(chain, Step::State, None, owner_writes)
        .await?
    {
        ingest_lock(generations, (trace, chain)).await?;
    }
    Ok(added)
}

/// the pending path of the worktree whose generations are `generations` that's a snapshot for
/// `key`, if one is.
pub(crate) async fn pending_snapshot(
    database: &Database,
    generations: &Generations,
    key: shikumi_derivation::Sha256,
) -> Result<Option<StorePath>, EngineError> {
    if !generations.has_pending() {
        return Ok(None);
    }
    let rows = rows_of(database, generations.dir()).await?;
    Ok(rows.into_iter().find_map(|row| match row.staged {
        Staged::Snapshot { key: of, .. } if of == key => Some(row.path),
        _ => None,
    }))
}

/// the rows among `rows` that `wanted` names, with every pending row they refer to, through the
/// references they hold.
fn closure(rows: Vec<Pending>, wanted: &BTreeSet<StorePath>) -> Vec<Pending> {
    let by_path: HashMap<StorePath, Pending> = rows
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect();
    let mut seen: HashSet<&StorePath> = HashSet::new();
    let mut waiting: Vec<&StorePath> = wanted.iter().filter(|p| by_path.contains_key(*p)).collect();
    while let Some(path) = waiting.pop() {
        if !seen.insert(path) {
            continue;
        }
        let row = &by_path[path];
        waiting.extend(row.references.iter().filter(|r| by_path.contains_key(*r)));
    }
    let seen: HashSet<StorePath> = seen.into_iter().cloned().collect();
    by_path
        .into_values()
        .filter(|row| seen.contains(&row.path))
        .collect()
}

/// what adds `row`: its NAR, streamed from its tree or read from its file.
async fn source(row: &Pending, dir: &StoreDir) -> Result<SourceNar, EngineError> {
    let name = StoreName::new(row.path.name())
        .map_err(|error| EngineError::Plan(format!("a pending path's name: {error}")))?;
    let references = References::new(row.references.iter().cloned().collect());
    let address = dir
        .source_address(&name, row.nar_hash, references)
        .map_err(|error| EngineError::Plan(format!("a pending path's address: {error}")))?;
    let nar = match &row.staged {
        Staged::Output(at) | Staged::Source { tree: at, .. } => {
            let at = at.clone();
            shikumi_transport::produced(move |mut out| shikumi_derivation::dump_into(&at, &mut out))
        }
        Staged::Snapshot { nar, .. } => {
            // opened here rather than as it's first read, so a missing file is named as this
            // row's.
            let opening = nar.clone();
            let mut file = blocking(move || File::open(opening))
                .await
                .map_err(|source| EngineError::Io {
                    path: nar.clone(),
                    source,
                })?;
            shikumi_transport::produced(move |out| io::copy(&mut file, out).map(drop))
        }
    };
    Ok(SourceNar {
        address,
        nar_size: row.nar_size,
        nar,
    })
}

/// `rows` in levels, each referring only to paths outside `rows` or in earlier levels, so a level
/// is added whole once those before it are: Kahn's order, by a count of each row's pending
/// references and a map from each row to the rows that refer to it. rows in a cycle, which can't
/// be addressed and so can't be recorded, are left for a last level the store refuses.
fn levels(rows: Vec<Pending>) -> Vec<Vec<Pending>> {
    let index: HashMap<StorePath, usize> = rows
        .iter()
        .enumerate()
        .map(|(at, row)| (row.path.clone(), at))
        .collect();
    let mut waiting = vec![0usize; rows.len()];
    let mut above: Vec<Vec<usize>> = vec![Vec::new(); rows.len()];
    for (at, row) in rows.iter().enumerate() {
        for reference in &row.references {
            if let Some(&under) = index.get(reference).filter(|&&under| under != at) {
                waiting[at] += 1;
                above[under].push(at);
            }
        }
    }
    let mut ready: Vec<usize> = (0..rows.len()).filter(|&at| waiting[at] == 0).collect();
    let mut order: Vec<Vec<usize>> = Vec::new();
    let mut placed = vec![false; rows.len()];
    while !ready.is_empty() {
        let mut next = Vec::new();
        for &at in &ready {
            placed[at] = true;
            for &over in &above[at] {
                waiting[over] -= 1;
                if waiting[over] == 0 {
                    next.push(over);
                }
            }
        }
        order.push(std::mem::replace(&mut ready, next));
    }
    let stuck: Vec<usize> = (0..rows.len()).filter(|&at| !placed[at]).collect();
    if !stuck.is_empty() {
        order.push(stuck);
    }
    let mut rows: Vec<Option<Pending>> = rows.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|level| {
            level
                .into_iter()
                .map(|at| rows[at].take().expect("each row is in one level"))
                .collect()
        })
        .collect()
}

/// removes staged copies that were added or discarded.
fn remove_staged(staged: &[PathBuf]) -> Result<(), (PathBuf, io::Error)> {
    for path in staged {
        match shikumi_tree::remove_tree(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err((path.clone(), error));
            }
            _ => {}
        }
    }
    Ok(())
}

/// a span of a handed run's keep or publish in an owner's trace, from `start` until its key's
/// lock went at `end`, under the run's output's name, released by `chain`. a name that isn't a
/// unit's name, which no backend gives a run, records none.
fn run_span(
    trace: &Trace,
    chain: &mut Chain,
    name: &StoreName,
    start: impl Into<Moment>,
    end: impl Into<Moment>,
) {
    if let Ok(unit) = shikumi_trace::UnitName::new(name.as_str()) {
        trace.step(chain, Step::IncrementalState, Some(&unit), start, end);
    }
}

/// what [`keep_all`] did.
#[derive(Default)]
struct Kept {
    /// the work products the kept sessions kept from their seeds.
    reused: u64,
    /// the publishes they're owed.
    publishes: Vec<crate::warm::Publish>,
    warnings: Vec<String>,
    /// each keep made, by its run's output's name, from its start until its key's lock went.
    timed: Vec<(StoreName, u64, u64)>,
}

/// keeps each of `keeps`, runs whose sessions are in `sessions`, one after another. a keep it
/// can't make lets its key go as it is, for the next holder to give back.
fn keep_all(sessions: &Path, keeps: Vec<crate::HandedKeep>) -> Kept {
    let mut kept = Kept::default();
    let clock = match crate::warm::clock_in(sessions) {
        Ok(clock) => clock,
        Err(error) => {
            kept.warnings
                .push(format!("keeping the runs' sessions: {error}"));
            return kept;
        }
    };
    for keep in keeps {
        let name = keep.name().clone();
        let start_ns = monotonic_ns();
        let made = keep.keep(&clock);
        // the keep has let its key go however it ended.
        kept.timed.push((name, start_ns, monotonic_ns()));
        match made {
            Ok((reused, publish)) => {
                kept.reused = kept.reused.saturating_add(reused);
                kept.publishes.extend(publish);
            }
            Err(error) => kept
                .warnings
                .push(format!("keeping a run's session: {error}")),
        }
    }
    kept
}

/// sweeps the state directory's places for pending paths, `pending`: forgets the rows of every
/// worktree whose generations are gone, with their staged copies, and removes every build's
/// directory whose build has ended and no row names. what it discards is said. the database's
/// reads and writes are outside the compiling lane of the worktree whose generations are in
/// `roots`, which each piece of a removal takes, so a build of it waits for one piece at most.
async fn sweep_in_lane(
    roots: &Path,
    database: &Database,
    pending: &[PathBuf],
) -> Result<LateAdds, EngineError> {
    let lane = compiling_lane(roots);
    let remove = |paths: Vec<PathBuf>| {
        let lane = lane.clone();
        blocking(move || {
            for path in paths {
                lane.remove(&path).map_err(|error| (path, error))?;
            }
            Ok(())
        })
    };
    let mut swept = LateAdds::default();
    let worktrees = database
        .read_blocking(|read| read.pending_worktrees())
        .await?;
    let mut named: HashSet<PathBuf> = HashSet::new();
    for roots in worktrees {
        let rows = rows_of(database, &roots).await?;
        if roots.exists() {
            // a copy may be deep in its build's run directories, which the build handed over
            // whole: what a row names is the build's directory, the one right under a pending
            // place.
            named.extend(rows.iter().filter_map(owned_copy).filter_map(|copy| {
                copy.ancestors()
                    .find(|at| {
                        at.parent()
                            .is_some_and(|parent| pending.iter().any(|p| p == parent))
                    })
                    .map(Path::to_owned)
            }));
            continue;
        }
        let paths: Vec<StorePath> = rows.iter().map(|row| row.path.clone()).collect();
        let staged: Vec<PathBuf> = rows.iter().filter_map(owned_copy).collect();
        let forget = roots.clone();
        database
            .write_blocking(move |write| write.forget_pending(&forget, &paths))
            .await?;
        remove(staged)
            .await
            .map_err(|(path, source)| EngineError::Io { path, source })?;
        swept.discarded.extend(rows.into_iter().map(|row| Discard {
            path: row.path,
            why: Discarded::Orphaned,
        }));
    }
    let pending = pending.to_owned();
    let ended = blocking(move || {
        let mut ended = Vec::new();
        let entries = pending
            .iter()
            .filter_map(|pending| std::fs::read_dir(pending).ok())
            .flatten();
        for entry in entries.flatten() {
            let dir = entry.path();
            if named.contains(&dir) {
                continue;
            }
            // a build that's still running holds its directory's lock; one that ended never
            // takes it again, since its directory's name is its own.
            let live = lock::try_take(&dir.join(LIVE)).map_err(|error| (dir.clone(), error))?;
            if live.is_some() {
                ended.push(dir);
            }
        }
        Ok(ended)
    })
    .await
    .map_err(|(path, source): (PathBuf, io::Error)| EngineError::Io { path, source })?;
    remove(ended)
        .await
        .map_err(|(path, source)| EngineError::Io { path, source })?;
    Ok(swept)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a build doesn't wait on an owner's step the filesystem stalls: one that holds the compiling
    // lane for two seconds lets a starting build get in or go on before it ends, and no further
    // piece of the owner's starts until that build lets the lane go.
    #[test]
    fn a_build_goes_on_past_a_stalled_step_and_no_piece_starts_beside_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(directory.path(), std::num::NonZeroUsize::MIN);
        let lane = compiling_lane(generations.dir());
        let wait = std::time::Duration::from_secs(30);
        let [holding, released, asking_next, build_done] =
            std::array::from_fn(|_| AtomicBool::new(false));
        std::thread::scope(|scope| {
            let owner = scope.spawn(|| {
                // the stalled step: it holds the lane until the test lets it go.
                let chunk = lane.hold().unwrap();
                holding.store(true, Ordering::SeqCst);
                assert!(
                    shikumi_testing::within(wait, || released.load(Ordering::SeqCst)),
                    "the test never let the stalled step go"
                );
                drop(chunk);
                // the owner's next piece.
                asking_next.store(true, Ordering::SeqCst);
                let next = lane.hold().unwrap();
                let build_was_done = build_done.load(Ordering::SeqCst);
                drop(next);
                build_was_done
            });
            assert!(
                shikumi_testing::within(wait, || holding.load(Ordering::SeqCst)),
                "the owner never took the lane"
            );
            let building = scope.spawn(|| {
                shikumi_testing::runtime()
                    .block_on(compiling(&generations))
                    .unwrap()
            });
            let went_on = shikumi_testing::within(wait, || building.is_finished());
            released.store(true, Ordering::SeqCst);
            let building = building.join().unwrap();
            assert!(went_on, "a build waited for the whole of a stalled step");
            // the owner asks for its next piece while the build holds on: it may not have it.
            assert!(
                shikumi_testing::within(wait, || asking_next.load(Ordering::SeqCst)),
                "the owner never asked for its next piece"
            );
            let started_beside =
                shikumi_testing::within(std::time::Duration::from_millis(100), || {
                    owner.is_finished()
                });
            build_done.store(true, Ordering::SeqCst);
            drop(building);
            assert!(
                !started_beside && owner.join().unwrap(),
                "the owner started a piece while a build that went on was still in"
            );
        });
    }

    // a build that starts while the owner sweeps a large build directory nothing names waits for
    // the piece of the sweep in progress, never for the whole of it. the directory holds only
    // directories, forty, so listing it to count what's left is cheap; one chunk takes at most
    // two of them, at 255 files each.
    #[test]
    fn a_build_waits_for_one_chunk_of_the_owner_s_sweep_at_most() {
        const DIRECTORIES: u64 = 40;
        let directory = tempfile::tempdir().unwrap();
        let roots = directory.path().join("roots");
        std::fs::create_dir(&roots).unwrap();
        let pending = directory.path().join("pending");
        let left = pending.join("left");
        for d in 0..DIRECTORIES {
            let dir = left.join(format!("d{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..255 {
                std::fs::write(dir.join(format!("f{f}")), "x").unwrap();
            }
        }
        let remaining = || std::fs::read_dir(&left).map_or(0, |entries| entries.count());
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let lane = compiling_lock(&roots);
        let held = || {
            let file = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lane)
                .unwrap();
            matches!(
                file.try_lock_shared(),
                Err(std::fs::TryLockError::WouldBlock)
            )
        };
        std::thread::scope(|scope| {
            let sweeping = scope.spawn(|| {
                shikumi_testing::runtime()
                    .block_on(sweep_in_lane(
                        &roots,
                        &database,
                        std::slice::from_ref(&pending),
                    ))
                    .unwrap()
            });
            assert!(
                shikumi_testing::within(std::time::Duration::from_secs(30), || held()
                    || sweeping.is_finished()),
                "the sweep never took the lane"
            );
            let before = remaining();
            let shared = shikumi_state::turns::Turns::at(&lane).share().unwrap();
            let after = remaining();
            drop(shared);
            sweeping.join().unwrap();
            assert!(
                before - after <= 2,
                "a build waited while the sweep took {} of {before} directories, past one chunk",
                before - after
            );
            assert!(
                after > 0,
                "the sweep ended before the build asked, so nothing was held"
            );
            assert_eq!(remaining(), 0, "the sweep left what nothing names");
        });
    }

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    fn row(name: &str, references: &[&str]) -> Pending {
        Pending {
            path: path(name),
            nar_hash: shikumi_derivation::Sha256::from_bytes([0; 32]),
            nar_size: 0,
            references: references.iter().map(|name| path(name)).collect(),
            staged: Staged::Output(PathBuf::from(name)),
            held: true,
        }
    }

    // a pending path is added only once every pending path it refers to has been, in a level
    // after theirs; one referring only to the store, or to itself, goes first.
    #[test]
    fn a_pending_path_comes_after_what_it_refers_to() {
        let rows = vec![
            row("bin", &["lib", "outside"]),
            row("lib", &["base"]),
            row("base", &["base", "outside"]),
            row("alone", &[]),
        ];
        let mut names: Vec<Vec<String>> = levels(rows)
            .into_iter()
            .map(|level| level.iter().map(|row| row.path.name().to_owned()).collect())
            .collect();
        for level in &mut names {
            level.sort();
        }
        assert_eq!(names, [vec!["alone", "base"], vec!["lib"], vec!["bin"]]);
    }

    // what a build reads brings in the pending paths it refers to, through the rows, and
    // nothing else pending.
    #[test]
    fn a_build_settles_what_it_reads_and_what_that_refers_to() {
        let rows = vec![
            row("bin", &["lib"]),
            row("lib", &["base"]),
            row("base", &[]),
            row("other", &[]),
        ];
        let mut names: Vec<String> = closure(rows, &BTreeSet::from([path("lib")]))
            .iter()
            .map(|row| row.path.name().to_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["base", "lib"]);
    }

    // what a build hands over, adds in flight and snapshots together, stays within the bound; past
    // it the build adds what doesn't fit itself.
    #[test]
    fn a_handover_takes_no_more_than_its_room() {
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(directory.path(), std::num::NonZeroUsize::MIN);
        let late = crate::Late {
            pending: crate::WorkPlace::on_disk(directory.path().to_owned()),
        };
        let handing = Handing::new(&late, generations);
        assert!(handing.reserve(LATE - 1));
        assert!(!handing.reserve(2), "a snapshot went past the bound");
        assert!(handing.reserve(1));
        assert!(!handing.reserve(1));
    }

    /// whether a taker is blocked on the lock at `path`, as the kernel's lock table lists one:
    /// a planted holder lets go only once the taker it plants for is waiting, so the wait is
    /// certain whatever the machine's load.
    fn waited_on(path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let inode = format!(":{} ", std::fs::metadata(path).unwrap().ino());
        std::fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| line.contains("->") && line.contains(&inode))
    }

    fn queued_for_ingest(chain: &Chain) -> Vec<(u64, u64)> {
        chain
            .released()
            .iter()
            .filter_map(|release| match *release {
                shikumi_trace::Release::Queued {
                    resource: Resource::Ingest,
                    asked_ns,
                    granted_ns,
                    ..
                } => Some((asked_ns, granted_ns)),
                _ => None,
            })
            .collect()
    }

    // a hand-over that waits for the worktree's ingest lock, which another build's owner holds,
    // names the wait on its chain as a queue for ingest, as does a second begin that came while
    // the first waited; a begin after the grant waited for nothing and names nothing.
    #[test]
    fn a_begin_held_up_by_another_s_ingest_lock_is_queued_for_ingest() {
        let directory = tempfile::tempdir().unwrap();
        let generations =
            Generations::new(directory.path().join("roots"), std::num::NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let late = crate::Late {
            pending: crate::WorkPlace::on_disk(directory.path().join("pending")),
        };
        let handing = Handing::new(&late, generations.clone());
        let lock_path = generations.dir().join(LOCK);
        let holder = lock::take(&lock_path, |_| {}).unwrap();
        let trace = Trace::start();
        let (mut first, mut second, mut after) = (Chain::start(), Chain::start(), Chain::start());
        std::thread::scope(|scope| {
            let beginning = scope.spawn(|| {
                shikumi_testing::runtime().block_on(async {
                    let (a, b) = tokio::join!(
                        handing.begin((&trace, &mut first)),
                        handing.begin((&trace, &mut second)),
                    );
                    a.unwrap();
                    b.unwrap();
                })
            });
            assert!(
                shikumi_testing::within(std::time::Duration::from_secs(30), || waited_on(
                    &lock_path
                )),
                "the begin never waited for the planted holder's lock"
            );
            drop(holder);
            beginning.join().unwrap();
        });
        shikumi_testing::runtime()
            .block_on(handing.begin((&trace, &mut after)))
            .unwrap();
        let (first, second) = (queued_for_ingest(&first), queued_for_ingest(&second));
        assert_eq!(first.len(), 1, "the waiting begin named no ingest queue");
        assert_eq!(
            second.len(),
            1,
            "a begin beside the waiting one named no ingest queue"
        );
        assert_eq!(
            first[0].1, second[0].1,
            "two begins of one wait named different grants"
        );
        assert_eq!(
            after.released(),
            Chain::start().released(),
            "a begin after the grant named a wait"
        );
        let waits = trace.finish().unwrap().lock_waits;
        assert!(
            waits
                .iter()
                .any(|wait| wait.path().as_str().ends_with(LOCK)),
            "the ingest lock's wait left the trace's lock-wait lines"
        );
    }

    // a build settling a worktree with paths on their way reads the pending rows and the named
    // generation as state steps of its chain, so the reads aren't time between its spans.
    #[test]
    fn settling_reads_the_pending_rows_as_state_steps() {
        let directory = tempfile::tempdir().unwrap();
        let generations =
            Generations::new(directory.path().join("roots"), std::num::NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        generations.begin_pending().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let store = shikumi_transport::MemoryStore::default();
        let hold = <shikumi_transport::MemoryStore as StoreTransport>::Hold::default();
        let trace = Trace::start();
        let mut chain = Chain::start();
        shikumi_testing::runtime()
            .block_on(settle(
                &store,
                &database,
                &store.dir().clone(),
                &generations,
                (&BTreeSet::new(), &hold),
                (&trace, &mut chain),
            ))
            .unwrap();
        let spans = trace.finish().unwrap().spans;
        let states: Vec<usize> = spans
            .iter()
            .enumerate()
            .filter(|(_, span)| span.step() == Step::State)
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            states.len(),
            2,
            "settling's reads weren't its chain's state steps: {spans:?}"
        );
        assert_eq!(
            spans[states[1]]
                .after()
                .map(|span| span.index())
                .collect::<Vec<_>>(),
            [states[0]],
            "the generation's read didn't follow the rows' read"
        );
        assert!(
            matches!(
                chain.released(),
                [shikumi_trace::Release::After { span }] if span.index() == states[1]
            ),
            "the chain doesn't go on from settling's last read"
        );
    }
}
