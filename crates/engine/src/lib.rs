//! the build engine. it schedules a plan's units as dataflow and runs each one's action through
//! one of two executors, the owned sandbox or one derivation per unit, behind the same action
//! record. docs/architecture/scheduling.md says when a unit starts, and execution.md and
//! store-transport.md what dropping a build's future ends in the sandbox and in the daemon.

mod aside;
mod closure;
mod confirm;
mod derive;
mod fetch;
mod gaps;
mod homing;
mod ingest;
mod inputs;
mod jobserver;
mod owned;
mod plan;
mod queue;
mod ready;
mod reserve;
mod schedule;
mod tools;
mod upkeep;
mod warm;
mod workdir;

// the engine's integration tests' shared modules, for its unit tests too, under the names those
// tests give them, and the crate under its own name, so the modules read the same in both.
#[cfg(test)]
extern crate self as shikumi_engine;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
#[cfg(test)]
#[path = "../tests/common/config.rs"]
mod config;
#[cfg(test)]
#[path = "../tests/common/locks.rs"]
mod locks;
#[cfg(test)]
#[path = "../tests/common/world.rs"]
mod world;

use std::collections::BTreeSet;
use std::fmt;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_action::ActionError;
use shikumi_cache::{Adder, CacheError, Recording};
use shikumi_derivation::{SelfReference, StoreDir, StorePath};
pub use shikumi_outputs::Guard;
use shikumi_outputs::{Generation, Generations, ReaddressError};
pub use shikumi_sandbox::WatchLimit;
use shikumi_sandbox::{Availability, Cause, Sandbox, SandboxError};
use shikumi_state::{Database, StateError};
pub use shikumi_trace::Executor;
use shikumi_trace::{Chain, Outcome, Seed, Step, Trace};
use shikumi_transport::{StoreTransport, TransportError};

pub use aside::{has_set_aside, remove_set_aside};
pub use derive::Unvouched;
pub use fetch::{FetchError, Resolver, fetch};
pub use gaps::Excepted;
pub use homing::Fetching;
pub use ingest::{
    Ingested, KeptRuns, Owner, Running, adopt, running, running_lock, wait as wait_for_owner,
};
pub use owned::NO_SPACE;
pub use plan::{Input, Listed, Node, Pair, Plan, ToolRun, Tree, Unit, Warm, WarmWork};
pub use ready::ready_to_run;
pub use reserve::{Drained, MARGIN, RUN_CHARGE, near_reserve};
pub use shikumi_state::Confirmation;
pub use tools::Tools;
pub use upkeep::{Upkept, sweep_memory, upkeep, upkeep_memory};
pub use warm::{HandedKeep, KeepArgs};
pub use workdir::layout;

use crate::closure::Closures;
use crate::owned::Owned;

/// which executor a build asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// the edit loop: the owned sandbox where it can start, and one derivation per unit where it
    /// can't.
    Edit,
    /// one derivation per unit, the only executor whose outputs are built: CI, the push path,
    /// and confirmation.
    Derivations,
}

impl Choice {
    /// whether a build that asks for this may run its units in the owned sandbox. it's the one
    /// executor that shows an input's [`Tree`], so it decides what a plan's inputs need kept
    /// beside them.
    pub fn may_run_owned(self) -> bool {
        match self {
            Self::Edit => shikumi_sandbox::SUPPORTED,
            Self::Derivations => false,
        }
    }
}

/// the engine's settings for one command.
#[derive(Debug, Clone)]
pub struct Config {
    pub dir: StoreDir,
    /// a directory of the engine's own, for the owned sandbox's root and its runs' outputs.
    pub work_dir: WorkPlace,
    /// how many units' processes run at once.
    pub slots: NonZeroUsize,
    /// the cores the build may use. they're the jobserver's tokens, and each unit is told its share
    /// of them. the command's entry reads it once, from the machine or the person, so nothing in
    /// the engine reads the machine for it.
    pub cores: NonZeroUsize,
    pub choice: Choice,
    /// where the owned sandbox's outputs go once a build is done with them.
    pub cache: Cache,
    /// the worktree's own warm sessions, one per key. the owned sandbox seeds from them first and
    /// keeps each finished run's in them. without them, a run seeds from nothing and keeps nothing.
    pub sessions: Option<Sessions>,
    /// where the machine's available memory is read while the build's runs write in a work
    /// directory in memory. it's the memory root's, for a build placed in one. none reads nothing,
    /// as for a build on disk.
    pub machine: Option<shikumi_state::memory::Machine>,
}

/// a worktree's warm sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sessions {
    /// the worktree's sessions directory, where its sessions work and rest. it holds one slot per
    /// key, each under its key's lock there.
    pub dir: PathBuf,
    /// the worktree's roots directory, which is gone once the worktree is. then its slots are
    /// another worktree's to adopt.
    pub worktree: PathBuf,
}

impl Sessions {
    /// the sessions of the worktree whose roots directory is `worktree`, in `cache`'s sessions
    /// directory under a name its path's hash gives, so no two worktrees share one and a
    /// worktree's slots are on the filesystem of every other's.
    pub fn of(cache: &shikumi_cache::CacheDir, worktree: &std::path::Path) -> Self {
        use std::os::unix::ffi::OsStrExt;
        let hash = shikumi_derivation::Sha256::digest(worktree.as_os_str().as_bytes()).to_hex();
        Self {
            dir: cache.sessions().join(&hash[..32]),
            worktree: worktree.to_owned(),
        }
    }

