//! a workspace built from start to finish, which `shikumi build` runs: planned, then built by the
//! engine, which roots the outputs in the workspace's next root generation before the build's
//! hold goes, so nothing the build made is collectable in between. what the command does while it
//! connects, and when it connects at all, is in docs/explanation/architecture.md, under Language
//! backends.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::StoreDir;
use shikumi_engine::{Choice, Config, Engine, Executor, Fallback, Plan, Rooting};
use shikumi_outputs::{Generation, Generations};
use shikumi_state::{Database, StateDir};
use shikumi_trace::{BuildLine, Outcome, Step, Trace};
use shikumi_transport::{ClientOptions, Endpoint, StoreTransport, WorkerStore};

use crate::{Planned, RustError, Selection, Toolchain};

/// what to build and how.
#[derive(Debug)]
pub struct Request {
    /// the workspace's `Cargo.toml`, or a member's, which Cargo resolves to the workspace.
    pub manifest: PathBuf,
    /// which of the workspace's targets to build.
    pub selection: Selection,
    pub toolchain: Toolchain,
    /// the local daemon's socket. roots are links on the daemon's machine, so the daemon is this
    /// machine's.
    pub socket: PathBuf,
    pub choice: Choice,
    /// how many units run at once.
    pub slots: NonZeroUsize,
    /// how many root generations the workspace keeps, this build's among them.
    pub keep: NonZeroUsize,
    /// where to write the build's trace, if anywhere.
    pub trace: Option<PathBuf>,
    /// where to write rust-project.json for the finished build, if anywhere.
    pub rust_project: Option<PathBuf>,
}

/// a finished build, for the user.
#[derive(Debug)]
pub struct Report {
    /// why the build ran every unit as a derivation when the owned sandbox was asked for.
    pub fallback: Option<Fallback>,
    pub executor: Executor,
    pub planning: Planned,
    pub units: usize,
    /// the units an executor ran; the rest were reused.
    pub ran: usize,
    /// NAR bytes of the workspace's sources sent to the store.
    pub source_bytes: u64,
    /// NAR bytes of the units' outputs sent to the store.
    pub output_bytes: u64,
    /// the generation that roots the build's outputs.
    pub generation: Generation,
    /// whether the build seeded incremental sessions, and why not when it didn't.
    pub seeding: Seeding,
    /// what went wrong with warm state, which cost speed and failed nothing.
    pub warnings: Vec<String>,
    /// the inotify limit the owned sandbox's slots ran into, which cost speed and failed
    /// nothing.
    pub unwatched: Option<shikumi_engine::WatchLimit>,
    /// each variable a build script read that's set in the caller's environment and that the
    /// build didn't pass it, which the build names, once each.
    pub host_variables: Vec<crate::HostVariable>,
    /// what the units that ran were seeded from.
    pub seeds: shikumi_engine::Seeds,
    /// how many work products the kept sessions took from their seeds rather than made again.
    pub reused: usize,
    /// each binary and test executable, at its path in the store.
    pub executables: Vec<Built>,
}

/// whether a build seeded each crate's incremental session from an earlier one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seeding {
    Supported,
    NotSupported(Unseeded),
}

/// why a build doesn't seed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unseeded {
    /// a system without the Linux sandbox's fixed paths, such as macOS.
    NoFixedPaths,
    /// every unit ran as a derivation, which starts every session empty.
    Derivations,
}

impl std::fmt::Display for Unseeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoFixedPaths => {
                "seeding needs a crate's session at a fixed path, which only the Linux sandbox \
                 gives, so every crate builds without incremental state"
            }
            Self::Derivations => {
                "only the owned sandbox seeds, and a derivation starts every session empty"
            }
        })
    }
}

/// a binary or test executable a build made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub test: bool,
    pub package: String,
    pub target: String,
    pub path: PathBuf,
    /// the package's directory, which Cargo runs its tests from.
    pub directory: PathBuf,
}

/// where the worktree at `root` keeps its incremental sessions: beside its root generations, so a
/// deleted worktree's sessions go with its roots.
pub fn sessions_dir(root: &Path) -> PathBuf {
    Generations::for_worktree(root, NonZeroUsize::MIN)
        .dir()
        .join("sessions")
}

