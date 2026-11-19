//! a workspace built from start to finish, which `shikumi build` runs: planned, then built by the
//! engine, which roots the outputs in the workspace's next root generation before the build's
//! hold goes, so nothing the build made is collectable in between. what the command does while it
//! connects, when it connects at all, how it hands its last adds to the worktree's ingest owner,
//! and where its work is placed are in docs/explanation/architecture.md, under Language backends,
//! Execution and The memory root.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Fallback, Plan, Rooting};
use shikumi_outputs::{Generation, Generations};
use shikumi_state::{Database, StateDir};
use shikumi_trace::{BuildLine, Chain, Outcome, Release, Resource, Step, Trace};
use shikumi_transport::{Endpoint, StoreTransport, WorkerStore};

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
    /// the `shikumi` program a build starts the worktree's ingest owner with, `shikumi ingest`,
    /// to hand it the adds that hadn't landed when the units were done; without one, the build
    /// waits for them.
    pub owner: Option<PathBuf>,
    /// set once the build is asked to stop and save what it finished, as a first Ctrl-C does.
    pub interrupt: Option<tokio::sync::watch::Receiver<bool>>,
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
    /// the generation that roots the build's outputs; none for a build that handed paths over,
    /// whose generation the worktree's ingest owner writes once they're in the store.
    pub generation: Option<Generation>,
    /// how many paths the build handed the worktree's ingest owner.
    pub pending: usize,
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
    /// each binary and test executable, at its path in the store, or, for one whose output was
    /// handed over, at its stable place in the worktree, `.shikumi/bin/<package>/`.
    pub executables: Vec<Built>,
    /// what each unit's program printed when it ran and succeeded, such as rustc's warnings, by
    /// the unit's name, in plan order.
    pub printed: Vec<(String, String)>,
    /// the plan and what the engine made of it, which nothing reads once the build returns.
    pub spent: shikumi_engine::Spent,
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
    // from the command's start, so the trace covers connecting and planning as well as the units.
    let trace = Arc::new(Trace::start());
    let path = request.trace.clone();
    let built = build_traced(request, &trace).await;
    traced(&trace, path.as_deref(), built).await
}

/// `built`, once its trace is written to `path`, if anywhere. a failed build's trace still names
/// what it added, so whoever ran it can delete that, and the build's own error is the one said.
async fn traced<T>(
    trace: &Arc<Trace>,
    path: Option<&Path>,
    built: Result<T, RustError>,
) -> Result<T, RustError> {
    let Some(path) = path else {
        return built;
    };
    if built.is_err() {
        trace.failed();
    }
    let written = write_trace(trace, path).await;
    match (built, written) {
        (Ok(built), Ok(())) => Ok(built),
        (Ok(_), Err(error)) | (Err(error), _) => Err(error),
    }
}

/// writes `trace` to `path`, once the build that recorded it has returned. checking and
/// serializing a large build's trace is CPU work, so it's the pool's.
pub(crate) async fn write_trace(trace: &Arc<Trace>, path: &Path) -> Result<(), RustError> {
    let trace = trace.clone();
    let lines = shikumi_parallel::run(move || {
        let finished = trace
            .finish()
            .map_err(|error| RustError::Trace(error.to_string()))?;
        let mut lines = Vec::new();
        finished
            .write(&mut lines)
            .expect("writing to a Vec doesn't fail");
        Ok::<_, RustError>(lines)
    })
    .await?;
    tokio::fs::write(path, lines)
        .await
        .map_err(RustError::io(path))
}