    /// the lock file of `key`'s slot, which a run holds from taking the slot until its session is
    /// kept or given back.
    pub fn key_lock(&self, key: &shikumi_derivation::Sha256) -> PathBuf {
        crate::warm::key_lock(&self.dir, &key.to_hex())
    }

    /// the lock file a keep in flight holds beside `key`'s lock, which says the key's holder is a
    /// keep, not a run.
    pub fn keeping_lock(&self, key: &shikumi_derivation::Sha256) -> PathBuf {
        crate::warm::keeping_lock(&self.dir, &key.to_hex())
    }
}

/// Shikumi's own cache, as an engine fills it.
#[derive(Debug, Clone)]
pub struct Cache {
    /// the user's cache directory, with its disk tier and stable names.
    pub dir: shikumi_cache::CacheDir,
    /// the front tier a build hands its outputs to. it sits beside the engine's work directory on
    /// each filesystem its runs are on, since an output moves there by a rename.
    pub handed: WorkPlace,
    /// the user's locks, which each build opens its compile window in.
    pub locks: shikumi_state::locks::Locks,
    /// where what a build downloads goes until an owner lands it.
    pub fetching: Fetching,
}

impl Cache {
    /// the directory of the tier `row`'s copy is in. that's the side of the front tier the build
    /// handed it to, or the disk tier's stable names. one filesystem holds a tier, so what's read
    /// of its filesystem holds for every copy in it. a front copy outside both sides, which no
    /// build of this engine hands, is its own tier.
    pub fn tier_of(&self, row: &shikumi_cache::Cached) -> PathBuf {
        let Some(front) = &row.front else {
            return self.dir.names();
        };
        std::iter::once(&self.handed.dir)
            .chain(self.handed.disk.as_ref())
            .find(|side| front.starts_with(side))
            .cloned()
            .unwrap_or_else(|| front.clone())
    }
}

/// why a build that asked for the owned sandbox runs every unit as a derivation instead, with
/// what would let the sandbox start, for the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fallback(pub Cause);

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "building every unit as its own derivation, which is slower, because the owned sandbox can't start: {}",
            self.0
        )
    }
}

#[derive(Debug)]
pub enum EngineError {
    /// the plan is malformed or a backend couldn't make an action.
    Plan(String),
    Action(ActionError),
    Transport(TransportError),
    State(StateError),
    Readdress(ReaddressError),
    Sandbox(SandboxError),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// a unit's program failed, or its output can't be stored.
    Unit {
        unit: String,
        detail: String,
    },
    /// a confirmation whose derivation reads paths the store lacks, such as a source the store
    /// lost after the edit build added it.
    Unadded {
        unit: String,
        missing: Vec<StorePath>,
    },
    /// a unit about to run whose output runs binaries neither the store nor the cache holds.
    Unrunnable {
        unit: String,
        missing: Vec<StorePath>,
    },
    /// a fetch of the plan's failed.
    Fetch(FetchError),
    /// a store path the plan's programs run from isn't in the store.
    ToolGone(String),
    /// what a build handed the owner it started isn't what the owner was told it is.
    Handed(String),
    /// a build asked to stop, which stopped its compilers and saved what it had finished.
    Interrupted,
    /// a unit's process with its codegen unit released nothing for the metadata unit.
    Unreleased {
        unit: String,
        why: Unreleased,
    },
    /// the worktree's registration, which the build's roots wait for, didn't land.
    Registration(String),
    /// a build that failed, with what went wrong on the way beside its error.
    Warned {
        error: Box<EngineError>,
        warnings: Vec<String>,
    },
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plan(message) => write!(f, "the build plan: {message}"),
            Self::Action(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
            Self::State(error) => error.fmt(f),
            Self::Readdress(error) => error.fmt(f),
            Self::Sandbox(error) => error.fmt(f),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Unit { unit, detail } => write!(f, "unit {unit}: {detail}"),
            Self::Unreleased { unit, why } => write!(
                f,
                "unit {unit}: the process it shares with its codegen unit released nothing: {why}"
            ),
            Self::Unadded { unit, missing } => {
                write!(
                    f,
                    "confirming unit {unit} reads paths the store doesn't have:"
                )?;
                for path in missing {
                    write!(f, " {path}")?;
                }
                f.write_str(
                    "; the store lost them after the build that added them, and the cache holds \
                     none of these; building again, or a build of derivations such as push's, \
                     adds every one",
                )
            }
            Self::Unrunnable { unit, missing } => {
                write!(
                    f,
                    "{unit} runs binaries neither the store nor Shikumi's cache holds:"
                )?;
                for path in missing {
                    write!(f, " {path}")?;
                }
                f.write_str("; building again makes them")
            }
            Self::Fetch(error) => error.fmt(f),
            Self::ToolGone(path) => write!(
                f,
                "{path}, which the build's programs run from, isn't in the store; whatever provides \
                 the toolchain has to keep it there"
            ),
            Self::Handed(what) => write!(f, "what the build handed its owner: {what}"),
            Self::Registration(why) => write!(
                f,
                "registering the worktree, which its roots wait for, so none was written: {why}"
            ),
            Self::Interrupted => f.write_str(
                "interrupted: its compilers were stopped, and what it had finished is saved",
            ),
            Self::Warned { error, warnings } => {
                write!(f, "{error}")?;
                for warning in warnings {
                    write!(f, "\nwarning: {warning}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for EngineError {}

impl From<ActionError> for EngineError {
    fn from(error: ActionError) -> Self {
        Self::Action(error)
    }
}

impl From<TransportError> for EngineError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<StateError> for EngineError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

// each of the cache's failures is the engine's own of that kind, so it reads, and gives its errno,
// as one of the engine's does.
impl From<CacheError> for EngineError {
    fn from(error: CacheError) -> Self {
        match error {
            CacheError::Io { path, source } => Self::Io { path, source },
            CacheError::State(error) => Self::State(error),
            CacheError::Transport(error) => Self::Transport(error),
            CacheError::Name(_) | CacheError::Unaddressed(_) => Self::Plan(error.to_string()),
            CacheError::SelfReference(error) => Self::self_reference(&error.name.clone(), error),
        }
    }
}

impl From<ReaddressError> for EngineError {
    fn from(error: ReaddressError) -> Self {
        Self::Readdress(error)
    }
}

/// why a codegen unit's process released nothing for its metadata unit.
#[derive(Debug)]
pub struct Unreleased {
    pub what: String,
    /// the errno of the build's own system call that failed, where one did. a program's failure
    /// carries none, whatever its log says.
    pub errno: Option<i32>,
}

impl fmt::Display for Unreleased {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.what)
    }
}

impl From<SandboxError> for EngineError {
    fn from(error: SandboxError) -> Self {
        Self::Sandbox(error)
    }
}

impl EngineError {
    /// the errno of the build's own system call that failed, where the error is one. a unit's
    /// program that failed isn't, whatever it printed.
    pub fn os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. } => source.raw_os_error(),
            Self::Sandbox(error) => error.raw_os_error(),
            Self::Transport(error) => error.raw_os_error(),
            Self::Unreleased { why, .. } => why.errno,
            Self::Warned { error, .. } => error.os_error(),
            Self::Plan(_)
            | Self::Action(_)
            | Self::State(_)
            | Self::Readdress(_)
            | Self::Unit { .. }
            | Self::Unadded { .. }
            | Self::Unrunnable { .. }
            | Self::Fetch(_)
            | Self::ToolGone(_)
            | Self::Handed(_)
            | Self::Registration(_)
            | Self::Interrupted => None,
        }
    }

