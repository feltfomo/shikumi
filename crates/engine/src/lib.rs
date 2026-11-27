//! the build engine: it schedules a plan's units as dataflow and runs each one's action through
//! one of two executors, the owned sandbox or one derivation per unit, behind the same action
//! record. a unit starts as soon as its own inputs have outputs, never by graph level.
//!
//! the engine owns a build's concurrency and cancellation. one build-slot semaphore bounds how
//! many units and confirmations run at once, across every build on the engine, whichever executor
//! runs them, and every task belongs to the build that started it, so dropping a build's future
//! stops everything it was doing; [`interruptible`] ties that to Ctrl-C. what a drop ends, in the
//! sandbox and in the daemon, is in docs/explanation/architecture.md, under Execution and Store
//! transport.
//!
//! every check whose answer decides what's reused or named holds what it found, in one hold for
//! the whole build, which [`Built`] hands to the caller to keep until it has rooted the outputs.

mod aside;
mod closure;
mod confirm;
mod derive;
mod ingest;
mod inputs;
mod jobserver;
mod lane;
mod owned;
mod plan;
mod queue;
mod schedule;
mod upkeep;
mod warm;
mod workdir;

use std::collections::BTreeSet;
use std::fmt;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_action::ActionError;
use shikumi_derivation::{SelfReference, StoreDir, StorePath};
pub use shikumi_outputs::Guard;
use shikumi_outputs::{Generation, Generations, ReaddressError};
pub use shikumi_sandbox::WatchLimit;
use shikumi_sandbox::{Availability, Cause, Sandbox, SandboxError};
use shikumi_state::{Database, StateError};
pub use shikumi_trace::Executor;
use shikumi_trace::{Chain, Outcome, Trace};
use shikumi_transport::{StoreTransport, TransportError};

pub use aside::{has_set_aside, remove_set_aside};
pub use ingest::{
    Discard, Discarded, Ingested, KeptRuns, LateAdds, Owner, Running, adopt, compiling_lock,
    root_printed, running, wait as wait_for_owner,
};
pub use owned::NO_SPACE;
pub use plan::{Input, Node, Pair, Plan, ToolRun, Tree, Unit, Warm};
pub use shikumi_state::Confirmation;
pub use upkeep::{sweep_memory, upkeep};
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
    /// whether a build that asks for this may run its units in the owned sandbox, the one
    /// executor that shows an input's [`Tree`]: what a plan's inputs need kept beside them.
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
    pub choice: Choice,
    /// the build's room: the most bytes of owned outputs it holds on disk until its units are
    /// done, by their NARs' sizes. a unit whose output doesn't fit waits, holding neither a build
    /// slot nor a unit-work place, while the build makes room by adding its oldest outputs and
    /// removing their directories; an output waits on disk, never in memory. the outputs that wait
    /// are bounded too: no unit starts while they're this many bytes. what that makes of the
    /// build's run directories is in
    /// docs/explanation/architecture.md, under Execution. [`QUEUED`] suits a build.
    pub queued: NonZeroUsize,
    /// the worktree's directory for its own warm sessions, one per key, which the owned sandbox
    /// seeds from first and keeps each finished run's in. without one, a run seeds only from a
    /// store snapshot and keeps nothing locally.
    pub sessions: Option<PathBuf>,
}