/// [`build`], recording into `trace`.
async fn build_traced(request: Request, trace: &Arc<Trace>) -> Result<Report, RustError> {
    let dir = StoreDir::default();
    // a running unit's queries take one connection each, so there's one per slot. the store
    // opens nothing until it's asked to.
    let store = Arc::new(WorkerStore::new(
        Endpoint::Socket(request.socket.clone()),
        dir.clone(),
        request.slots,
    ));
    let caller = crate::ask::Caller::current()?;
    // a build that will ask the store connects while it plans, which needs no store, and pays the
    // longer of the two: one whose store's files aren't readable here, which no guard can hold
    // for, connects from the start, and one whose plan cache can't answer, which the guards need,
    // from the moment that's known. any other learns from the engine's walk whether it needs the
    // store, and connects only then.
    let (miss, missed) = tokio::sync::oneshot::channel::<Chain>();
    let miss = match store.local_roots() {
        None => {
            let _ = miss.send(Chain::start());
            None
        }
        Some(_) => Some(miss),
    };
    let connecting = async {
        match missed.await {
            Ok(mut chain) => {
                trace
                    .time_step(&mut chain, Step::Connect, None, store.open())
                    .await
                    .map_err(RustError::from)?;
                Ok::<_, RustError>(Some(chain))
            }
            Err(_) => Ok(None),
        }
    };
    let asking = crate::Asking {
        manifest: &request.manifest,
        selection: request.selection,
        choice: request.choice,
    };
    let planning = crate::make(
        &dir,
        &request.toolchain,
        &asking,
        &caller,
        move |checked| {
            if let Some(miss) = miss {
                let _ = miss.send(Chain::after(checked));
            }
        },
        trace,
    );
    // the state database needs nothing the plan says, so it opens beside planning.
    let opening = async {
        let (opened, span) = trace
            .time_async(
                Step::State,
                None,
                &[Release::Start],
                tokio::task::spawn_blocking(|| {
                    let state = StateDir::for_user()?;
                    let database = Database::open(&state.database())?;
                    Ok::<_, shikumi_state::StateError>((state, database))
                }),
            )
            .await;
        opened
            .expect("opening the state database doesn't panic")
            .map_err(RustError::State)
            .map(|opened| (opened, span))
    };
    let (connected, made, ((state, database), opened)) =
        tokio::try_join!(connecting, planning, opening)?;
    let crate::Made {
        plan,
        planned,
        span,
    } = made;
    let plan = Arc::new(plan);
    // the engine keeps the worktree's sessions, whose directory the plan's root names, so it's
    // made once the plan is, and once the store is connected and the state open, which the join
    // above waits for too.
    let mut made = Chain::after(span);
    made.wait_for(opened);
    if let Some(connected) = &connected {
        made.join(connected);
    }
    // the user's build lock comes first, past a chunk of the memory root's upkeep if one holds
    // it, which is a wait of its own.
    let asked = shikumi_trace::monotonic_ns();
    let building = tokio::task::spawn_blocking(|| {
        shikumi_state::memory::Root::find()
            .map(|root| root.building().map(|building| (root, building)))
            .transpose()
    })
    .await
    .expect("taking the user's build lock doesn't panic")
    .map_err(|source| {
        RustError::State(shikumi_state::StateError::Io {
            path: PathBuf::from(shikumi_state::memory::MOUNT),
            source,
        })
    })?;
    if building.is_some() {
        made.queued(Resource::MemoryUpkeep, asked, shikumi_trace::monotonic_ns());
    }
    let sessions = sessions_dir(plan.root());
    let placing = async {
        let placed = place(building, state, sessions.clone()).await?;
        let engine = Engine::new(
            store.clone(),
            database.clone(),
            Config {
                dir: dir.clone(),
                work_dir: work_place(&placed.work, |dirs| &dirs.engine),
                slots: request.slots,
                choice: request.choice,
                queued: shikumi_engine::QUEUED,
                sessions: Some(sessions.clone()),
            },
        )
        .await
        .map_err(RustError::Engine)?;
        Ok::<_, RustError>((placed, engine))
    };
    // the build holds `placed`, and with it the user's build lock, until it returns.
    let (placed, (engine, fallback)) = trace
        .time_step(&mut made, Step::SandboxSetup, None, placing)
        .await?;
    // a project model names output paths for an editor to read once the build has returned, so a
    // build asked for one waits for its adds rather than reporting a path that isn't present.
    let late = request
        .owner
        .as_ref()
        .filter(|_| request.rust_project.is_none())
        .map(|_| shikumi_engine::Late {
            pending: work_place(&placed.work, |dirs| &dirs.pending),
        });
    let rooting = Rooting {
        generations: Generations::for_worktree(plan.root(), request.keep),
        cached: planned == Planned::Cached,
        late,
        interrupt: request.interrupt.clone(),
    };
    let mut built = engine
        .build_rooted(plan.clone(), trace, made, &rooting)
        .await
        .map_err(RustError::Engine)?;
    let generation = built.generation.clone();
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
        memory: Some(memory_of(&placed.work, built.filled)),
        source_bytes_sent: built.source_bytes,
        output_bytes_sent: output_bytes,
        reused: (seeding == Seeding::Supported)
            .then(|| u64::try_from(built.reused).unwrap_or(u64::MAX)),
        // the trace fills it from what the engine recorded adding.
        added: Vec::new(),
        pending: shikumi_trace::Pending::of(built.pending.keys().map(|path| dir.display(path))),
    });
    // the steps that read what the build made read a pending output's staged copy, and none of
    // their failures returns before the pending paths are handed over, so nothing the build
    // recorded is left without an owner.
    let pending = Arc::new(built.pending.clone());
    let on_disk = {
        let (pending, dir) = (pending.clone(), dir.clone());
        move |path: &Path| staged(&dir, &pending, path)
    };
    let projected = match &request.rust_project {
        Some(path) => {
            // the model reads what each build script run recorded, small files read one at a time.
            let json = tokio::task::spawn_blocking({
                let (plan, outputs, dir) = (plan.clone(), outputs.clone(), dir.clone());
                let sysroot = PathBuf::from(dir.display(&request.toolchain.rustc));
                let library = PathBuf::from(dir.display(&request.toolchain.library_source));
                let on_disk = on_disk.clone();
                move || {
                    let project =
                        crate::rust_project(&plan, &outputs, &sysroot, &library, |path| {
                            std::fs::read_to_string(on_disk(path))
                        })?;
                    let mut json =
                        serde_json::to_string_pretty(&project).expect("a JSON value serializes");
                    json.push('\n');
                    Ok::<_, RustError>(json)
                }
            })
            .await
            .expect("building the project model doesn't panic");
            match json {
                Ok(json) => tokio::fs::write(path, json)
                    .await
                    .map_err(RustError::io(path)),
                Err(error) => Err(error),
            }
        }
        None => Ok(()),
    };
    // the plan reads each run's directives off disk, small files read one at a time; the caller's
    // environment is asked only whether a name is set, so a value that isn't UTF-8 is no error.
    let host_variables = tokio::task::spawn_blocking({
        let (plan, outputs, dir) = (plan.clone(), outputs.clone(), dir.clone());
        let on_disk = on_disk.clone();
        move || {
            plan.host_variables(
                &outputs,
                |path| on_disk(Path::new(&dir.display(path))),
                |name| std::env::var_os(name).is_some(),
            )
        }
    })
    .await
    .expect("naming the caller's variables doesn't panic");
    let installing: Vec<(PathBuf, PathBuf)> = plan
        .executables()
        .filter_map(|executable| {
            let staged = pending.get(&outputs[executable.unit])?;
            let at = bin_dir(plan.root())
                .join(executable.package)
                .join(executable.file);
            Some((staged.join(executable.file), at))
        })
        .collect();
    let bin = bin_dir(plan.root());
    let (installed, mut warnings) =
        tokio::task::spawn_blocking(move || install_all(&bin, &installing))
            .await
            .expect("installing executables doesn't panic");
    let executables = plan
        .executables()
        .map(|executable| {
            let at = bin_dir(plan.root())
                .join(executable.package)
                .join(executable.file);
            let path = if installed.contains(&at) {
                at
            } else {
                Path::new(&dir.display(&outputs[executable.unit])).join(executable.file)
            };
            Built {
                test: executable.test,
                package: executable.package.to_owned(),
                target: executable.target.to_owned(),
                path,
                directory: executable.directory.to_owned(),
            }
        })
        .collect();
    // the build's hold keeps everything a pending path refers to until the worktree's owner
    // holds it too, which it says before the hold is let go.
    if !built.pending.is_empty() {
        let handing = Handing {
            root: plan.root(),
            store: &store,
            database: &database,
            generations: &rooting.generations,
        };
        warnings.extend(hand_to_owner(&request, handing, trace).await?);
    } else if set_aside_in(plan.root())
        .iter()
        .any(|parent| shikumi_engine::has_set_aside(parent))
    {
        // an owner removes what builds set aside once it's done; a build that started none
        // starts one that only removes.
        let owner = request.owner.as_deref();
        let remover = start_remover(owner, &request.socket, plan.root(), &rooting.generations);
        warnings.extend(remover.await);
    }
    projected?;
    warnings.splice(0..0, built.warnings.iter().cloned());
    let printed = built
        .printed
        .iter()
        .map(|(unit, text)| (plan.units()[*unit].name.clone(), text.clone()))
        .collect();
    let units = plan.units().len();
    let mut spent = std::mem::take(&mut built.spent);
    spent.keep(plan);
    Ok(Report {
        pending: built.pending.len(),
        printed,
        seeding,
        warnings,
        unwatched: built.unwatched,
        host_variables,
        seeds: built.seeds,
        reused: built.reused,
        fallback,
        executor: engine.executor(),
        planning: planned,
        units,
        spent,
        ran,
        source_bytes: built.source_bytes,
        output_bytes,
        generation,
        executables,
    })
}