    pub(crate) fn self_reference(unit: &str, error: SelfReference) -> Self {
        Self::Unit {
            unit: unit.to_owned(),
            detail: format!(
                "{error}: a content-addressed output can't refer to its own path, so a unit whose output does has to be a leaf"
            ),
        }
    }
}

/// what a build did with one unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Produced {
    /// the unit's content-addressed output.
    pub output: StorePath,
    pub outcome: Outcome,
    /// the output's NAR bytes sent to the store for it. it's zero when its address was already
    /// valid.
    pub sent: u64,
}

/// where a build roots its outputs.
#[derive(Debug, Clone)]
pub struct Rooting {
    /// the worktree's generations. the build's next one goes into them unless the newest already
    /// roots the same set.
    pub generations: Generations,
    /// whether the plan came from a cache, so nothing it was made from changed since it was kept.
    /// the no-op guards rest on it.
    pub cached: bool,
    /// set once the build is asked to stop, as a first Ctrl-C does. none where nothing can ask.
    /// docs/architecture/execution.md, under "A build asked to stop", says what the build does
    /// then.
    pub interrupt: Option<tokio::sync::watch::Receiver<bool>>,
    /// whether the build may leave the worktree's owner what it can't finish without the store.
    /// that's its runs' keeps, and a generation whose store part changed. without it, the build
    /// does that work itself before it returns.
    pub owner: bool,
    /// the worktree's registration, which the engine waits for before it writes the build's
    /// roots.
    pub registered: Registered,
}

/// a worktree's registration in the state database, which eviction reads to leave the
/// worktree's generations alone. it only has to have landed once the build has roots for
/// eviction to leave alone. so a build starts it beside its own setup, and the engine waits for
/// it just before it writes them.
#[derive(Debug, Clone)]
pub struct Registered {
    landed: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
}

/// the end of a [`Registered`] that says it landed.
#[derive(Debug)]
pub struct Registering {
    landing: tokio::sync::watch::Sender<Option<Result<(), String>>>,
}

impl Registered {
    /// one with nothing to wait for.
    pub fn done() -> Self {
        Self {
            landed: tokio::sync::watch::channel(Some(Ok(()))).1,
        }
    }

    /// one that lands as its [`Registering`] says.
    pub fn pending() -> (Registering, Self) {
        let (landing, landed) = tokio::sync::watch::channel(None);
        (Registering { landing }, Self { landed })
    }

    /// waits for the registration to land, and fails as it did.
    pub(crate) async fn landed(&self) -> Result<(), EngineError> {
        let mut landed = self.landed.clone();
        let outcome = match landed.wait_for(Option::is_some).await {
            Ok(outcome) => outcome
                .clone()
                .expect("the wait ends only on a registration's outcome"),
            Err(_) => Err("it ended without saying it landed".to_owned()),
        };
        outcome.map_err(EngineError::Registration)
    }
}