/// the bytes the owned outputs a build holds until its units are done may take on disk, unless its
/// config says otherwise: past it the build makes room by adding its oldest. an ordinary build's
/// outputs never reach it.
pub const QUEUED: NonZeroUsize = NonZeroUsize::new(256 << 20).expect("256 MiB isn't zero");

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
    /// a confirmation whose derivation reads paths the store lacks, such as a source an edit
    /// build kept on disk and never added.
    Unadded {
        unit: String,
        missing: Vec<StorePath>,
    },
    /// what a build handed the owner it started isn't what the owner was told it is.
    Handed(String),
    /// a build asked to stop, which stopped its compilers and saved what it had finished.
    Interrupted,
    /// a unit's process with its codegen unit released nothing for the metadata unit.
    Unreleased {
        unit: String,
        why: Unreleased,
    },
    /// a build that failed, with what went wrong with its warm state on the way.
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
                    "; a build in the owned sandbox adds a source only once an output refers to \
                     it, and a build of derivations, such as push's, adds every one",
                )
            }
            Self::Handed(what) => write!(f, "what the build handed its owner: {what}"),
            Self::Interrupted => f.write_str(
                "interrupted: its compilers were stopped, and what it had finished is saved",
            ),
            Self::Warned { error, warnings } => {
                write!(f, "{error}")?;
                for warning in warnings {
                    write!(f, "\nwarm state: {warning}")?;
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

impl From<ReaddressError> for EngineError {
    fn from(error: ReaddressError) -> Self {
        Self::Readdress(error)
    }
}

/// why a codegen unit's process released nothing for its metadata unit: what went wrong, and the
/// errno of the build's own system call that failed, where one did. a program's failure carries
/// none, whatever its log says.
#[derive(Debug)]
pub struct Unreleased {
    pub what: String,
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
            | Self::Handed(_)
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
    /// the output's NAR bytes sent to the store for it; zero when its address was already valid.
    pub sent: u64,
}

/// where a build roots its outputs: a worktree's generations, which the build's next one goes
/// into unless the newest already roots the same set, and whether the plan came from a cache, so
/// nothing it was made from changed since it was kept, which the no-op guards rest on.
#[derive(Debug, Clone)]
pub struct Rooting {
    pub generations: Generations,
    pub cached: bool,
    /// set once the build is asked to stop, as a first Ctrl-C does: its compilers are stopped at
    /// once, and with nothing compiling it saves what it had finished, its outputs and their
    /// records and the sessions they left, before it returns. none where nothing can ask.
    pub interrupt: Option<tokio::sync::watch::Receiver<bool>>,
    /// how the build may leave the adds that haven't landed when its units are done to the
    /// worktree's ingest owner and return; without it, it waits for every add.
    pub late: Option<Late>,
}

/// how a build hands its late adds over.
#[derive(Debug, Clone)]
pub struct Late {
    /// where it moves the paths it hands over: the state directory's place for them, beside the
    /// engine's work directory, each on the filesystem of the runs that wrote them, since an
    /// output moves there by a rename.
    pub pending: WorkPlace,
}

/// a directory a build works in and, for one in memory, the same on disk, where the build's work
/// goes on once the memory filesystem is full. what fills it, and how a run that failed for want
/// of room runs again on disk, is in docs/explanation/architecture.md, under The memory root.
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
    /// from the guards alone: every unit was found, and its outputs are rooted as they'd be, so
    /// the store wasn't asked anything.
    Guards,
    /// from the store, in one query: a build that roots nothing, or one whose rooting this guard
    /// failed for.
    Store(Option<Guard>),
}

/// a finished build: each unit's output, in plan order, the warm state's store snapshots it
/// published, and the hold, the transport's own, that keeps all of them valid until the caller
/// drops it, once it has rooted them.
#[derive(Debug)]
pub struct Built<H> {
    pub units: Vec<Produced>,
    pub snapshots: BTreeSet<StorePath>,
    /// how the build learned what it could reuse.
    pub asked: Asked,
    /// the NAR bytes of the plan's inputs it sent to the store.
    pub source_bytes: u64,
    pub rooted_by: RootedBy,
    /// the paths the build returned before their adds landed, each with where its bytes are
    /// until its owner adds it. none is present: nothing names one as a store path until it is.
    pub pending: std::collections::BTreeMap<StorePath, PathBuf>,
    /// what the build's runs were seeded from.
    pub seeds: Seeds,
    /// whether the memory filesystem the build's work directory is on filled, which sent the
    /// runs that started after to disk.
    pub filled: bool,
    /// how many work products the runs' finished sessions kept from their seeds rather than made
    /// again, which is what shows a seed was used, not only given.
    pub reused: usize,
    /// what went wrong with warm state, which is a cache: it costs speed and never fails a build.
    pub warnings: Vec<String>,
    /// the inotify limit the owned sandbox's slots ran into, which costs speed and never fails a
    /// build.
    pub unwatched: Option<WatchLimit>,
    /// what each unit's program printed when it ran and succeeded, such as its compiler's
    /// warnings, by its place in the plan, in plan order; a unit whose program printed nothing,
    /// or that didn't run, has none.
    pub printed: Vec<(usize, String)>,
    /// what released the build's end, its last steps, which releases whatever the caller does
    /// with what it built.
    pub chain: Chain,
    pub hold: H,
    pub spent: Spent,
}

/// what roots a build's outputs once it returns.
#[derive(Debug)]
pub enum RootedBy {
    /// a build given no [`Rooting`] roots nothing.
    Nothing,
    /// the generation the build wrote.
    Generation(Generation),
    /// the build handed paths, or its runs' keeps, to its worktree's owner, and named its
    /// generation for the owner to write once they're in the store. its caller has to start the
    /// owner: until then only the build's hold keeps what it made.
    Owner {
        /// the runs' keeps and publishes, each with its key's lock, for the owner to do once it
        /// holds what the build handed it.
        keeps: Vec<warm::HandedKeep>,
    },
}

impl RootedBy {
    /// the generation the build wrote, if it wrote one.
    pub fn written(&self) -> Option<&Generation> {
        match self {
            Self::Generation(generation) => Some(generation),
            Self::Nothing | Self::Owner { .. } => None,
        }
    }
}

/// what a build made and reads no more, such as what its walk made of each unit, given to its
/// caller rather than freed before the build returns: freeing it costs about what making it did,
/// and nothing waits for it. however it's let go of, it's freed on the data-parallel pool, never
/// on the thread that lets go: dropped, the pool frees it on its own, and [`Spent::free`] waits
/// for that. a command about to exit leaves it to the process's end, where the system takes the
/// memory back whole.
#[derive(Default)]
pub struct Spent(Vec<Box<dyn Send>>);

impl Spent {
    /// keeps `value` until the spent work is freed.
    pub fn keep<T: Send + 'static>(&mut self, value: T) {
        self.0.push(Box::new(value));
    }

    /// frees what's kept on the data-parallel pool; the future ends once it's freed. the job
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

/// how many of a build's runs started from each kind of seed; the rest started empty.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Seeds {
    /// the worktree's own latest session for the unit's key.
    pub own: usize,
    /// a copy of it, for a run that leaves no session in its place.
    pub own_copy: usize,
    /// the store snapshot recorded for the key.
    pub snapshot: usize,
}