/// where a worktree's executables whose outputs were handed over are, by package: each a link to
/// its staged copy, which the build replaces by rename, so a program running from here keeps the
/// file it started from.
pub(crate) fn bin_dir(root: &Path) -> PathBuf {
    root.join(".shikumi").join("bin")
}

/// where `path` is on disk: under a pending output's staged copy for a path in that output, and
/// at itself otherwise.
fn staged(dir: &StoreDir, pending: &BTreeMap<StorePath, PathBuf>, path: &Path) -> PathBuf {
    let Ok(inside) = path.strip_prefix(dir.as_str()) else {
        return path.to_owned();
    };
    let mut parts = inside.components();
    let Some(base) = parts.next().and_then(|base| base.as_os_str().to_str()) else {
        return path.to_owned();
    };
    match StorePath::from_base_name(base)
        .ok()
        .and_then(|output| pending.get(&output))
    {
        Some(copy) => copy.join(parts.as_path()),
        None => path.to_owned(),
    }
}

/// puts each executable of `installing` at its place under the worktree's `bin`, and removes
/// whatever an earlier build left there that this one didn't put, so it holds this build's
/// pending executables only, each a link to bytes the store has once the owner has added them.
/// it gives the places it filled, and what went wrong, which leaves an executable at its store
/// path and fails nothing.
fn install_all(bin: &Path, installing: &[(PathBuf, PathBuf)]) -> (BTreeSet<PathBuf>, Vec<String>) {
    let (mut installed, mut warnings) = (BTreeSet::new(), Vec::new());
    for (staged, at) in installing {
        match install(staged, at) {
            Ok(()) => {
                installed.insert(at.clone());
            }
            Err(error) => warnings.push(format!(
                "{} isn't at {}, only in the store once it's added: {error}",
                staged.display(),
                at.display()
            )),
        }
    }
    if let Err(error) = prune(bin, &installed) {
        warnings.push(format!(
            "removing earlier builds' executables from {}: {error}",
            bin.display()
        ));
    }
    (installed, warnings)
}