impl Registering {
    /// says the registration landed, or why it didn't.
    pub fn landed(self, outcome: Result<(), String>) {
        let _ = self.landing.send(Some(outcome));
    }
}

/// a directory a build works in. for one in memory, it's also the same on disk, where the build's
/// work goes on once the memory filesystem is full. docs/architecture/memory-root.md says what
/// fills it, and how a run that failed for want of room runs again on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkPlace<T = PathBuf> {
    pub dir: T,
    pub disk: Option<T>,
}

impl<T> WorkPlace<T> {
    /// a directory on disk, with nothing beside it.
    pub fn on_disk(dir: T) -> Self {
        Self { dir, disk: None }
    }

    /// the directory `placement` names. a work directory with none beside it is on disk itself.
    pub(crate) fn at(&self, placement: owned::Placement) -> &T {
        match (placement, &self.disk) {
            (owned::Placement::Disk, Some(disk)) => disk,
            (owned::Placement::Work, _) | (owned::Placement::Disk, None) => &self.dir,
        }
    }

    pub(crate) fn map<U>(&self, mut f: impl FnMut(&T) -> U) -> WorkPlace<U> {
        WorkPlace {
            dir: f(&self.dir),
            disk: self.disk.as_ref().map(f),
        }
    }

    pub(crate) fn try_map<U, E>(
        &self,
        mut f: impl FnMut(&T) -> Result<U, E>,
    ) -> Result<WorkPlace<U>, E> {
        Ok(WorkPlace {
            dir: f(&self.dir)?,
            disk: self.disk.as_ref().map(f).transpose()?,
        })
    }

    /// the directory, then the one on disk, if there is one.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        std::iter::once(&self.dir).chain(&self.disk)
    }
}

impl WorkPlace {
    /// each directory's `name`.
    pub fn join(&self, name: impl AsRef<std::path::Path>) -> Self {
        self.map(|dir| dir.join(name.as_ref()))
    }
}

/// how a build learned what it could reuse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// from the guards alone. every unit was found, and its outputs are rooted as they'd be, so
    /// the store wasn't asked anything.
    Guards,
    /// from the store, in one query. that's a build that roots nothing, or one whose rooting this
    /// guard failed for.
    Store(Option<Guard>),
}

/// a finished build.
#[derive(Debug)]
pub struct Built<H> {
    /// each unit's output, in plan order.
    pub units: Vec<Produced>,
    /// how the build learned what it could reuse.
    pub asked: Asked,
    /// the NAR bytes of the plan's inputs it sent to the store.
    pub source_bytes: u64,
    pub rooted_by: RootedBy,
    /// the cache's rows of every unit output whose home is the cache, found or made. a row says
    /// where its copy is, and its stable name is made from that.
    pub cached: std::collections::BTreeMap<StorePath, shikumi_cache::Cached>,
    /// the outputs this build made and handed the cache, in path order. one it found there isn't
    /// among them, whichever tier its copy is in.
    pub handed: Vec<StorePath>,
    /// whether the worktree has a generation named for its owner that no owner has written yet,
    /// this build's or an earlier one's.
    pub owed: bool,
    /// what the build's runs were seeded from.
    pub seeds: Seeds,
    /// whether the memory filesystem the build's work directory is on filled, which sent the
    /// runs that started after to disk.
    pub filled: bool,
    /// why the build stopped placing runs in memory, if it did. either the machine's available
    /// memory neared its reserve, or it couldn't be read. either filled the build as a full memory
    /// filesystem would, and stopped runs in memory to run again on disk.
    pub drained: Option<Drained>,
    /// how many work products the runs' finished sessions kept from their seeds rather than made
    /// again, which is what shows a seed was used, not only given.
    pub reused: usize,
    /// what went wrong that cost speed, or was left for later, and failed nothing, such as a
    /// session that couldn't be kept.
    pub warnings: Vec<String>,
    /// the inotify limit the owned sandbox's slots ran into, which costs speed and never fails a
    /// build.
    pub unwatched: Option<WatchLimit>,
    /// what each unit's program printed when it ran and succeeded, such as its compiler's
    /// warnings, by its place in the plan, in plan order. a unit whose program printed nothing,
    /// or that didn't run, has none.
    pub printed: Vec<(usize, String)>,
    /// each unit that ran whose derivation gives different bytes from one build to the next, by
    /// its place in the plan, in plan order, with how that was found.
    pub irreproducible: Vec<(usize, shikumi_state::Evidence)>,
    /// what released the build's end, its last steps, which releases whatever the caller does
    /// with what it built.
    pub chain: Chain,
    /// the transport's own hold, which keeps every unit's output valid until the caller drops it,
    /// once it has rooted them.
    pub hold: H,
    /// the outputs in the store a build in the owned sandbox reused, open so no collection takes
    /// one. whoever roots them drops these after.
    pub stored: Vec<std::fs::File>,
    pub spent: Spent,
}

/// what roots a build's outputs once it returns.
#[derive(Debug)]
pub enum RootedBy {
    /// a build given no [`Rooting`] roots nothing.
    Nothing,
    /// the generation the build wrote.
    Generation(Generation),
    /// the build handed its runs' keeps to its worktree's owner, or named a generation whose
    /// store part changed for the owner to write. its caller has to start the owner. until then
    /// only the build's hold keeps the store part.
    Owner {
        /// the runs' keeps, each with its key's lock, for the owner to make.
        keeps: Vec<warm::HandedKeep>,
        /// the generation the build wrote itself, by files alone. none where it named one for
        /// the owner to write.
        written: Option<Generation>,
    },
}