impl<H> Built<H> {
    /// every unit's output and every snapshot the build published, for a root generation.
    pub fn outputs(&self) -> BTreeSet<StorePath> {
        self.units
            .iter()
            .map(|unit| unit.output.clone())
            .chain(self.snapshots.iter().cloned())
            .collect()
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
    pub(crate) store: Arc<T>,
    pub(crate) dir: StoreDir,
    pub(crate) database: Database,
    pub(crate) owned: Option<Owned>,
    /// one permit per unit or confirmation allowed to run at once, whichever executor runs it,
    /// each free one granted by [`queue::Priority`]: an earlier build's first, then the tallest
    /// unit waiting.
    pub(crate) slots: Arc<queue::Queue>,
    /// the room for units' work around their processes' runs, outside any build slot, granted in
    /// the slots' order: twice the slots, so a unit can be ready for each slot as another finishes
    /// with its own, while that work, which waits on disks and the daemon, can't queue without
    /// bound.
    pub(crate) units: Arc<queue::Queue>,
    /// one permit per unit started and not yet past its process, granted in the slots' order
    /// before a unit-work place: four times the slots. what it bounds is in
    /// docs/explanation/architecture.md, under Early cutoff.
    pub(crate) admission: Arc<queue::Queue>,
    /// how many builds and confirmations have started on the engine, which orders their claims on
    /// its slots.
    pub(crate) started: std::sync::atomic::AtomicU64,
    /// what a unit's `NIX_BUILD_CORES` says, whichever executor runs it: the cores the process
    /// may use split over the slots, and at least one, so the units running at once use the
    /// machine's cores together, never each. a derivation is told it through the transport, never
    /// through anything its hash covers, and only when its daemon builds on this machine: one
    /// elsewhere has cores of its own, which its own setting gives.
    pub(crate) cores: NonZeroU32,
    /// what the client's Nix configuration says, which every derivation build on this machine
    /// tells the daemon beside its cores: read the first time one needs it, so a build that runs
    /// no derivation never reads it.
    pub(crate) options: tokio::sync::OnceCell<derive::OptionsRead>,
    pub(crate) closures: Closures,
    /// [`Config::queued`], in the permits a build's room for waiting outputs starts with.
    pub(crate) queued: u32,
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
        let available = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
        let (owned, fallback) = match config.choice {
            Choice::Derivations => (None, None),
            Choice::Edit => {
                let sandbox = Sandbox::new(root);
                match sandbox.probe().await {
                    Availability::Available => {
                        let warm =
                            warm::WarmStore::new(config.sessions, config.work_dir.dir.join("warm"));
                        // the sweep of ended engines' leftovers is blocking file work.
                        let made = {
                            let into = config.work_dir.clone();
                            shikumi_parallel::blocking(move || {
                                Owned::new(sandbox, &into, warm, available)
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
            store,
            dir: config.dir,
            database,
            owned,
            slots: queue::Queue::new(config.slots.get()),
            units: queue::Queue::new(config.slots.get().saturating_mul(2)),
            admission: queue::Queue::new(config.slots.get().saturating_mul(4)),
            started: std::sync::atomic::AtomicU64::new(0),
            cores,
            options: tokio::sync::OnceCell::new(),
            closures: Closures::default(),
            // a semaphore hands out at most u32 permits at once, which is 4 GiB here.
            queued: u32::try_from(config.queued.get()).unwrap_or(u32::MAX),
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

    /// the cores each unit is told it may use, in the owned sandbox and in a derivation built on
    /// this machine.
    pub fn cores(&self) -> NonZeroU32 {
        self.core.cores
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
    /// opened; otherwise the store is opened and asked once about the inputs, what the walk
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
    /// derivation in its own output family. see [`confirm`] for what's refused.
    pub async fn confirm(
        &self,
        asserted: &StorePath,
        action: &shikumi_action::Action,
        trace: &Arc<Trace>,
        released: Chain,
    ) -> Result<(Confirmation, T::Hold), EngineError> {
        confirm::confirm(&self.core, asserted, action, trace, released).await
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

/// runs the work `work` makes until it finishes or the process gets Ctrl-C twice. the first Ctrl-C
/// sets the signal `work` was handed, which asks a build to stop its compilers and save what it
/// finished, and the work goes on until it has; work that let the signal go has nothing to save,
/// and ends then. the second drops the work's future before this returns, which stops it
/// without saving: its sandboxed programs are killed and its daemon connections close, so the
/// daemon stops their builds and drops their temporary roots.
pub async fn interruptible<F: Future>(
    work: impl FnOnce(tokio::sync::watch::Receiver<bool>) -> F,
) -> Result<F::Output, Interrupted> {
    // a process that can't listen for the signal still runs its work; Ctrl-C then ends it the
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

/// the store paths the links in `roots` name, such as a worktree's root generations: a directory
/// that isn't there names none.
pub fn linked(roots: &std::path::Path, dir: &StoreDir) -> std::io::Result<BTreeSet<String>> {
    let prefix = format!("{}/", dir.as_str());
    let entries = match std::fs::read_dir(roots) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    };
    let mut linked = BTreeSet::new();
    for entry in entries {
        if let Ok(target) = std::fs::read_link(entry?.path())
            && let Some(target) = target.to_str()
            && target.starts_with(&prefix)
        {
            linked.insert(target.to_owned());
        }
    }
    Ok(linked)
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

    /// says which thread dropped it.
    struct Telling(std::sync::mpsc::Sender<std::thread::ThreadId>);

    impl Drop for Telling {
        fn drop(&mut self) {
            let _ = self.0.send(std::thread::current().id());
        }
    }

    // what a build spent is freed off whichever thread lets go of it, however it's let go of:
    // a caller that drops it on its runtime's thread mustn't hold every other task there for as
    // long as the freeing takes, as a build's own walk records once held its adder.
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
}