/// builds the workspace `request` names. dropping the future stops the build, as
/// [`Engine::build`] says.
pub async fn build(request: Request) -> Result<Report, RustError> {
    let dir = StoreDir::default();
    // from the command's start, so the trace covers connecting and planning as well as the units.
    let trace = Arc::new(Trace::start());
    // a running unit's queries take one connection each, so there's one per slot. the store
    // opens nothing until it's asked to.
    let store = Arc::new(WorkerStore::new(
        Endpoint::Socket(request.socket),
        dir.clone(),
        request.slots,
    ));
    let caller = crate::ask::Caller::current()?;
    // a build that can't be a guarded no-op will ask the store, so it connects while it plans
    // and scans, which need no store, and pays the longer of the two: one whose store's files
    // aren't readable here, whose plan isn't cached, or whose scan finds a source changed. any
    // other learns whether it needs the store from its guards, and connects only then.
    let (miss, missed) = tokio::sync::oneshot::channel::<()>();
    let unguardable = store.local_roots().is_none();
    let connecting = async {
        if unguardable || missed.await.is_ok() {
            trace
                .time_async(Step::Connect, None, store.open())
                .await
                .map_err(RustError::from)?;
        }
        Ok::<_, RustError>(())
    };
    let planning = crate::make(
        &dir,
        &request.toolchain,
        &request.manifest,
        request.selection,
        &caller,
        crate::Needed::new(move || {
            let _ = miss.send(());
        }),
        &trace,
    );
    // the client's Nix configuration, which the daemon is told with every derivation build, is
    // read beside both.
    let reading = async {
        trace
            .time_async(Step::ClientConfiguration, None, ClientOptions::read())
            .await
            .map_err(RustError::from)
    };
    let ((), (plan, planned), options) = tokio::try_join!(connecting, planning, reading)?;
    let plan = Arc::new(plan);
    let state = StateDir::for_user().map_err(RustError::State)?;
    let database = Database::open(&state.database()).map_err(RustError::State)?;
    let (engine, fallback) = Engine::new(
        store.clone(),
        database,
        Config {
            dir: dir.clone(),
            work_dir: state.engine(),
            slots: request.slots,
            choice: request.choice,
            queued: shikumi_engine::QUEUED,
            options,
            sessions: Some(sessions_dir(plan.root())),
        },
    )
    .await
    .map_err(RustError::Engine)?;
    let rooting = Rooting {
        generations: Generations::for_worktree(plan.root(), request.keep),
        cached: planned == Planned::Cached,
    };
    let built = engine
        .build_rooted(plan.clone(), &trace, &rooting)
        .await
        .map_err(RustError::Engine)?;
    let generation = built
        .generation
        .clone()
        .expect("a rooted build names its generation");
    let ran = built
        .units
        .iter()
        .filter(|unit| matches!(unit.outcome, Outcome::Ran { .. }))
        .count();
    let output_bytes = built.units.iter().map(|unit| unit.sent).sum();
    let outputs: Vec<_> = built.units.iter().map(|unit| unit.output.clone()).collect();
    let seeding = if !plan.keeps_sessions() {
        Seeding::NotSupported(Unseeded::NoFixedPaths)
    } else if engine.executor() == Executor::Derivation {
        Seeding::NotSupported(Unseeded::Derivations)
    } else {
        Seeding::Supported
    };
    trace.build(BuildLine {
        source_bytes_sent: built.source_bytes,
        output_bytes_sent: output_bytes,
        reused: (seeding == Seeding::Supported)
            .then(|| u64::try_from(built.reused).unwrap_or(u64::MAX)),
    });
    if let Some(path) = &request.trace {
        let finished = Arc::into_inner(trace)
            .expect("the engine keeps no handle on a trace once its build returns")
            .finish()
            .map_err(|error| RustError::Trace(error.to_string()))?;
        let mut lines = Vec::new();
        finished
            .write(&mut lines)
            .expect("writing to a Vec doesn't fail");
        tokio::fs::write(path, lines)
            .await
            .map_err(RustError::io(path))?;
    }
    if let Some(path) = &request.rust_project {
        // the model reads what each build script run recorded, small files read one at a time.
        let json = tokio::task::spawn_blocking({
            let (plan, outputs, dir) = (plan.clone(), outputs.clone(), dir.clone());
            let sysroot = PathBuf::from(dir.display(&request.toolchain.rustc));
            let library = PathBuf::from(dir.display(&request.toolchain.library_source));
            move || {
                let project = crate::rust_project(&plan, &outputs, &sysroot, &library, |path| {
                    std::fs::read_to_string(path)
                })?;
                let mut json =
                    serde_json::to_string_pretty(&project).expect("a JSON value serializes");
                json.push('\n');
                Ok::<_, RustError>(json)
            }
        })
        .await
        .expect("building the project model doesn't panic")?;
        tokio::fs::write(path, json)
            .await
            .map_err(RustError::io(path))?;
    }
    // the plan reads each run's directives off disk, small files read one at a time; the caller's
    // environment is asked only whether a name is set, so a value that isn't UTF-8 is no error.
    let host_variables = tokio::task::spawn_blocking({
        let (plan, outputs, dir) = (plan.clone(), outputs.clone(), dir.clone());
        move || {
            plan.host_variables(
                &outputs,
                |path| PathBuf::from(dir.display(path)),
                |name| std::env::var_os(name).is_some(),
            )
        }
    })
    .await
    .expect("naming the caller's variables doesn't panic");
    let executables = plan
        .executables()
        .map(|executable| Built {
            test: executable.test,
            package: executable.package.to_owned(),
            target: executable.target.to_owned(),
            path: Path::new(&dir.display(&outputs[executable.unit])).join(executable.file),
            directory: executable.directory.to_owned(),
        })
        .collect();
    Ok(Report {
        seeding,
        warnings: built.warnings.clone(),
        unwatched: built.unwatched,
        host_variables,
        seeds: built.seeds,
        reused: built.reused,
        fallback,
        executor: engine.executor(),
        planning: planned,
        units: plan.units().len(),
        ran,
        source_bytes: built.source_bytes,
        output_bytes,
        generation,
        executables,
    })
}