impl RootedBy {
    /// the generation the build wrote, if it wrote one.
    pub fn written(&self) -> Option<&Generation> {
        match self {
            Self::Generation(generation)
            | Self::Owner {
                written: Some(generation),
                ..
            } => Some(generation),
            Self::Nothing | Self::Owner { written: None, .. } => None,
        }
    }
}

/// what a build made and reads no more, such as what its walk made of each unit. it's given to the
/// caller rather than freed before the build returns, since freeing it costs about what making it
/// did and nothing waits for it.
///
/// it's freed on the data-parallel pool, never on the thread that lets it go. dropped, the pool
/// frees it on its own. [`Spent::free`] waits for that. a command about to exit leaves it to the
/// process's end, where the system takes the memory back whole.
#[derive(Default)]
pub struct Spent(Vec<Box<dyn Send>>);

impl Spent {
    /// keeps `value` until the spent work is freed.
    pub fn keep<T: Send + 'static>(&mut self, value: T) {
        self.0.push(Box::new(value));
    }

    /// frees what's kept on the data-parallel pool. the future ends once it's freed. the job
    /// carries its caller's site, not this line's.
    #[track_caller]
    pub fn free(mut self) -> impl Future<Output = ()> + Send + 'static {
        shikumi_parallel::free(std::mem::take(&mut self.0))
    }
}

impl Drop for Spent {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            // the pool frees it whether or not anyone waits, since freeing is CPU work that ends
            // on its own.
            drop(shikumi_parallel::free(std::mem::take(&mut self.0)));
        }
    }
}

impl fmt::Debug for Spent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spent")
            .field("kept", &self.0.len())
            .finish()
    }
}

/// how many of a build's runs started from each kind of seed, by its place in [`Seed::ALL`]. a
/// run that started empty seeded nothing, so it isn't counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seeds(pub(crate) [usize; Seed::ALL.len()]);

impl Seeds {
    /// how many of the build's runs started from `seed`.
    pub fn of(&self, seed: Seed) -> usize {
        self.0[seed.index()]
    }
}

impl<H> Built<H> {
    /// every unit's output, for a root generation.
    pub fn outputs(&self) -> BTreeSet<StorePath> {
        self.units.iter().map(|unit| unit.output.clone()).collect()
    }
}

/// the engine for one command, over one store transport.
#[derive(Debug)]
pub struct Engine<T> {
    core: Arc<Core<T>>,
}

/// what every task of a build shares, owned by the engine and borrowed by each task through an
/// `Arc`, so a unit's task can run on any of the runtime's threads.
#[derive(Debug)]
pub(crate) struct Core<T> {
    pub(crate) store: Arc<Recording<T>>,
    pub(crate) dir: StoreDir,
    pub(crate) owned: Option<Owned>,
    /// one permit per unit or confirmation allowed to run at once, whichever executor runs it,
    /// each free one granted in [`queue::Priority`]'s order.
    pub(crate) slots: Arc<queue::Queue>,
    /// the room for units' work around their processes' runs, outside any build slot, granted in
    /// the slots' order. docs/architecture/scheduling.md, under "The room for unit work", says why
    /// it's twice the slots.
    pub(crate) units: Arc<queue::Queue>,
    /// one permit per unit set up, or setting up, and not yet given its slot. it's granted in the
    /// slots' order before a unit-work place. docs/architecture/scheduling.md, under Admission,
    /// says what it bounds and why it's twice the slots.
    pub(crate) admission: Arc<queue::Queue>,
    /// how many builds and confirmations have started on the engine, which orders their claims on
    /// its slots.
    pub(crate) started: std::sync::atomic::AtomicU64,
    /// what a unit's `NIX_BUILD_CORES` says, whichever executor runs it. it's the cores the
    /// process may use split over the slots, and at least one, so the units running at once use
    /// the machine's cores together, never each. a derivation is told it through the transport,
    /// never through anything its hash covers. it's told only when its daemon builds on this
    /// machine, since one elsewhere has cores of its own, which its own setting gives.
    pub(crate) cores: NonZeroU32,
    /// what the client's Nix configuration says, which every derivation build on this machine
    /// tells the daemon beside its cores. it's read the first time one needs it, so a build that
    /// runs no derivation never reads it.
    pub(crate) options: tokio::sync::OnceCell<derive::OptionsRead>,
    pub(crate) closures: Closures,
    /// the user's cache, with the state database, which everything of a build's reads and writes
    /// through it.
    pub(crate) cache: shikumi_cache::Cache,
    /// [`Cache`]'s, as the engine was given them.
    pub(crate) handed: WorkPlace,
    pub(crate) locks: shikumi_state::locks::Locks,
    pub(crate) fetching: Fetching,
    #[cfg(test)]
    pub(crate) probe: Arc<Probe>,
}