/// removes everything under `bin` that isn't one of `kept`, and every package directory left
/// empty.
fn prune(bin: &Path, kept: &BTreeSet<PathBuf>) -> std::io::Result<()> {
    let packages = match std::fs::read_dir(bin) {
        Ok(packages) => packages,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for package in packages {
        let package = package?;
        if !package.file_type()?.is_dir() {
            std::fs::remove_file(package.path())?;
            continue;
        }
        let package = package.path();
        let mut left = false;
        for file in std::fs::read_dir(&package)? {
            let file = file?.path();
            if kept.contains(&file) {
                left = true;
            } else {
                std::fs::remove_file(&file)?;
            }
        }
        if !left {
            std::fs::remove_dir(&package)?;
        }
    }
    Ok(())
}

/// puts the executable `staged` at `at`: a hard link made under a temporary name beside it, or a
/// copy where the two are on different filesystems, renamed over whatever an earlier build left
/// there, never written in place. the link keeps the bytes once the owner has added the output and
/// removed its staged copy.
fn install(staged: &Path, at: &Path) -> std::io::Result<()> {
    let dir = at
        .parent()
        .expect("an executable's place is in its package's directory");
    std::fs::create_dir_all(dir)?;
    let temporary = dir.join(format!(".install-{}", std::process::id()));
    match std::fs::remove_file(&temporary) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    match std::fs::hard_link(staged, &temporary) {
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            std::fs::copy(staged, &temporary).map(drop)?
        }
        linked => linked?,
    }
    std::fs::rename(&temporary, at)
}

