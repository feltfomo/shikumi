//! a workspace built from start to finish, which `shikumi build` runs: planned, built by the
//! engine through the local daemon, and its outputs rooted in the workspace's next root generation
//! before the build's hold goes, so nothing the build made is collectable in between.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::StoreDir;
use shikumi_engine::{Choice, Config, Engine, Executor, Fallback, Plan};
use shikumi_outputs::{Generation, Generations};
use shikumi_state::{Database, StateDir};
use shikumi_trace::{Outcome, Step, Trace};
use shikumi_transport::{Endpoint, StoreTransport, WorkerStore};

use crate::{RustError, Selection, Toolchain};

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
    pub units: usize,
    /// the units an executor ran; the rest were reused.
    pub ran: usize,
    /// NAR bytes of the workspace's sources sent to the store.
    pub source_bytes: u64,
    /// NAR bytes of the units' outputs sent to the store.
    pub output_bytes: u64,
    /// the generation that roots the build's outputs.
    pub generation: Generation,
    /// each binary and test executable, at its path in the store.
    pub executables: Vec<Built>,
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

/// builds the workspace `request` names. dropping the future stops the build, as
/// [`Engine::build`] says.
pub async fn build(request: Request) -> Result<Report, RustError> {
    let dir = StoreDir::default();
    // from the command's start, so the trace covers connecting and planning as well as the units.
    let trace = Arc::new(Trace::start());
    // a running unit's queries take one connection each, so there's one per slot.
    let store = Arc::new(
        trace
            .time_async(
                Step::Connect,
                None,
                WorkerStore::connect(Endpoint::Socket(request.socket), dir.clone(), request.slots),
            )
            .await?,
    );
    let hold = <WorkerStore as StoreTransport>::Hold::default();
    let plan = Arc::new(
        crate::plan(
            &store,
            &dir,
            &request.toolchain,
            &request.manifest,
            request.selection,
            &hold,
            &trace,
        )
        .await?,
    );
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
        },
    )
    .await
    .map_err(RustError::Engine)?;
    let built = engine
        .build(plan.clone(), &trace)
        .await
        .map_err(RustError::Engine)?;
    let generations = Generations::for_worktree(plan.root(), request.keep);
    let generation = trace
        .time_async(
            Step::Rooting,
            None,
            generations.write(store.as_ref(), &dir, built.outputs(), &built.hold),
        )
        .await?;
    let ran = built
        .units
        .iter()
        .filter(|unit| matches!(unit.outcome, Outcome::Ran { .. }))
        .count();
    let output_bytes = built.units.iter().map(|unit| unit.sent).sum();
    let outputs: Vec<_> = built.units.iter().map(|unit| unit.output.clone()).collect();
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
        fallback,
        executor: engine.executor(),
        units: plan.units().len(),
        ran,
        source_bytes: plan.source_bytes_sent(),
        output_bytes,
        generation,
        executables,
    })
}