/// what a test plants in the engine's builds.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Probe {
    /// nanoseconds a build's run set-up is held for, inside its RunSetup step, so a test can plant
    /// a slow set-up.
    pub(crate) set_up_delay_ns: std::sync::atomic::AtomicU64,
    /// set, the build's end work and its run's set-up each wait until its set-aside's job has
    /// started, so a test orders the set-aside before them rather than timing it. a set-aside that
    /// waited on either would never start, and its test would hang to its deadline.
    pub(crate) hold_for_set_aside: std::sync::atomic::AtomicBool,
    /// set as a build's set-aside job starts, with the wake for whatever waits on it.
    pub(crate) set_aside_started: (std::sync::atomic::AtomicBool, tokio::sync::Notify),
    /// how many units the run's first poll found ready, and how many asks then waited in
    /// admission's queue, set at the end of that poll. a test reads the run's asking by it.
    pub(crate) first_poll: std::sync::Mutex<Option<(usize, usize)>>,
    /// told once `first_poll` is set.
    first_polled: tokio::sync::Notify,
    /// whether the placing of the plan's inputs fails right after that poll, which stops the
    /// run as any other part's failure does, so a test can stop a run with asks waiting.
    pub(crate) stop_after_first_poll: std::sync::atomic::AtomicBool,
    /// the unit that fails as its work begins after its admission, if one does, so a test can
    /// fail a run whatever its store builds.
    pub(crate) failing: std::sync::Mutex<Option<usize>>,
    /// how many times the engine's builds asked the gatherer for their listed sources' batch.
    pub(crate) batches: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
impl Probe {
    /// keeps what the run's first poll found ready, and how many asks then waited, and tells
    /// whoever waits for it.
    pub(crate) fn first_polled(&self, found: usize, waiting: usize) {
        *self.first_poll.lock().expect("no panic holds the probe") = Some((found, waiting));
        self.first_polled.notify_waiters();
    }

    /// what the run's first poll found, once it has polled.
    pub(crate) async fn first_poll(&self) -> (usize, usize) {
        loop {
            let notified = std::pin::pin!(self.first_polled.notified());
            let mut notified = notified;
            notified.as_mut().enable();
            if let Some(found) = *self.first_poll.lock().expect("no panic holds the probe") {
                return found;
            }
            notified.await;
        }
    }

    /// whether a test asked the placing to fail once the run has polled first.
    pub(crate) fn stops_after_first_poll(&self) -> bool {
        self.stop_after_first_poll
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// whether a test planted `unit`'s failure as its work begins.
    pub(crate) fn fails(&self, unit: usize) -> bool {
        *self.failing.lock().expect("no panic holds the probe") == Some(unit)
    }

    /// holds a run's set-up as a test asked: until its set-aside's job has started, then for
    /// the planted delay.
    pub(crate) async fn hold_set_up(&self) {
        self.hold_for_set_aside().await;
        let planted = self
            .set_up_delay_ns
            .load(std::sync::atomic::Ordering::Relaxed);
        if planted > 0 {
            shikumi_parallel::sleep(std::time::Duration::from_nanos(planted)).await;
        }
    }

    /// says the build's set-aside job has started.
    pub(crate) fn set_aside_has_started(&self) {
        self.set_aside_started
            .0
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.set_aside_started.1.notify_waiters();
    }

    /// waits, where a test asked for the hold, until the build's set-aside job has started.
    pub(crate) async fn hold_for_set_aside(&self) {
        if !self
            .hold_for_set_aside
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        loop {
            let notified = std::pin::pin!(self.set_aside_started.1.notified());
            let mut notified = notified;
            notified.as_mut().enable();
            if self
                .set_aside_started
                .0
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return;
            }
            notified.await;
        }
    }
}

impl<T> Core<T> {
    /// the executor this core runs units with.
    pub(crate) fn executor(&self) -> Executor {
        match self.owned {
            Some(_) => Executor::OwnedSandbox,
            None => Executor::Derivation,
        }
    }
}