/// what a build hands its worktree's ingest owner, beside its request.
struct Handing<'a> {
    root: &'a Path,
    store: &'a Arc<WorkerStore>,
    database: &'a Database,
    generations: &'a Generations,
}

/// hands the worktree's ingest owner what the build left pending: starts `shikumi ingest` for the
/// worktree and waits for it to say it holds what those paths need, so the build's own hold can go
/// then. where it can't start, or ends without saying so, the build does the owner's work itself
/// and waits for it, which keeps the same promise, slower.
async fn hand_to_owner(
    request: &Request,
    handing: Handing<'_>,
    trace: &Arc<Trace>,
) -> Result<Option<String>, RustError> {
    if let Some(program) = &request.owner {
        let args = crate::cli::IngestArgs {
            worktree: handing.root.to_owned(),
            socket: request.socket.clone(),
            trace: request
                .trace
                .as_deref()
                .map(|trace| OwnerTrace::Started.of(trace)),
            wait: false,
            set_aside_only: false,
        };
        let log = handing.generations.dir().join(OWNER_LOG);
        if start_owner(program.clone(), args, log, HELD_WAIT)
            .await
            .is_ok()
        {
            return Ok(None);
        }
    }
    let state = StateDir::for_user().map_err(RustError::State)?;
    let pending = shikumi_state::memory::every_work(&state)
        .into_iter()
        .map(|work| work.pending)
        .collect();
    let owner = shikumi_engine::Owner::hold(
        handing.store.clone(),
        handing.database.clone(),
        StoreDir::default(),
        handing.generations.dir(),
        pending,
    )
    .await
    .map_err(RustError::Engine)?;
    let mut chain = Chain::start();
    let running = owner
        .run(trace, &mut chain)
        .await
        .map_err(RustError::Engine)?
        .into_running();
    let removed = remove_here(handing.root).await;
    drop(running);
    Ok(removed)
}

/// starts `shikumi ingest --set-aside-only` for the worktree at `root`, which removes what builds
/// set aside, and goes on without waiting for it. it's started in a process group of
/// its own, which the terminal's Ctrl-C doesn't reach, and without a hook between fork and exec,
/// so it's spawned rather than forked from a build holding its plan. where it can't start, the
/// build removes them itself.
async fn start_remover(
    owner: Option<&Path>,
    socket: &Path,
    root: &Path,
    generations: &Generations,
) -> Option<String> {
    let Some(program) = owner else {
        return remove_here(root).await;
    };
    let args = crate::cli::IngestArgs {
        worktree: root.to_owned(),
        socket: socket.to_owned(),
        trace: None,
        wait: false,
        set_aside_only: true,
    };
    // the remover holds the worktree's running lock from before the build returns: the build
    // takes the share and hands the open lock to the child as its stdin, so a wait for the owners
    // can't slip in before the child would have taken it itself.
    let running = match shikumi_engine::running(generations).await {
        Ok(running) => running.into_file(),
        Err(_) => return remove_here(root).await,
    };
    let opened = generations.dir().join(OWNER_LOG);
    let started = match tokio::task::spawn_blocking(move || open_log(&opened))
        .await
        .expect("opening the owner's log doesn't panic")
    {
        // the child goes on alone; the runtime reaps it once it ends, or init does once the build
        // has exited.
        Ok(log) => tokio::process::Command::new(program)
            .arg(crate::cli::INGEST)
            .args(args.args())
            .stdin(running)
            .stdout(std::process::Stdio::null())
            .stderr(log)
            .process_group(0)
            .spawn()
            .map(drop),
        Err(error) => Err(error),
    };
    match started {
        Ok(()) => None,
        Err(_) => remove_here(root).await,
    }
}

