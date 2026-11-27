//! a workspace built from start to finish, which `shikumi build` runs: planned, then built by the
//! engine, which roots the outputs in the workspace's next root generation before the build's
//! hold goes, or hands them to the worktree's ingest owner with what keeps them until it roots
//! them, so nothing the build made is collectable in between. what the command does while it
//! connects, when it connects at all, how it hands its last adds to the worktree's ingest owner,
//! and where its work is placed are in docs/explanation/architecture.md, under Language backends,
//! Execution and The memory root.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Fallback, Plan, RootedBy, Rooting};
use shikumi_outputs::{Generation, Generations};
use shikumi_state::{Database, StateDir};
use shikumi_trace::{BuildLine, Chain, Outcome, Release, Resource, Step, Trace};
use shikumi_transport::{Endpoint, StoreTransport, WorkerStore};

use crate::{Executable, HostVariable, Planned, RustError, RustPlan, Selection, Toolchain};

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
    /// the generation that roots the build's outputs; none for a build that handed paths over to
    /// an owner it started, which writes the generation once they're in the store.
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
    /// how many work products the sessions the build kept itself took from their seeds rather
    /// than made again.
    pub reused: usize,
    /// how many runs' sessions the build handed the worktree's owner to keep. the owner counts
    /// what they reused, in its log and its trace.
    pub owner_keeps: usize,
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
    // the runtime's park and unpark hooks record into this trace while the build runs, and the
    // build's wakes are marked with where they're fired, for the unparks they end.
    let waking = trace.waking();
    let path = request.trace.clone();
    let built = trace.watched(build_traced(request, &trace)).await;
    let written = traced(&trace, path.as_deref(), built).await;
    drop(waking);
    written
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
    let path = path.to_owned();
    shikumi_parallel::blocking(move || std::fs::write(&path, lines).map_err(RustError::io(&path)))
        .await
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
    // the store's connections open from the build's start, beside its planning, and whichever
    // step asks the store first waits only for what's left of them. a build that never asks
    // drops them when it ends, without waiting.
    let _opening = Opening::start(store.clone(), trace.clone());
    let asking = crate::Asking {
        manifest: &request.manifest,
        selection: request.selection,
        choice: request.choice,
    };
    let planning = crate::make(&dir, &request.toolchain, &asking, &caller, trace);
    // the state database needs nothing the plan says, so it opens beside planning.
    let opening = async {
        let (opened, span) = trace
            .time_async(
                Step::State,
                None,
                &[Release::Start],
                shikumi_parallel::start_blocking(|| {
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
    let (made, ((state, database), opened)) = tokio::try_join!(planning, opening)?;
    let crate::Made {
        plan,
        planned,
        span,
    } = made;
    let plan = Arc::new(plan);
    // the engine keeps the worktree's sessions, whose directory the plan's root names, so it's
    // made once the plan is, and once the state is open, which the join above waits for too.
    let mut made = Chain::after(span);
    made.wait_for(opened);
    // the user's build lock comes first, past a chunk of the memory root's upkeep if one holds
    // it, which is a wait of its own.
    let asked = trace.now();
    let building = shikumi_parallel::blocking(|| {
        shikumi_state::memory::Root::find()
            .map(|root| root.building().map(|building| (root, building)))
            .transpose()
    })
    .await
    .map_err(|source| {
        RustError::State(shikumi_state::StateError::Io {
            path: PathBuf::from(shikumi_state::memory::MOUNT),
            source,
        })
    })?;
    if building.is_some() {
        made.queued(Resource::MemoryUpkeep, asked, trace.now());
    }
    let sessions = sessions_dir(plan.root());
    let placing = async {
        let placed = place(building, state, sessions.clone(), trace.lock_waits()).await?;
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
    let returned = trace.now();
    let mut generation = built.rooted_by.written().cloned();
    let keeps = match std::mem::replace(&mut built.rooted_by, RootedBy::Nothing) {
        RootedBy::Owner { keeps } => Some(keeps),
        RootedBy::Nothing | RootedBy::Generation(_) => None,
    };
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
    let mut line = BuildLine {
        memory: Some(memory_of(&placed.work, built.filled)),
        source_bytes_sent: built.source_bytes,
        output_bytes_sent: output_bytes,
        // what the sessions the build keeps itself reused, known once it has handed the rest to
        // its owner or, where it can't, kept them here too. the owner's line counts its own.
        reused: None,
        // the trace fills it from what the engine recorded adding.
        added: Vec::new(),
        pending: shikumi_trace::Pending::of(built.pending.keys().map(|path| dir.display(path))),
    };
    trace.step(&mut built.chain, Step::Results, None, returned, trace.now());
    let root_printed = {
        let (store, dir, generations) = (&*store, &dir, &rooting.generations);
        move |printed: BTreeSet<StorePath>, mut chain: Chain| async move {
            let rooted = (&**trace, &mut chain);
            let rooted = shikumi_engine::root_printed(store, dir, generations, printed, rooted)
                .await
                .map_err(RustError::Engine);
            (rooted, chain)
        }
    };
    let back = hand_back(
        Made {
            plan: &plan,
            dir: &dir,
            outputs,
            pending: &built.pending,
            rust_project: request.rust_project.as_deref(),
            toolchain: &request.toolchain,
            keeps,
        },
        (trace, &mut built.chain),
        root_printed,
    )
    .await;
    let HandedBack {
        projected,
        host_variables,
        executables,
        mut warnings,
        owner,
        rooted,
    } = back;
    rooted?;
    let mut reused = built.reused;
    let mut owner_keeps = 0;
    if let Some(keeps) = owner {
        let handing = Handing {
            root: plan.root(),
            store: &store,
            database: &database,
            generations: &rooting.generations,
        };
        let count = keeps.len();
        // the build's hold keeps everything a pending path refers to until the worktree's owner
        // holds it too, which it does across the owner's exec, before the build lets it go.
        match hand_to_owner(&request, handing, (keeps, &built.hold), trace).await? {
            Owned::Started => owner_keeps = count,
            Owned::Here {
                warning,
                reused: kept,
                generation: written,
            } => {
                warnings.extend(warning);
                reused = reused.saturating_add(kept);
                generation = written;
            }
        }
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
    line.reused =
        (seeding == Seeding::Supported).then(|| u64::try_from(reused).unwrap_or(u64::MAX));
    trace.build(line);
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
        reused,
        owner_keeps,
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

/// what [`hand_back`] reads of a build the engine has returned.
struct Made<'a> {
    plan: &'a Arc<RustPlan>,
    dir: &'a StoreDir,
    outputs: Vec<StorePath>,
    pending: &'a BTreeMap<StorePath, PathBuf>,
    rust_project: Option<&'a Path>,
    toolchain: &'a Toolchain,
    /// the runs' keeps, for a build that hands its last adds to the worktree's owner.
    keeps: Option<Vec<shikumi_engine::HandedKeep>>,
}

/// what a build works out from what it made, between the engine's return and the hand-over to
/// the worktree's owner.
#[derive(Debug)]
struct HandedBack {
    projected: Result<(), RustError>,
    host_variables: Vec<HostVariable>,
    executables: Vec<Built>,
    warnings: Vec<String>,
    /// the runs' keeps, for the owner, once what the build printed is rooted until the owner's
    /// generation roots it.
    owner: Option<Vec<shikumi_engine::HandedKeep>>,
    /// how rooting what the build printed went, for a build with keeps for the owner.
    rooted: Result<(), RustError>,
}

/// the project model where `made` asks for one, the caller's variables its programs read, its
/// executables, installed where they can be, and, for a build with keeps for the owner, what it
/// printed rooted by `root_printed`. each step is a span on `chain`, the build's, the install
/// beside the others, and the work after them all is `results`.
async fn hand_back<R, Rooted>(
    made: Made<'_>,
    (trace, chain): (&Trace, &mut Chain),
    root_printed: R,
) -> HandedBack
where
    R: FnOnce(BTreeSet<StorePath>, Chain) -> Rooted,
    Rooted: Future<Output = (Result<(), RustError>, Chain)>,
{
    let Made {
        plan,
        dir,
        outputs,
        pending,
        rust_project,
        toolchain,
        keeps,
    } = made;
    // the steps that read what the build made read a pending output's staged copy, and none of
    // their failures returns before the pending paths are handed over, so nothing the build
    // recorded is left without an owner.
    let pending = Arc::new(pending.clone());
    let on_disk = {
        let (pending, dir) = (pending.clone(), dir.clone());
        move |path: &Path| staged(&dir, &pending, path)
    };
    let bin = bin_dir(plan.root());
    let places: Vec<(Executable<'_>, PathBuf)> = plan
        .executables()
        .map(|executable| {
            let at = bin.join(executable.package).join(executable.file);
            (executable, at)
        })
        .collect();
    // installing only links from the staged copies the engine left, which the steps beside it
    // only read, and writes only under `bin`, which nothing beside it reads, so it starts as soon
    // as the engine returns. what has to wait for it is the owner, which removes a staged copy
    // once it has added it, and its caller hands over only once this returns.
    let mut installed_on = chain.clone();
    let installing = async {
        let installing: Vec<(PathBuf, PathBuf)> = places
            .iter()
            .filter_map(|(executable, at)| {
                let staged = pending.get(&outputs[executable.unit])?;
                Some((staged.join(executable.file), at.clone()))
            })
            .collect();
        let installed = install_all(bin, installing, install_width());
        trace
            .time_step(&mut installed_on, Step::Install, None, installed)
            .await
    };
    let ending = async {
        let projected = match rust_project {
            Some(path) => {
                // the model reads what each build script run recorded, small files read one at a
                // time.
                let modelling = shikumi_parallel::blocking({
                    let (plan, outputs, dir) = (plan.clone(), outputs.clone(), dir.clone());
                    let sysroot = PathBuf::from(dir.display(&toolchain.rustc));
                    let library = PathBuf::from(dir.display(&toolchain.library_source));
                    let on_disk = on_disk.clone();
                    let path = path.to_owned();
                    move || {
                        let project =
                            crate::rust_project(&plan, &outputs, &sysroot, &library, |path| {
                                std::fs::read_to_string(on_disk(path))
                            })?;
                        let mut json = serde_json::to_string_pretty(&project)
                            .expect("a JSON value serializes");
                        json.push('\n');
                        std::fs::write(&path, json).map_err(RustError::io(&path))
                    }
                });
                trace
                    .time_step(chain, Step::ProjectModel, None, modelling)
                    .await
            }
            None => Ok(()),
        };
        // the plan reads each run's directives off disk, small files read one at a time; the
        // caller's environment is asked only whether a name is set, so a value that isn't UTF-8
        // is no error.
        let naming = shikumi_parallel::start_blocking({
            let (plan, outputs, dir) = (plan.clone(), outputs.clone(), dir.clone());
            let on_disk = on_disk.clone();
            move || {
                plan.host_variables(
                    &outputs,
                    |path| on_disk(Path::new(&dir.display(path))),
                    |name| std::env::var_os(name).is_some(),
                )
            }
        });
        let host_variables = trace
            .time_step(chain, Step::CallerVariables, None, naming)
            .await
            .expect("naming the caller's variables doesn't panic");
        let Some(keeps) = keeps else {
            return (projected, host_variables, None, Ok(()));
        };
        // what the build prints at a store path that's in the store: each executable whose output
        // isn't pending, and every output where the model names them. a pending executable is
        // printed at its place in the worktree, or, where installing it failed, at a store path
        // the owner's generation roots once it's added.
        let named_by_project = rust_project.is_some() && projected.is_ok();
        let printed = places
            .iter()
            .map(|(executable, _)| &outputs[executable.unit])
            .chain(outputs.iter().filter(|_| named_by_project))
            .filter(|output| !pending.contains_key(*output))
            .cloned()
            .collect();
        let (rooted, rooted_on) = root_printed(printed, chain.clone()).await;
        *chain = rooted_on;
        (projected, host_variables, Some(keeps), rooted)
    };
    let ((installed, warnings), (projected, host_variables, owner, rooted)) =
        tokio::join!(installing, ending);
    chain.join(&installed_on);
    let installed_at = trace.now();
    let executables = places
        .into_iter()
        .map(|(executable, at)| {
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
    trace.step(chain, Step::Results, None, installed_at, trace.now());
    HandedBack {
        projected,
        host_variables,
        executables,
        warnings,
        owner,
        rooted,
    }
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

/// puts each executable of `installing` at its place under the worktree's `bin`, `width` at once,
/// and removes whatever an earlier build left there that this one didn't put, so it holds this
/// build's pending executables only. it gives the places it filled, and what went wrong, its
/// warnings in `installing`'s order, which leaves an executable at its store path and fails
/// nothing.
async fn install_all(
    bin: PathBuf,
    installing: Vec<(PathBuf, PathBuf)>,
    width: NonZeroUsize,
) -> (BTreeSet<PathBuf>, Vec<String>) {
    // each package's directory is made once, before its executables go in side by side: made by
    // each copy, every one's mkdir takes the parent directory's lock before it finds the directory
    // there, and the copies queue on that lock.
    let dirs: BTreeSet<PathBuf> = installing
        .iter()
        .map(|(_, at)| package_dir(at).to_owned())
        .collect();
    let unmade: Arc<BTreeMap<PathBuf, String>> = Arc::new(
        shikumi_parallel::blocking(move || {
            dirs.into_iter()
                .filter_map(|dir| {
                    let error = std::fs::create_dir_all(&dir).err()?;
                    Some((dir, error.to_string()))
                })
                .collect()
        })
        .await,
    );
    let placed = shikumi_parallel::batch::side_by_side(installing, width, move |(staged, at)| {
        let placed = match unmade.get(package_dir(&at)) {
            Some(error) => Err(format!("making its directory: {error}")),
            None => install(&staged, &at).map_err(|error| error.to_string()),
        };
        placed.map(|()| at.clone()).map_err(|error| {
            format!(
                "{} isn't at {}, only in the store once it's added: {error}",
                staged.display(),
                at.display()
            )
        })
    })
    .await;
    let (mut installed, mut warnings) = (BTreeSet::new(), Vec::new());
    for placed in placed {
        match placed {
            Ok(at) => {
                installed.insert(at);
            }
            Err(warning) => warnings.push(warning),
        }
    }
    let (pruned, installed) = shikumi_parallel::blocking(move || {
        let pruned = prune(&bin, &installed).map_err(|error| {
            format!(
                "removing earlier builds' executables from {}: {error}",
                bin.display()
            )
        });
        (pruned, installed)
    })
    .await;
    warnings.extend(pruned.err());
    (installed, warnings)
}

/// how many executables go in at once: the process's limit on its cores, `--cores`. a build whose
/// work is in the memory root copies every executable, the kernel's work, each waiting on nothing
/// of the others'.
fn install_width() -> NonZeroUsize {
    NonZeroUsize::new(shikumi_parallel::threads()).unwrap_or(NonZeroUsize::MIN)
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
/// there, never written in place, in its package's directory, which [`install_all`] has made. the
/// link keeps the bytes once the owner has added the output and removed its staged copy.
fn install(staged: &Path, at: &Path) -> std::io::Result<()> {
    let dir = package_dir(at);
    let file = at
        .file_name()
        .expect("an executable's place names its file")
        .to_string_lossy();
    // it names its executable, since a package's executables are installed side by side.
    let temporary = dir.join(format!(".install-{}-{file}", std::process::id()));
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

/// the directory an executable's place is in, its package's.
fn package_dir(at: &Path) -> &Path {
    at.parent()
        .expect("an executable's place is in its package's directory")
}

/// what a build hands its worktree's ingest owner, beside its request.
struct Handing<'a> {
    root: &'a Path,
    store: &'a Arc<WorkerStore>,
    database: &'a Database,
    generations: &'a Generations,
}

/// hands the worktree's ingest owner what the build left it, the paths it left pending and its
/// runs' keeps, and returns without waiting for it: starts `shikumi ingest` for the worktree
/// detached, handing it across its exec everything the build holds for it, so nothing the build
/// held is let go before the owner holds it. where it can't hand all of that over, as over
/// `ssh-ng`, whose connections aren't sockets to hand on, or can't start it, the build does the
/// owner's work itself and waits for it, which keeps the same promise, slower.
async fn hand_to_owner(
    request: &Request,
    handing: Handing<'_>,
    (keeps, hold): (
        Vec<shikumi_engine::HandedKeep>,
        &shikumi_transport::WorkerHold,
    ),
    trace: &Arc<Trace>,
) -> Result<Owned, RustError> {
    let mut unstarted = None;
    if let Some(program) = &request.owner
        && let Some(Ok(sockets)) = hold.sockets()
    {
        let args = crate::cli::IngestArgs {
            worktree: handing.root.to_owned(),
            socket: request.socket.clone(),
            trace: request
                .trace
                .as_deref()
                .map(|trace| OwnerTrace::Started.of(trace)),
            wait: false,
            set_aside_only: false,
            keeps: None,
            hold_sockets: Vec::new(),
        };
        let log = owner_log(handing.generations.dir());
        let started = match shikumi_engine::running(handing.generations).await {
            Ok(running) => {
                let handed = Handed {
                    running: running.into_file(),
                    keeps: &keeps,
                    sockets,
                };
                start_owner(program, args, log, handed).await
            }
            Err(error) => Err(std::io::Error::other(error.to_string())),
        };
        match started {
            // the owner holds each key's lock and each connection through its own copies now.
            Ok(()) => return Ok(Owned::Started),
            // the build waits out the owner's work in its stead, which the person sees as a build
            // that takes longer, so it says why.
            Err(error) => {
                unstarted = Some(format!(
                    "the worktree's owner couldn't start, so the build added what it made itself: \
                     {error}"
                ));
            }
        }
    }
    let state = StateDir::for_user().map_err(RustError::State)?;
    let pending = shikumi_state::memory::every_work(&state)
        .into_iter()
        .map(|work| work.pending)
        .collect();
    let mut owner = shikumi_engine::Owner::hold(
        handing.store.clone(),
        handing.database.clone(),
        StoreDir::default(),
        handing.generations.dir(),
        pending,
    )
    .await
    .map_err(RustError::Engine)?;
    let kept = owner.keep_runs(keeps, trace).await;
    let mut chain = Chain::start();
    let ingested = owner
        .run(trace, &mut chain)
        .await
        .map_err(RustError::Engine)?;
    let generation = ingested.generation.clone();
    let running = ingested.into_running();
    let removed = remove_here(handing.root).await;
    drop(running);
    let mut warnings: Vec<String> = unstarted.into_iter().collect();
    warnings.extend(kept.warnings);
    warnings.extend(removed);
    Ok(Owned::Here {
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
        reused: usize::try_from(kept.reused).unwrap_or(usize::MAX),
        generation,
    })
}

/// what handing the owner what the build left came to.
enum Owned {
    /// the owner started, and does its work after the build returns.
    Started,
    /// the build did the owner's work itself: what went wrong, the work products the sessions it
    /// kept for its runs reused, and the generation it wrote.
    Here {
        warning: Option<String>,
        reused: usize,
        generation: Option<Generation>,
    },
}

/// what a build hands the owner it starts across its exec: the worktree's running lock, which
/// becomes its stdin, each run's keep with its key's lock, and the connections that hold the
/// build's temporary roots.
struct Handed<'a> {
    running: std::fs::File,
    keeps: &'a [shikumi_engine::HandedKeep],
    sockets: Vec<std::os::fd::OwnedFd>,
}

/// starts the owner in a session of its own, so the terminal's Ctrl-C to the build doesn't reach
/// it, with its output going to `log`, and goes on without waiting for it. `handed` reaches it
/// at the descriptors it has here, which its arguments name, the keeps' locks through the file of
/// keeps its arguments name: the child clears close-on-exec on
/// exactly those and moves none, so nothing std opened to spawn it, such as the pipe a failed
/// exec is reported on, is ever overwritten.
async fn start_owner(
    program: &Path,
    mut args: crate::cli::IngestArgs,
    log: PathBuf,
    handed: Handed<'_>,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let Handed {
        running,
        keeps,
        sockets,
    } = handed;
    let keeps_file = match keeps {
        [] => None,
        keeps => {
            let values: Vec<_> = keeps
                .iter()
                .flat_map(shikumi_engine::HandedKeep::args)
                .collect();
            Some(shikumi_parallel::blocking(move || crate::cli::keeps_file(&values)).await?)
        }
    };
    let inherited: Vec<std::os::fd::RawFd> = keeps
        .iter()
        .map(|keep| keep.lock().as_raw_fd())
        .chain(keeps_file.iter().map(AsRawFd::as_raw_fd))
        .chain(sockets.iter().map(AsRawFd::as_raw_fd))
        .collect();
    // the child's standard streams are put in place before the hook runs, over anything there.
    if inherited.iter().any(|&fd| fd <= libc::STDERR_FILENO) {
        return Err(std::io::Error::other(
            "a descriptor to hand the owner is one of its standard streams",
        ));
    }
    args.keeps = keeps_file.as_ref().map(AsRawFd::as_raw_fd);
    args.hold_sockets = sockets.iter().map(AsRawFd::as_raw_fd).collect();
    let opened = log.clone();
    let log = shikumi_parallel::blocking(move || open_log(&opened)).await?;
    let mut command = tokio::process::Command::from(shikumi_descriptors::setting_its_own_limit(
        program,
        shikumi_descriptors::SetsItsOwnLimit::Ingest,
    ));
    command
        .arg(crate::cli::INGEST)
        .args(args.args())
        .stdin(running)
        .stdout(log.try_clone()?)
        .stderr(log);
    let inherit = move || {
        // SAFETY: setsid takes nothing and only changes the calling process's session.
        if unsafe { libc::setsid() } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        for &fd in &inherited {
            // SAFETY: F_GETFD only reads the flags of `fd`, which the build keeps open.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            // SAFETY: F_SETFD only changes the flags of the child's own `fd`.
            if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    };
    // SAFETY: the hook runs in the child between fork and exec and calls only setsid and fcntl,
    // which are async-signal-safe, over a vector made before the fork.
    unsafe { command.pre_exec(inherit) };
    command.spawn().map(drop)
}

/// starts `shikumi ingest --set-aside-only` for the worktree at `root`, which removes what builds
/// set aside, and goes on without waiting for it. it's started in a process group of its own,
/// which the terminal's Ctrl-C doesn't reach, and with no hook between fork and exec, since it
/// makes its own room for descriptors, so it's spawned rather than forked from a build holding
/// its plan. where it can't start, the build removes them itself.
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
        keeps: None,
        hold_sockets: Vec::new(),
    };
    // the remover holds the worktree's running lock from before the build returns: the build
    // takes the share and hands the open lock to the child as its stdin, so a wait for the owners
    // can't slip in before the child would have taken it itself.
    let running = match shikumi_engine::running(generations).await {
        Ok(running) => running.into_file(),
        Err(_) => return remove_here(root).await,
    };
    let opened = owner_log(generations.dir());
    let started = match shikumi_parallel::blocking(move || open_log(&opened)).await {
        // the child goes on alone; the runtime reaps it once it ends, or init does once the build
        // has exited.
        Ok(log) => tokio::process::Command::from(shikumi_descriptors::setting_its_own_limit(
            program,
            shikumi_descriptors::SetsItsOwnLimit::Ingest,
        ))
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
    shikumi_parallel::blocking(move || {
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
/// the user's build lock `building` where there's a memory root, a wait for the root's own lock
/// recorded in `waits`.
async fn place(
    building: Option<(shikumi_state::memory::Root, shikumi_state::memory::Building)>,
    state: StateDir,
    sessions: PathBuf,
    waits: &shikumi_trace::LockWaits,
) -> Result<shikumi_state::memory::Placed, RustError> {
    let (at, on_wait) = (sessions.clone(), waits.on_wait());
    shikumi_parallel::blocking(move || {
        let (root, building) = building.unzip();
        shikumi_state::memory::place(root.as_ref().zip(building), &state, &sessions, on_wait)
    })
    .await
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

/// the log the worktree's owners write to, beside the generations in `generations`.
pub fn owner_log(generations: &Path) -> PathBuf {
    generations.join(OWNER_LOG)
}

/// past this, the log starts again, its last lines kept beside it as `ingest.log.1`.
const OWNER_LOG_BYTES: u64 = 1 << 20;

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

/// the store's connections, opening from a build's start in a task the build owns, timed as the
/// connect step from that start. the store keeps one open for every caller, so a step that asks
/// the store waits on this one rather than opening again. dropping it ends the task where it is:
/// a greet still unanswered is cut off and its connection closed.
struct Opening(tokio::task::JoinHandle<()>);

impl Opening {
    fn start<S: StoreTransport + Send + Sync + 'static>(store: Arc<S>, trace: Arc<Trace>) -> Self {
        Self(tokio::spawn(async move {
            // an open that fails here is met again, and said, by the step that asks the store.
            let _ = trace
                .time_step(&mut Chain::start(), Step::Connect, None, store.open())
                .await;
        }))
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// a daemon socket under `directory` that takes every connection and never answers its greet,
    /// and the count of the connections it took that their client has since closed.
    fn silent_daemon(
        directory: &Path,
    ) -> (
        PathBuf,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::io::Read as _;
        use std::sync::atomic::Ordering;
        let path = directory.join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let (taken, closed) = (Arc::default(), Arc::default());
        let (counting, ending): (
            Arc<std::sync::atomic::AtomicUsize>,
            Arc<std::sync::atomic::AtomicUsize>,
        ) = (Arc::clone(&taken), Arc::clone(&closed));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                counting.fetch_add(1, Ordering::SeqCst);
                let ending = ending.clone();
                std::thread::spawn(move || {
                    let mut sink = [0u8; 256];
                    while stream.read(&mut sink).is_ok_and(|read| read > 0) {}
                    ending.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        (path, taken, closed)
    }

    /// waits up to a second for `count` to reach `want`, and says whether it did.
    async fn reaches(count: &std::sync::atomic::AtomicUsize, want: usize) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while count.load(std::sync::atomic::Ordering::SeqCst) < want {
            if tokio::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }

    fn worker_store(socket: PathBuf) -> Arc<WorkerStore> {
        Arc::new(WorkerStore::new(
            Endpoint::Socket(socket),
            StoreDir::default(),
            NonZeroUsize::new(2).unwrap(),
        ))
    }

    // a build's planning goes on beside a greet the daemon is slow to answer, and the step that
    // asks the store later waits on the same greets rather than opening its own.
    #[test]
    fn an_edit_build_s_planning_isn_t_held_back_by_a_slow_greet() {
        use std::sync::atomic::Ordering;
        let directory = tempfile::tempdir().unwrap();
        let (socket, taken, _) = silent_daemon(directory.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = worker_store(socket);
            let trace = Arc::new(Trace::start());
            let _opening = Opening::start(store.clone(), trace.clone());
            let planned = tokio::time::timeout(Duration::from_secs(1), async {
                tokio::time::sleep(Duration::from_millis(20)).await;
            })
            .await;
            assert!(planned.is_ok(), "planning waited on the greet");
            assert!(
                reaches(&taken, 3).await,
                "the build didn't open its connections beside its planning"
            );
            let asked = tokio::time::timeout(Duration::from_millis(100), store.open()).await;
            assert!(
                asked.is_err(),
                "the greet the daemon never answered was answered"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                taken.load(Ordering::SeqCst),
                3,
                "the step that asked opened connections of its own"
            );
        });
    }

    // a build that never asks the store ends without waiting on a greet the daemon is slow to
    // answer, and keeps none of the connections it opened.
    #[test]
    fn a_build_that_needs_no_store_finishes_without_waiting_on_a_slow_greet() {
        use std::sync::atomic::Ordering;
        let directory = tempfile::tempdir().unwrap();
        let (socket, taken, closed) = silent_daemon(directory.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = worker_store(socket);
            let opening = Opening::start(store, Arc::new(Trace::start()));
            assert!(reaches(&taken, 3).await, "the build opened no connections");
            let ending = std::time::Instant::now();
            drop(opening);
            assert!(
                ending.elapsed() < Duration::from_millis(50),
                "the build's end waited on the greet"
            );
            // the runtime goes on, as the command's does past a build, so a connection closes
            // because the build let it go, not because the process ended.
            assert!(
                reaches(&closed, 3).await,
                "the build kept {} of the connections it opened",
                3 - closed.load(Ordering::SeqCst)
            );
        });
    }

    /// a planned one-binary package in a workspace under `directory`, with a made-up output for
    /// each unit and the binary's output staged as a pending one's would be.
    struct App {
        runtime: tokio::runtime::Runtime,
        dir: StoreDir,
        toolchain: Toolchain,
        plan: Arc<RustPlan>,
        outputs: Vec<StorePath>,
        pending: BTreeMap<StorePath, PathBuf>,
        /// where the binary is installed.
        installed: PathBuf,
    }

    impl App {
        fn new(directory: &Path) -> Self {
            let ws = directory.join("ws");
            std::fs::create_dir_all(ws.join("src")).unwrap();
            let manifest = "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n";
            std::fs::write(ws.join("Cargo.toml"), manifest).unwrap();
            std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
            let locked = std::process::Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(&ws)
                .status()
                .unwrap();
            assert!(
                locked.success(),
                "cargo couldn't write the workspace's lockfile"
            );
            let dir = StoreDir::default();
            let root = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
                .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
            let toolchain = Toolchain::from_links(Path::new(&root), &dir).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (cargo_toml, planned) = (ws.join("Cargo.toml"), Trace::start());
            let planning = crate::plan(
                &dir,
                &toolchain,
                &cargo_toml,
                Selection::Tests,
                Choice::Edit,
                &planned,
            );
            let plan = Arc::new(runtime.block_on(planning).unwrap());
            let outputs: Vec<StorePath> = plan
                .units()
                .iter()
                .map(|unit| dir.text_path(&unit.name, unit.name.as_bytes(), &BTreeSet::new()))
                .collect();
            let executable = plan.executables().next().expect("the package has a binary");
            let staged = directory.join("staged");
            std::fs::create_dir_all(&staged).unwrap();
            std::fs::write(staged.join(executable.file), "").unwrap();
            let installed = bin_dir(plan.root())
                .join(executable.package)
                .join(executable.file);
            let pending = BTreeMap::from([(outputs[executable.unit].clone(), staged)]);
            Self {
                runtime,
                dir,
                toolchain,
                plan,
                outputs,
                pending,
                installed,
            }
        }

        fn made<'a>(
            &'a self,
            pending: &'a BTreeMap<StorePath, PathBuf>,
            rust_project: Option<&'a Path>,
            keeps: Option<Vec<shikumi_engine::HandedKeep>>,
        ) -> Made<'a> {
            Made {
                plan: &self.plan,
                dir: &self.dir,
                outputs: self.outputs.clone(),
                pending,
                rust_project,
                toolchain: &self.toolchain,
                keeps,
            }
        }
    }

    /// the spans `trace` recorded, in the order it recorded them.
    fn spans_of(trace: &Trace) -> Vec<shikumi_trace::Span> {
        let mut lines = Vec::new();
        trace.finish().unwrap().write(&mut lines).unwrap();
        shikumi_trace::read(std::str::from_utf8(&lines).unwrap())
            .unwrap()
            .into_iter()
            .filter_map(|line| match line {
                shikumi_trace::Line::Span(span) => Some(span),
                _ => None,
            })
            .collect()
    }

    /// the one span of `spans` for `step`.
    fn span_of(spans: &[shikumi_trace::Span], step: Step) -> &shikumi_trace::Span {
        let mut of = spans.iter().filter(|span| span.step() == step);
        let span = of
            .next()
            .unwrap_or_else(|| panic!("no {step:?} span: {spans:?}"));
        assert!(
            of.next().is_none(),
            "more than one {step:?} span: {spans:?}"
        );
        span
    }

    // between the engine's return and the hand-over to the owner, each stretch of the build's own
    // work is a span on its chain: the model, the caller's variables and the rooting of what it
    // printed one after the other, the install beside them, and the results after all of them;
    // for a build that writes the project model, installs an executable and hands its adds to an
    // owner, which gets what the build printed rooted, and for one that does none of that.
    #[test]
    fn a_build_s_work_after_the_engine_returns_is_spans_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let app = App::new(directory.path());
        let model = directory.path().join("rust-project.json");
        let both = [
            Step::ProjectModel,
            Step::CallerVariables,
            Step::Rooting,
            Step::Install,
            Step::Results,
        ];
        let neither = [Step::CallerVariables, Step::Install, Step::Results];
        let empty = BTreeMap::new();
        let builds = [
            (&app.pending, Some(model.as_path()), &both[..]),
            (&empty, None, &neither[..]),
        ];
        for (pending, rust_project, steps) in builds {
            let trace = Trace::start();
            let mut chain = Chain::start();
            let made = app.made(pending, rust_project, rust_project.map(|_| Vec::new()));
            // a model names every output, and what's pending isn't in the store to root.
            let named: BTreeSet<StorePath> = (app.outputs.iter())
                .filter(|output| !pending.contains_key(*output))
                .cloned()
                .collect();
            let rooting = |printed: BTreeSet<StorePath>, mut chain: Chain| {
                let trace = &trace;
                async move {
                    assert_eq!(printed, named);
                    let at = shikumi_trace::monotonic_ns();
                    trace.step(&mut chain, Step::Rooting, None, at, at);
                    (Ok(()), chain)
                }
            };
            let back = app
                .runtime
                .block_on(hand_back(made, (&trace, &mut chain), rooting));
            assert_eq!(back.owner.is_some(), rust_project.is_some());
            assert!(back.projected.is_ok(), "{:?}", back.projected);
            assert!(back.rooted.is_ok(), "{:?}", back.rooted);
            assert!(
                rust_project.is_none_or(Path::exists),
                "the model wasn't written"
            );
            let placed = back
                .executables
                .iter()
                .any(|built| built.path == app.installed);
            assert_eq!(placed, !pending.is_empty(), "{:?}", back.executables);
            let spans = spans_of(&trace);
            let mut named: Vec<Step> = spans.iter().map(shikumi_trace::Span::step).collect();
            let mut steps = steps.to_vec();
            named.sort();
            steps.sort();
            assert_eq!(named, steps);
            let chained: Vec<&shikumi_trace::Span> = spans
                .iter()
                .filter(|span| !matches!(span.step(), Step::Install | Step::Results))
                .collect();
            for pair in chained.windows(2) {
                assert!(pair[0].end_ns() <= pair[1].start_ns(), "{pair:?}");
            }
            let results = span_of(&spans, Step::Results);
            for span in spans.iter().filter(|span| span.step() != Step::Results) {
                assert!(span.end_ns() <= results.start_ns(), "{span:?} {results:?}");
            }
        }
    }

    // installing doesn't wait for the end work beside it: with the rooting of what the build
    // printed held until the executable is in its place, the build still places it, and the
    // install's span starts before the held rooting's ends. a build that installed only once the
    // rooting was done would never place it, and the guard turns that hang into this failure.
    #[test]
    fn installing_goes_on_while_rooting_what_was_printed_is_held() {
        let directory = tempfile::tempdir().unwrap();
        let app = App::new(directory.path());
        let events = std::sync::Mutex::new(Vec::new());
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let trace = Trace::start();
        let mut chain = Chain::start();
        let made = app.made(&app.pending, None, Some(Vec::new()));
        let rooting = |_: BTreeSet<StorePath>, mut chain: Chain| {
            let (trace, events) = (&trace, &events);
            async move {
                let holding = async {
                    events.lock().unwrap().push("rooting held");
                    held.await.expect("the watcher releases the rooting");
                    events.lock().unwrap().push("rooting released");
                };
                trace
                    .time_step(&mut chain, Step::Rooting, None, holding)
                    .await;
                (Ok(()), chain)
            }
        };
        let watching = async {
            while !app.installed.exists() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            events.lock().unwrap().push("installed");
            release.send(()).expect("the rooting waits for its release");
        };
        let handing = async {
            let (back, ()) = tokio::join!(hand_back(made, (&trace, &mut chain), rooting), watching);
            back
        };
        let guarded = async { tokio::time::timeout(Duration::from_secs(30), handing).await };
        let back = app.runtime.block_on(guarded).unwrap_or_else(|_| {
            panic!(
                "the executable wasn't installed while the rooting of what was printed was \
                 held: {:?}",
                events.lock().unwrap()
            )
        });
        assert!(back.rooted.is_ok(), "{:?}", back.rooted);
        assert!(back.warnings.is_empty(), "{:?}", back.warnings);
        assert!(
            back.executables
                .iter()
                .any(|built| built.path == app.installed),
            "{:?}",
            back.executables
        );
        let events = events.into_inner().unwrap();
        let at = |event| events.iter().position(|seen| *seen == event).unwrap();
        assert!(at("installed") < at("rooting released"), "{events:?}");
        let spans = spans_of(&trace);
        let (install, rooting) = (
            span_of(&spans, Step::Install),
            span_of(&spans, Step::Rooting),
        );
        assert!(
            install.start_ns() < rooting.end_ns(),
            "{install:?} {rooting:?}"
        );
    }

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
        // [`install_all`] makes a package's directory before its executables go in.
        std::fs::create_dir_all(package_dir(&at)).unwrap();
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
    /// it's given, which records its pid as it starts.
    fn owner_program(directory: &Path, script: &str) -> Owner {
        let program = directory.join("owner");
        let pid = directory.join("owner.pid");
        let busybox = shikumi_testing::busybox();
        let text = format!(
            "#!{} sh\necho $$ > {}\n{script}\n",
            busybox.display(),
            pid.display()
        );
        std::fs::write(&program, text).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&program, mode).unwrap();
        Owner { program, pid }
    }

    /// a test's owner program, ended once the test is done with it however the test ends: an
    /// owner a build starts outlives the build, and one waiting on a file in the test's directory
    /// would wait forever once a failed test's directory has gone.
    struct Owner {
        program: PathBuf,
        pid: PathBuf,
    }

    impl Owner {
        fn path(&self) -> &Path {
            &self.program
        }
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            let Some(pid) = std::fs::read_to_string(&self.pid)
                .ok()
                .and_then(|pid| pid.trim().parse::<u32>().ok())
            else {
                return;
            };
            // a pid is reused once its process has gone, so only one still running this program
            // is ended.
            if !shikumi_testing::running_with_argument(self.program.as_os_str()).contains(&pid) {
                return;
            }
            if let Some(pid) = i32::try_from(pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
            {
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }

    fn ingest_args(directory: &Path) -> crate::cli::IngestArgs {
        crate::cli::IngestArgs {
            worktree: directory.to_owned(),
            socket: directory.join("socket"),
            trace: None,
            wait: false,
            set_aside_only: false,
            keeps: None,
            hold_sockets: Vec::new(),
        }
    }

    // std reports a failed exec through a pipe it opens at the lowest free descriptors as it
    // spawns. putting what the owner is handed in place must never close that pipe in the child,
    // or a failed exec reads as a started owner, the build returns, and nothing adds what it
    // handed over. free descriptors are left among the low numbers first, for the owner's log,
    // what the runtime opens to spawn, and the pipe.
    #[test]
    fn an_owner_that_can_t_start_is_reported_whatever_descriptors_the_build_has_free() {
        use std::os::fd::AsRawFd;
        let directory = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let holes: Vec<std::fs::File> = (0..6)
            .map(|_| std::fs::File::open(directory.path()).unwrap())
            .collect();
        let numbers: Vec<i32> = holes.iter().map(AsRawFd::as_raw_fd).collect();
        let pairs: Vec<_> = (0..16)
            .map(|_| std::os::unix::net::UnixStream::pair().unwrap())
            .collect();
        let sockets: Vec<std::os::fd::OwnedFd> = pairs
            .iter()
            .map(|(socket, _)| socket.try_clone().unwrap().into())
            .collect();
        let lowest = sockets.iter().map(AsRawFd::as_raw_fd).min().unwrap();
        assert!(
            numbers.iter().all(|&hole| hole < lowest),
            "the free descriptors {numbers:?} aren't below what's handed, so the test can't fail"
        );
        let running = std::fs::File::open(directory.path()).unwrap();
        drop(holes);
        let handed = Handed {
            running,
            keeps: &[],
            sockets,
        };
        let started = runtime.block_on(start_owner(
            &directory.path().join("missing"),
            ingest_args(directory.path()),
            directory.path().join("ingest.log"),
            handed,
        ));
        assert!(
            started.is_err(),
            "an owner program that doesn't exist was taken as started"
        );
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
                Some(remover.path()),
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

    // an owner the build starts finds each thing it was handed at the descriptor its arguments
    // name, and holds a key's lock after the build has let its own copy go, so no run takes the
    // slot in between. the build returns without waiting for it. what the owner says on either
    // stream goes to the log the build points the person to, after what an earlier owner wrote.
    #[test]
    fn an_owner_finds_what_it_was_handed_where_its_arguments_say_and_holds_it() {
        use std::os::fd::IntoRawFd;
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("ingest.log");
        std::fs::write(&log, "earlier\n").unwrap();
        let said = directory.path().join("said");
        let release = directory.path().join("release");
        // the owner names each descriptor it was given, copies the file of keeps its arguments
        // name, and waits until the test lets it end. its list of descriptors appears only when
        // it's whole, since the test reads it once it exists.
        let owner = owner_program(
            directory.path(),
            &format!(
                "for fd in \"$@\"; do echo \"$fd\"; done > {said}.args\n\
                 prev=\n\
                 for at in \"$@\"; do\n\
                 if [ \"$prev\" = --keeps ]; then cat /proc/$$/fd/$at > {said}.keeps; fi\n\
                 prev=$at\n\
                 done\n\
                 ls /proc/$$/fd > {said}.part && mv {said}.part {said}\n\
                 echo counted\n\
                 echo later >&2\n\
                 while [ ! -e {release} ]; do sleep 0.05; done",
                said = said.display(),
                release = release.display(),
            ),
        );
        let lock_path = directory.path().join("key.lock");
        let lock = shikumi_state::lock::take(&lock_path, |_| {}).unwrap();
        let values = shikumi_engine::KeepArgs {
            lock: lock.into_raw_fd(),
            slot: directory.path().join(format!("{:064x}", 1)),
            key: shikumi_derivation::Sha256::from_bytes([1; 32]),
            name: shikumi_derivation::StoreName::new("out".to_owned()).unwrap(),
            reads: PathBuf::from("reads"),
            publish: None,
            own: true,
        };
        let lock_fd = values.lock.to_string();
        // SAFETY: the test opened the lock and gave up its descriptor with `into_raw_fd`.
        let keep = unsafe { shikumi_engine::HandedKeep::from_args(&values.to_args()) }.unwrap();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let socket_fd = std::os::fd::AsRawFd::as_raw_fd(&socket).to_string();
        let generations = Generations::for_worktree(directory.path(), NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let running = shikumi_engine::running(&generations).await.unwrap();
            let handed = Handed {
                running: running.into_file(),
                keeps: std::slice::from_ref(&keep),
                sockets: vec![socket.into()],
            };
            start_owner(
                owner.path(),
                ingest_args(directory.path()),
                log.clone(),
                handed,
            )
            .await
            .unwrap();
        });
        drop(keep);
        let wait = Duration::from_secs(10);
        assert!(
            shikumi_testing::within(wait, || said.exists()),
            "the owner never ran"
        );
        let open: Vec<String> = std::fs::read_to_string(&said)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert!(
            [&lock_fd, &socket_fd]
                .iter()
                .all(|fd| open.iter().any(|at| at == *fd)),
            "the owner didn't find its descriptors at {lock_fd} and {socket_fd}: {open:?}"
        );
        let args = std::fs::read_to_string(said.with_extension("args")).unwrap();
        assert!(
            args.contains("--keeps\n") && args.contains(&format!("--hold-socket\n{socket_fd}\n")),
            "{args}"
        );
        let keeps = std::fs::File::open(said.with_extension("keeps")).unwrap();
        assert_eq!(
            crate::cli::read_keeps(keeps).unwrap(),
            values.to_args().to_vec(),
            "the owner's file of keeps doesn't name the keep it was handed"
        );
        assert!(
            shikumi_state::lock::try_take(&lock_path).unwrap().is_none(),
            "the key's lock was free while the owner held it"
        );
        std::fs::write(&release, "").unwrap();
        assert!(
            shikumi_testing::within(wait, || {
                std::fs::read_to_string(&log).unwrap() == "earlier\ncounted\nlater\n"
            }),
            "the owner's log: {}",
            std::fs::read_to_string(&log).unwrap()
        );
        assert!(
            shikumi_testing::within(wait, || {
                shikumi_state::lock::try_take(&lock_path).unwrap().is_some()
            }),
            "the key's lock outlived the owner"
        );
    }

    // an owner is handed every keep its build ran, past what a command line holds: a build of
    // thousands of crates hands thousands of keeps, each naming two paths, and an exec whose
    // arguments outgrow `ARG_MAX` fails with E2BIG, which leaves the build to do the owner's work
    // itself. long paths stand in here for many keeps.
    #[test]
    fn an_owner_is_handed_more_keeps_than_a_command_line_holds() {
        use std::os::fd::IntoRawFd;
        const LONG: usize = 60_000;
        let directory = tempfile::tempdir().unwrap();
        let said = directory.path().join("said");
        let owner = owner_program(
            directory.path(),
            &format!(
                "prev=\n\
                 for at in \"$@\"; do\n\
                 if [ \"$prev\" = --keeps ]; then cat /proc/$$/fd/$at > {said}.part; fi\n\
                 prev=$at\n\
                 done\n\
                 mv {said}.part {said}",
                said = said.display(),
            ),
        );
        // SAFETY: sysconf only reads a limit of this process.
        let limit = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
        let limit = usize::try_from(limit).expect("the system has a limit on a command line");
        let count = limit / (2 * LONG) + 1;
        let lock = std::fs::File::create(directory.path().join("key.lock")).unwrap();
        let values: Vec<shikumi_engine::KeepArgs> = (0..count)
            .map(|at| shikumi_engine::KeepArgs {
                lock: lock.try_clone().unwrap().into_raw_fd(),
                slot: directory
                    .path()
                    .join(format!("{at:064x}{}", "s".repeat(LONG))),
                key: shikumi_derivation::Sha256::from_bytes([1; 32]),
                name: shikumi_derivation::StoreName::new("out".to_owned()).unwrap(),
                reads: PathBuf::from("r".repeat(LONG)),
                publish: None,
                own: true,
            })
            .collect();
        let written: Vec<std::ffi::OsString> =
            values.iter().flat_map(|keep| keep.to_args()).collect();
        let bytes: usize = written.iter().map(|value| value.len() + 1).sum();
        assert!(
            bytes > limit,
            "{bytes} bytes of keeps fit a command line of {limit}, so the test can't fail"
        );
        let keeps: Vec<_> = values
            .iter()
            // SAFETY: each lock is a clone the test made and gave up with `into_raw_fd`.
            .map(|keep| unsafe { shikumi_engine::HandedKeep::from_args(&keep.to_args()) }.unwrap())
            .collect();
        let generations = Generations::for_worktree(directory.path(), NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let started = runtime.block_on(async {
            let running = shikumi_engine::running(&generations).await.unwrap();
            let handed = Handed {
                running: running.into_file(),
                keeps: &keeps,
                sockets: Vec::new(),
            };
            start_owner(
                owner.path(),
                ingest_args(directory.path()),
                directory.path().join("ingest.log"),
                handed,
            )
            .await
        });
        assert!(
            started.is_ok(),
            "the owner of {count} keeps couldn't start: {started:?}"
        );
        assert!(
            shikumi_testing::within(Duration::from_secs(10), || said.exists()),
            "the owner never ran"
        );
        let read = crate::cli::read_keeps(std::fs::File::open(&said).unwrap()).unwrap();
        assert!(read == written, "the owner wasn't handed its {count} keeps");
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
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (installed, warnings) = runtime.block_on(install_all(
            bin.clone(),
            vec![(staged.clone(), kept.clone()), (staged, blocked.clone())],
            NonZeroUsize::new(2).unwrap(),
        ));
        assert_eq!(installed, BTreeSet::from([kept.clone()]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&blocked.display().to_string()));
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "new");
        assert!(!old.exists() && !old.parent().unwrap().exists());
        assert!(!bin.join("blocked").exists());
    }

    // a staged executable on another filesystem than the worktree's, as the memory root is, can't
    // be linked, so each is copied: its own file, with its bytes. two of a package's executables
    // go in beside each other without one's temporary taking the other's place.
    #[test]
    fn installing_across_filesystems_copies_every_executable() {
        use std::os::unix::fs::MetadataExt;
        let memory = Path::new(shikumi_testing::MEMORY);
        assert!(
            memory.is_dir(),
            "the test needs {}, a tmpfs",
            memory.display()
        );
        let staging = tempfile::tempdir_in(memory).unwrap();
        let worktree = tempfile::tempdir().unwrap();
        assert_ne!(
            staging.path().metadata().unwrap().dev(),
            worktree.path().metadata().unwrap().dev(),
            "the test needs {} and the temporary directory on different filesystems",
            memory.display()
        );
        let bin = bin_dir(worktree.path());
        let installing: Vec<(PathBuf, PathBuf)> = [
            ("one", "tool"),
            ("one", "tests"),
            ("two", "tool"),
            ("three", "tests"),
        ]
        .iter()
        .map(|(package, file)| {
            let staged = staging.path().join(format!("{package}-{file}"));
            std::fs::write(&staged, format!("{package} {file}")).unwrap();
            (staged, bin.join(package).join(file))
        })
        .collect();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let width = NonZeroUsize::new(4).unwrap();
        let (installed, warnings) = runtime.block_on(install_all(bin, installing.clone(), width));
        assert!(warnings.is_empty(), "{warnings:?}");
        for (staged, at) in &installing {
            assert!(installed.contains(at), "{} wasn't installed", at.display());
            assert_eq!(std::fs::read(at).unwrap(), std::fs::read(staged).unwrap());
            let (placed, from) = (at.metadata().unwrap(), staged.metadata().unwrap());
            assert!(
                placed.ino() != from.ino() && placed.nlink() == 1,
                "{} isn't a copy of its own",
                at.display()
            );
        }
    }
}