impl<T: StoreTransport + Send + Sync + 'static> Engine<T> {
    /// an engine with the executor `config` asks for. asked for the owned sandbox, it probes
    /// whether the sandbox can start here, and when it can't, it runs every unit as a derivation
    /// and returns why, for the caller to tell the user.
    pub async fn new(
        store: Arc<T>,
        database: Database,
        config: Config,
    ) -> Result<(Self, Option<Fallback>), EngineError> {
        let root = config.work_dir.dir.join("root");
        let making = root.clone();
        shikumi_parallel::blocking(move || std::fs::create_dir_all(making))
            .await
            .map_err(|source| EngineError::Io {
                path: root.clone(),
                source,
            })?;
        let available = config.cores.get();
        let (owned, fallback) = match config.choice {
            Choice::Derivations => (None, None),
            Choice::Edit => {
                let sandbox = Sandbox::new(root);
                match sandbox.probe().await {
                    Availability::Available => {
                        let records = config
                            .sessions
                            .clone()
                            .map(|sessions| warm::Records::new(sessions, database.clone()));
                        let warm = warm::WarmStore::new(records, config.work_dir.dir.join("warm"));
                        // the sweep of ended engines' leftovers is blocking file work.
                        let made = {
                            let (into, machine) = (config.work_dir.clone(), config.machine);
                            shikumi_parallel::blocking(move || {
                                Owned::new(sandbox, &into, warm, (available, machine))
                            })
                            .await
                        };
                        let owned = made.map_err(|source| EngineError::Io {
                            path: config.work_dir.dir,
                            source,
                        })?;
                        (Some(owned), None)
                    }
                    Availability::Unavailable(cause) => (None, Some(Fallback(cause))),
                }
            }
        };
        let cores =
            NonZeroU32::new(u32::try_from(available / config.slots.get()).unwrap_or(u32::MAX))
                .unwrap_or(NonZeroU32::MIN);
        let core = Core {
            store: Arc::new(Recording::new(store, database.clone(), Adder::Build)),
            cache: shikumi_cache::Cache::new(config.cache.dir, database),
            handed: config.cache.handed,
            locks: config.cache.locks,
            fetching: config.cache.fetching,
            dir: config.dir,
            owned,
            slots: queue::Queue::new(config.slots.get()),
            units: queue::Queue::new(config.slots.get().saturating_mul(2)),
            admission: queue::Queue::admission(config.slots.get()),
            started: std::sync::atomic::AtomicU64::new(0),
            cores,
            options: tokio::sync::OnceCell::new(),
            closures: Closures::default(),
            #[cfg(test)]
            probe: Arc::default(),
        };
        Ok((
            Self {
                core: Arc::new(core),
            },
            fallback,
        ))
    }

    /// the executor this engine runs units with.
    pub fn executor(&self) -> Executor {
        self.core.executor()
    }

    #[cfg(test)]
    pub(crate) fn probe(&self) -> &Probe {
        &self.core.probe
    }

    /// the cores each unit is told it may use, in the owned sandbox and in a derivation built on
    /// this machine.
    pub fn cores(&self) -> NonZeroU32 {
        self.core.cores
    }

    /// returns once at least `count` asks wait for admission or a build slot, the two queues a unit
    /// waits in on its way to its run. it's for a test that orders its steps by the engine's own
    /// queues rather than by how long they take.
    pub async fn asks_waiting(&self, count: usize) {
        self.core
            .slots
            .waited_by_with(&self.core.admission, count)
            .await;
    }

    /// builds `plan`, recording where its time went in `trace`, where `released` is what made
    /// the plan, which releases the build's first steps. dropping the future stops the build:
    /// every unit's task is aborted, killing what it ran and closing its connections.
    pub async fn build<P: Plan>(
        &self,
        plan: Arc<P>,
        trace: &Arc<Trace>,
        released: Chain,
    ) -> Result<Built<T::Hold>, EngineError> {
        schedule::build(&self.core, plan, trace, released, None).await
    }

    /// [`Engine::build`], rooting what it built in `rooting`'s generations before the hold is
    /// handed back. when every guard holds, nothing is asked of the store and no connection is
    /// opened. otherwise the store is opened and asked once about the inputs, what the walk
    /// found and what the generations name.
    pub async fn build_rooted<P: Plan>(
        &self,
        plan: Arc<P>,
        trace: &Arc<Trace>,
        released: Chain,
        rooting: &Rooting,
    ) -> Result<Built<T::Hold>, EngineError> {
        schedule::build(&self.core, plan, trace, released, Some(rooting)).await
    }

    /// confirms an asserted output by building `action`, the action that asserted it, as a
    /// derivation in its own output family. `inputs` are its plan's, which the store may lack:
    /// those the action reads are added first. see [`confirm`] for what's refused.
    pub async fn confirm(
        &self,
        asserted: &StorePath,
        action: &shikumi_action::Action,
        inputs: &[Input],
        trace: &Arc<Trace>,
        released: Chain,
    ) -> Result<(Confirmation, T::Hold), EngineError> {
        confirm::confirm(&self.core, asserted, action, inputs, trace, released).await
    }
}

/// a command stopped by Ctrl-C.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// runs the work `work` makes until it finishes or the process gets Ctrl-C twice.
///
/// the first Ctrl-C sets the signal `work` was handed, which asks a build to stop its compilers and
/// save what it finished. the work goes on until it has. work that let the signal go has nothing to
/// save, and ends then. the second Ctrl-C drops the work's future before this returns, which stops
/// it without saving. its sandboxed programs are killed and its daemon connections close, so the
/// daemon stops their builds and drops their temporary roots.
pub async fn interruptible<F: Future>(
    work: impl FnOnce(tokio::sync::watch::Receiver<bool>) -> F,
) -> Result<F::Output, Interrupted> {
    // a process that can't listen for the signal still runs its work. Ctrl-C then ends it the
    // default way, which kills the sandboxes with it and closes its connections.
    let ctrl_c = || async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    let (ask, asked) = tokio::sync::watch::channel(false);
    let work = work(asked);
    tokio::pin!(work);
    tokio::select! {
        output = &mut work => return Ok(output),
        () = ctrl_c() => {
            if ask.send(true).is_err() {
                return Err(Interrupted);
            }
        }
    }
    tokio::select! {
        output = &mut work => Ok(output),
        () = ctrl_c() => Err(Interrupted),
    }
}

/// the store paths the links in `roots` name, such as a worktree's root generations. a directory
/// that isn't there names none.
pub fn linked(roots: &std::path::Path, dir: &StoreDir) -> std::io::Result<BTreeSet<String>> {
    let prefix = format!("{}/", dir.as_str());
    let mut linked = BTreeSet::new();
    for link in shikumi_state::listed(roots)? {
        if let Ok(target) = std::fs::read_link(link)
            && let Some(target) = target.to_str()
            && target.starts_with(&prefix)
        {
            linked.insert(target.to_owned());
        }
    }
    Ok(linked)
}