/// removes what builds of the worktree at `root` set aside, in this process: what a build that
/// can't hand it to an owner does. what it couldn't remove waits for the next remover, and comes
/// back as a warning.
async fn remove_here(root: &Path) -> Option<String> {
    let parents = set_aside_in(root);
    tokio::task::spawn_blocking(move || {
        let failed: Vec<String> = parents
            .iter()
            .filter_map(|parent| {
                shikumi_engine::remove_set_aside(parent).err().map(|error| {
                    format!(
                        "removing what was set aside in {}: {error}",
                        parent.display()
                    )
                })
            })
            .collect();
        (!failed.is_empty()).then(|| failed.join("; "))
    })
    .await
    .expect("removing what was set aside doesn't panic")
}

/// every directory a build of the worktree at `root` sets trees aside in for a remover: its
/// sessions directory, where a keep sets aside the slot it replaces, and each engine work
/// directory under the user's state, on disk and in memory, where a build that returned sets its
/// run directories aside.
pub(crate) fn set_aside_in(root: &Path) -> Vec<PathBuf> {
    let mut parents = vec![sessions_dir(root)];
    if let Ok(state) = StateDir::for_user() {
        parents.extend(
            shikumi_state::memory::every_work(&state)
                .into_iter()
                .map(|work| work.engine),
        );
    }
    parents
}

/// places a build of the worktree whose sessions directory is `sessions`, under `state`, holding
/// the user's build lock `building` where there's a memory root.
async fn place(
    building: Option<(shikumi_state::memory::Root, shikumi_state::memory::Building)>,
    state: StateDir,
    sessions: PathBuf,
) -> Result<shikumi_state::memory::Placed, RustError> {
    let at = sessions.clone();
    tokio::task::spawn_blocking(move || {
        let (root, building) = building.unzip();
        shikumi_state::memory::place(root.as_ref().zip(building), &state, &sessions)
    })
    .await
    .expect("placing a build doesn't panic")
    .map_err(|source| RustError::State(shikumi_state::StateError::Io { path: at, source }))
}

/// one of a build's work directories, `which`, where it starts and on disk beside it.
fn work_place(
    work: &shikumi_state::memory::Work,
    which: impl Fn(&shikumi_state::memory::Dirs) -> &PathBuf,
) -> shikumi_engine::WorkPlace {
    shikumi_engine::WorkPlace {
        dir: which(work.dirs()).clone(),
        disk: work.disk().map(|disk| which(disk).clone()),
    }
}

/// where a build's work was, and why, for its trace: where its worktree's sessions are, and
/// whether the memory filesystem filled during it.
fn memory_of(work: &shikumi_state::memory::Work, filled: bool) -> shikumi_trace::Memory {
    use shikumi_state::memory::{Left, Work};
    use shikumi_trace::Memory;
    match work {
        Work::InMemory { .. } if filled => Memory::Filled,
        Work::InMemory { .. } => Memory::Used,
        Work::OnDisk(_, Left::Short) => Memory::Short,
        Work::OnDisk(_, Left::Bound) => Memory::Bound,
        Work::NoRoot(_) => Memory::NoFilesystem,
    }
}

/// where spawned owners write what they say, in the worktree's roots, appended, so an owner still
/// writing keeps its lines.
const OWNER_LOG: &str = "ingest.log";

/// past this, the log starts again, its last lines kept beside it as `ingest.log.1`.
const OWNER_LOG_BYTES: u64 = 1 << 20;

/// how long a build waits for its owner to say it holds what it was handed: it holds the paths
/// pending rows refer to, which a daemon answers in one query, so an owner that hasn't said it by
/// then is stuck, and the build does its work instead.
const HELD_WAIT: Duration = Duration::from_secs(120);

/// the run a trace of an ingest owner's work comes from, which names it beside the build's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerTrace {
    /// the owner a build started, `.ingest` after the build's trace.
    Started,
    /// a wait for the owner, which does its work if none is at it, `.wait` after the build's.
    Waited,
}

impl OwnerTrace {
    /// the trace beside the build's trace `trace`.
    pub fn of(self, trace: &Path) -> PathBuf {
        let mut name = trace.as_os_str().to_owned();
        name.push(match self {
            Self::Started => ".ingest",
            Self::Waited => ".wait",
        });
        PathBuf::from(name)
    }
}

