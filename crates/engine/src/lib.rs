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

mod closure;
mod confirm;
mod derive;
mod inputs;
mod jobserver;
mod owned;
mod plan;
mod schedule;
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
use shikumi_trace::{Outcome, Trace};
use shikumi_transport::{ClientOptions, StoreTransport, TransportError};
use tokio::sync::Semaphore;

pub use plan::{Input, Pair, Plan, Unit, Warm};
pub use shikumi_state::Confirmation;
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

/// the engine's settings for one command.
#[derive(Debug, Clone)]
pub struct Config {
    pub dir: StoreDir,
    /// a directory of the engine's own, for the owned sandbox's root and its runs' outputs.
    pub work_dir: PathBuf,
    /// how many units run at once.
    pub slots: NonZeroUsize,
    pub choice: Choice,
    /// the most bytes of owned outputs a build keeps waiting for the store, by their NARs' sizes.
    /// a unit whose output doesn't fit waits, holding its slot, until the store has taken earlier
    /// ones, so a slow store slows the build rather than piling up outputs it hasn't taken; an
    /// output waits on disk, never in memory. it bounds the outputs not yet in the store, beside
    /// the one each waiting unit has written; what that makes of the build's run directories is
    /// in docs/explanation/architecture.md, under Execution. [`QUEUED`] suits a build.
    pub queued: NonZeroUsize,
    /// what the client's Nix configuration says, which every derivation build tells the daemon
    /// beside its cores.
    pub options: ClientOptions,
    /// the worktree's directory for its own warm sessions, one per key, which the owned sandbox
    /// seeds from first and keeps each finished run's in. without one, a run seeds only from a
    /// store snapshot and keeps nothing locally.
    pub sessions: Option<PathBuf>,
}

/// the owned outputs' NAR bytes a build keeps waiting for the store unless its config says
/// otherwise: room for many small outputs, or a few large ones beside the units still running.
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

impl From<SandboxError> for EngineError {
    fn from(error: SandboxError) -> Self {
        Self::Sandbox(error)
    }
}

impl EngineError {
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
    /// the generation that roots the outputs, for a build given a [`Rooting`].
    pub generation: Option<Generation>,
    /// what the build's runs were seeded from.
    pub seeds: Seeds,
    /// how many work products the runs' finished sessions kept from their seeds rather than made
    /// again, which is what shows a seed was used, not only given.
    pub reused: usize,
    /// what went wrong with warm state, which is a cache: it costs speed and never fails a build.
    pub warnings: Vec<String>,
    /// the inotify limit the owned sandbox's slots ran into, which costs speed and never fails a
    /// build.
    pub unwatched: Option<WatchLimit>,
    pub hold: H,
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
    /// one permit per unit or confirmation allowed to run at once, whichever executor runs it.
    pub(crate) slots: Arc<Semaphore>,
    /// what a unit's `NIX_BUILD_CORES` says, whichever executor runs it: the cores the process
    /// may use split over the slots, and at least one, so the units running at once use the
    /// machine's cores together, never each. a derivation is told it through the transport, never
    /// through anything its hash covers, and only when its daemon builds on this machine: one
    /// elsewhere has cores of its own, which its own setting gives.
    pub(crate) cores: NonZeroU32,
    /// [`Config::options`].
    pub(crate) options: ClientOptions,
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
        let root = config.work_dir.join("root");
        tokio::fs::create_dir_all(&root)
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
                        let work = config.work_dir.clone();
                        let warm =
                            warm::WarmStore::new(config.sessions, config.work_dir.join("warm"));
                        // the sweep of ended engines' leftovers is blocking file work.
                        let made = {
                            let into = work.clone();
                            blocking(move || Owned::new(sandbox, into, warm, available)).await
                        };
                        let owned =
                            made.map_err(|source| EngineError::Io { path: work, source })?;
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
            slots: Arc::new(Semaphore::new(config.slots.get())),
            cores,
            options: config.options,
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

    /// builds `plan`, recording where its time went in `trace`. dropping the future stops the
    /// build: every unit's task is aborted, killing what it ran and closing its connections.
    pub async fn build<P: Plan>(
        &self,
        plan: Arc<P>,
        trace: &Arc<Trace>,
    ) -> Result<Built<T::Hold>, EngineError> {
        schedule::build(&self.core, plan, trace, None).await
    }

    /// [`Engine::build`], rooting what it built in `rooting`'s generations before the hold is
    /// handed back. when every guard holds, nothing is asked of the store and no connection is
    /// opened; otherwise the store is opened and asked once about the inputs, what the walk
    /// found and what the generations name.
    pub async fn build_rooted<P: Plan>(
        &self,
        plan: Arc<P>,
        trace: &Arc<Trace>,
        rooting: &Rooting,
    ) -> Result<Built<T::Hold>, EngineError> {
        schedule::build(&self.core, plan, trace, Some(rooting)).await
    }

    /// confirms an asserted output by building `action`, the action that asserted it, as a
    /// derivation in its own output family. see [`confirm`] for what's refused.
    pub async fn confirm(
        &self,
        asserted: &StorePath,
        action: &shikumi_action::Action,
        trace: &Arc<Trace>,
    ) -> Result<(Confirmation, T::Hold), EngineError> {
        confirm::confirm(&self.core, asserted, action, trace).await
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

/// runs `work` until it finishes or the process gets Ctrl-C. on Ctrl-C the work's future is
/// dropped before this returns, which is what stops it: its sandboxed programs are killed and its
/// daemon connections close, so the daemon stops their builds and drops their temporary roots.
pub async fn interruptible<F: Future>(work: F) -> Result<F::Output, Interrupted> {
    // a process that can't listen for the signal still runs its work; Ctrl-C then ends it the
    // default way, which kills the sandboxes with it and closes its connections.
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        output = work => Ok(output),
        () = interrupted => Err(Interrupted),
    }
}

/// runs blocking work on the runtime's blocking pool, off its workers, and gives back what it
/// returns. a panic there is a bug in Shikumi, so it goes on as a panic of the task awaiting it,
/// as one in that task would.
pub(crate) async fn blocking<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> R {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}