/// where a piece of a build's work says what it did: the trace, and the chain its steps follow on.
pub(crate) struct Steps<'a> {
    pub(crate) trace: &'a Trace,
    pub(crate) chain: &'a mut Chain,
}

impl<'a> Steps<'a> {
    pub(crate) fn new(trace: &'a Trace, chain: &'a mut Chain) -> Self {
        Self { trace, chain }
    }

    /// times `work` as the next step, for no unit.
    pub(crate) async fn time<R>(&mut self, step: Step, work: impl Future<Output = R>) -> R {
        self.trace.time_step(self.chain, step, None, work).await
    }
}

/// records `paths` in `trace` as store paths the build added, so its build line names them.
pub(crate) fn added<'a>(
    trace: &Trace,
    dir: &StoreDir,
    paths: impl IntoIterator<Item = &'a StorePath>,
) {
    trace.added(paths.into_iter().map(|path| dir.display(path)));
}

#[cfg(test)]
mod tests {
    use super::*;

    // a failed build's warnings are of whatever went wrong beside its error, warm state or not.
    #[test]
    fn a_failed_build_s_warnings_follow_its_error() {
        let failed = EngineError::Warned {
            error: Box::new(EngineError::Plan("no units".to_owned())),
            warnings: vec!["a download waited".to_owned()],
        };
        let said = failed.to_string();
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines.last(), Some(&"warning: a download waited"), "{said}");
    }

    /// says which thread dropped it.
    struct Telling(std::sync::mpsc::Sender<std::thread::ThreadId>);

    impl Drop for Telling {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    // what a build spent is freed off whichever thread lets go of it, however it's let go of. a
    // caller that drops it on a runtime worker mustn't hold every other task there for as long as
    // the freeing takes.
    #[test]
    fn spent_work_dropped_on_a_runtime_is_freed_off_its_thread() {
        let (told, telling) = std::sync::mpsc::channel();
        let here = std::thread::current().id();
        shikumi_testing::runtime().block_on(async {
            let mut spent = Spent::default();
            spent.keep(Telling(told));
            drop(spent);
        });
        let freed_on = telling
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the spent work was never freed");
        assert_ne!(
            freed_on, here,
            "the spent work was freed on the thread that dropped it"
        );
    }

    // a person reads a failure of the cache's as the engine words its own, and what frees memory
    // or falls back to disk reads its errno.
    #[test]
    fn a_failure_of_the_cache_s_reads_as_the_engine_s_own() {
        let refused = shikumi_derivation::StoreName::new("a name").unwrap_err();
        let said = format!("the build plan: a cached path's name: {refused}");
        assert_eq!(
            EngineError::from(CacheError::Name(refused)).to_string(),
            said
        );
        let itself = CacheError::SelfReference(SelfReference {
            name: "out".to_owned(),
        });
        assert_eq!(
            EngineError::from(itself).to_string(),
            "unit out: 'out' refers to itself, and a content-addressed source path can't: a \
             content-addressed output can't refer to its own path, so a unit whose output does has \
             to be a leaf"
        );
        let full = CacheError::Io {
            path: PathBuf::from("/cache"),
            source: std::io::Error::from_raw_os_error(libc::ENOSPC),
        };
        let said = full.to_string();
        let full = EngineError::from(full);
        assert_eq!(full.to_string(), said);
        assert_eq!(full.os_error(), Some(libc::ENOSPC));
    }

    // a row's tier is the side of the front tier its copy was handed to, or the stable names
    // once it's landed. a directory whose name only starts with a side's isn't in it, and a
    // front copy outside both sides is its own tier.
    #[test]
    fn a_row_s_tier_is_the_side_it_was_handed_to_or_the_stable_names() {
        use std::path::Path;
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("copy");
        std::fs::write(&copy, "x").unwrap();
        let cache = Cache {
            dir: shikumi_cache::CacheDir::new(directory.path().join("cache")),
            handed: WorkPlace {
                dir: PathBuf::from("/shm/handed"),
                disk: Some(PathBuf::from("/home/handed")),
            },
            locks: shikumi_state::locks::Locks::at(directory.path()),
            fetching: Fetching::on_disk(directory.path().join("fetches")),
        };
        let row = |front: Option<&str>| shikumi_cache::Cached {
            path: StorePath::from_base_name("00000000000000000000000000000000-out").unwrap(),
            nar_hash: shikumi_derivation::Sha256::from_bytes([1; 32]),
            bytes: 1,
            references: Vec::new(),
            stats: shikumi_cache::CopyStats::of(&copy).unwrap(),
            front: front.map(PathBuf::from),
        };
        let tier = |front| cache.tier_of(&row(front));
        assert_eq!(tier(None), cache.dir.names());
        assert_eq!(tier(Some("/shm/handed/3/out")), Path::new("/shm/handed"));
        assert_eq!(tier(Some("/home/handed/4/out")), Path::new("/home/handed"));
        assert_eq!(
            tier(Some("/shm/handed2/out")),
            Path::new("/shm/handed2/out")
        );
        assert_eq!(tier(Some("/elsewhere/out")), Path::new("/elsewhere/out"));
    }
}