/// starts the owner in a session of its own, so the terminal's Ctrl-C to the build doesn't reach
/// it, and waits up to `wait` for its first line, which says it holds what it needs. its other
/// output goes to `log`. an owner that fails to say it, or doesn't in time, is killed, so it can't
/// add beside the build that then does its work.
async fn start_owner(
    program: PathBuf,
    args: crate::cli::IngestArgs,
    log: PathBuf,
    wait: Duration,
) -> std::io::Result<()> {
    use tokio::io::AsyncBufReadExt;
    let opened = log.clone();
    let log = tokio::task::spawn_blocking(move || open_log(&opened))
        .await
        .expect("opening the owner's log doesn't panic")?;
    let mut command = tokio::process::Command::new(&program);
    command
        .arg(crate::cli::INGEST)
        .args(args.args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(log);
    let session = || {
        // SAFETY: setsid takes nothing and only changes the calling process's session.
        if unsafe { libc::setsid() } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the hook runs in the child between fork and exec and calls only setsid, which is
    // async-signal-safe.
    unsafe { command.pre_exec(session) };
    let mut child = command.spawn()?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut line = String::new();
    let said =
        tokio::time::timeout(wait, tokio::io::BufReader::new(stdout).read_line(&mut line)).await;
    if matches!(said, Ok(Ok(_))) && line.trim_end() == crate::cli::HELD {
        // the owner goes on alone; nothing waits for it here.
        return Ok(());
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    Err(std::io::Error::other(match said {
        Err(_) => "the worktree's ingest owner didn't say it held what the build left it in time",
        Ok(_) => "the worktree's ingest owner ended before it held what the build left it",
    }))
}

/// the owner's log, opened to append, started again once it's past [`OWNER_LOG_BYTES`].
fn open_log(log: &Path) -> std::io::Result<std::fs::File> {
    if std::fs::metadata(log).is_ok_and(|log| log.len() > OWNER_LOG_BYTES) {
        let mut kept = log.as_os_str().to_owned();
        kept.push(".1");
        std::fs::rename(log, kept)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a program running from its stable place in the worktree goes on running when the next
    // build puts a new one there: the new file is linked in beside it and renamed over it, never
    // written in place, which a running program's file refuses.
    #[test]
    fn replacing_a_running_executable_doesn_t_disturb_it() {
        let directory = tempfile::tempdir().unwrap();
        let staged = |build: &str, from: &Path| {
            let at = directory.path().join(build).join("sleep");
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::copy(from, &at).unwrap();
            // owner-writable, as an output its owner was given back is.
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
            std::fs::set_permissions(&at, mode).unwrap();
            at
        };
        let first = staged("first", &shikumi_testing::busybox());
        let second_bytes = directory.path().join("second-bytes");
        std::fs::write(&second_bytes, "#!/bin/sh\nexit 0\n").unwrap();
        let second = staged("second", &second_bytes);
        let at = bin_dir(directory.path()).join("package").join("sleep");
        install(&first, &at).unwrap();
        let mut running = std::process::Command::new(&at).arg("2").spawn().unwrap();
        install(&second, &at)
            .unwrap_or_else(|error| panic!("the next build couldn't replace it: {error}"));
        let ended = running.wait().unwrap();
        assert!(
            ended.success(),
            "the running program was disturbed: {ended}"
        );
        assert_eq!(std::fs::read(&at).unwrap(), std::fs::read(&second).unwrap());
    }

    // a build that fails part way has added what it added: its trace says so, so whoever ran it
    // can delete those paths, and the caller still sees the build's own error.
    #[test]
    fn a_failed_build_still_writes_a_trace_naming_what_it_added() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trace.jsonl");
        let trace = Arc::new(Trace::start());
        trace.added(["/nix/store/00000000000000000000000000000000-a".to_owned()]);
        let failed = RustError::Tool {
            tool: "rustc".to_owned(),
            detail: "refused".to_owned(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let built = runtime.block_on(traced::<()>(&trace, Some(&path), Err(failed)));
        assert!(
            matches!(&built, Err(RustError::Tool { detail, .. }) if detail == "refused"),
            "{built:?}"
        );
        let lines = shikumi_trace::read(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let ended = shikumi_trace::Line::Failed(shikumi_trace::FailedLine {
            added: vec!["/nix/store/00000000000000000000000000000000-a".to_owned()],
        });
        assert_eq!(lines.last(), Some(&ended));
    }

    /// an owner program for a test: a script `script` run by busybox's shell, whatever arguments
    /// it's given.
    fn owner_program(directory: &Path, script: &str) -> PathBuf {
        let program = directory.join("owner");
        let busybox = shikumi_testing::busybox();
        std::fs::write(&program, format!("#!{} sh\n{script}\n", busybox.display())).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, mode).unwrap();
        program
    }

    fn ingest_args(directory: &Path) -> crate::cli::IngestArgs {
        crate::cli::IngestArgs {
            worktree: directory.to_owned(),
            socket: directory.join("socket"),
            trace: None,
            wait: false,
            set_aside_only: false,
        }
    }

    // a remover a build starts holds the worktree's running lock from before the build returns
    // until it has removed what was set aside, so a wait for the worktree's owners, such as the
    // benchmark's between builds, waits it out rather than slipping in before it takes the lock.
    #[test]
    fn a_wait_for_the_owners_waits_out_a_remover_the_build_started() {
        let directory = tempfile::tempdir().unwrap();
        let remover = owner_program(directory.path(), "exec sleep 2");
        let generations = Generations::for_worktree(directory.path(), NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let warned = start_remover(
                Some(&remover),
                &directory.path().join("socket"),
                directory.path(),
                &generations,
            )
            .await;
            assert_eq!(warned, None);
            let waited = tokio::time::timeout(
                Duration::from_millis(500),
                shikumi_engine::wait_for_owner(&generations),
            )
            .await;
            assert!(
                waited.is_err(),
                "a wait for the owners returned while the remover the build started ran"
            );
            tokio::time::timeout(
                Duration::from_secs(10),
                shikumi_engine::wait_for_owner(&generations),
            )
            .await
            .expect("the wait ends once the remover does")
            .unwrap();
        });
    }

    // an owner that never says it holds what it was handed is killed once the build stops
    // waiting, so it can't add beside the build that then does its work; one that says it goes on
    // alone; and each appends to the log, after what an earlier owner wrote there.
    #[test]
    fn an_owner_that_doesn_t_say_it_holds_in_time_is_ended() {
        let directory = tempfile::tempdir().unwrap();
        let pid = directory.path().join("pid");
        let log = directory.path().join("ingest.log");
        std::fs::write(&log, "earlier\n").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let stuck = owner_program(
            directory.path(),
            &format!("echo stuck >&2; echo $$ > {}; exec sleep 30", pid.display()),
        );
        let started = runtime.block_on(start_owner(
            stuck,
            ingest_args(directory.path()),
            log.clone(),
            Duration::from_millis(500),
        ));
        assert!(
            started.is_err(),
            "an owner that said nothing was taken as holding"
        );
        let pid: i32 = std::fs::read_to_string(&pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !Path::new(&format!("/proc/{pid}")).exists(),
            "the owner that didn't say it held outlived the wait"
        );
        let held = owner_program(directory.path(), "echo held; echo later >&2");
        let started = runtime.block_on(start_owner(
            held,
            ingest_args(directory.path()),
            log.clone(),
            Duration::from_secs(30),
        ));
        assert!(started.is_ok(), "{started:?}");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !std::fs::read_to_string(&log).unwrap().contains("later")
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "earlier\nstuck\nlater\n"
        );
    }

    // an executable that can't be put in the worktree stays at its store path and fails nothing,
    // since the build's outputs are handed over whatever happens here; and the worktree's place
    // for them keeps this build's only, earlier ones' removed.
    #[test]
    fn installing_keeps_this_build_s_executables_and_a_failure_fails_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let bin = bin_dir(directory.path());
        let staged = directory.path().join("staged");
        std::fs::write(&staged, "new").unwrap();
        let old = bin.join("gone").join("old");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "old").unwrap();
        let kept = bin.join("package").join("tool");
        // a file where the package's directory goes, so its install fails.
        std::fs::write(bin.join("blocked"), "").unwrap();
        let blocked = bin.join("blocked").join("tool");
        let (installed, warnings) = install_all(
            &bin,
            &[(staged.clone(), kept.clone()), (staged, blocked.clone())],
        );
        assert_eq!(installed, BTreeSet::from([kept.clone()]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&blocked.display().to_string()));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "new");
        assert!(!old.exists() && !old.parent().unwrap().exists());
        assert!(!bin.join("blocked").exists());
    }
}
