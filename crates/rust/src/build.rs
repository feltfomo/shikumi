//! a workspace built from start to finish, which `shikumi build` runs, and what it hands back to
//! the caller and to the worktree's ingest owner. what the command does while it connects, when it
//! connects at all, what it hands the owner and where its work is placed are in
//! docs/architecture/, in rust-backend.md, execution.md, cache.md and memory-root.md.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Fallback, Plan, RootedBy, Rooting};
use shikumi_outputs::{Generation, Generations};
use shikumi_parallel::process::OnDrop;
use shikumi_state::{Database, StateDir};
use shikumi_trace::{BuildLine, Chain, Outcome, Release, Resource, Step, Trace};
use shikumi_transport::{Endpoint, StoreTransport, WorkerStore};

use crate::{HostVariable, Planned, RustError, RustPlan, Selection, Toolchain};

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
    /// the cores the build may use, read once by whoever starts it, as the engine's `Config` says.
    pub cores: NonZeroUsize,
    /// how many root generations the workspace keeps, this build's among them.
    pub keep: NonZeroUsize,
    /// where to write the build's trace, if anywhere.
    pub trace: Option<PathBuf>,
    /// where to write rust-project.json for the finished build, if anywhere.
    pub rust_project: Option<PathBuf>,
    /// the `shikumi` program a build starts the worktree's ingest owner with, `shikumi ingest`,
    /// to hand it the adds that hadn't landed when the units were done. without one, the build
    /// waits for them.
    pub owner: Option<PathBuf>,
    /// set once the build is asked to stop and save what it finished, as a first Ctrl-C does.
    pub interrupt: Option<tokio::sync::watch::Receiver<bool>>,
    /// the boot its caches and kept sessions vouch for and the procfs it reads the daemon's
    /// processes from, as its binary made them.
    pub machine: shikumi_stat::Machine,
}

/// a finished build, for the user.
#[derive(Debug)]
pub struct Report {
    /// why the build ran every unit as a derivation when the owned sandbox was asked for.
    pub fallback: Option<Fallback>,
    pub executor: Executor,
    pub planning: Planned,
    pub units: usize,
    /// the units an executor ran. the rest were reused.
    pub ran: usize,
    /// NAR bytes of the workspace's sources sent to the store.
    pub source_bytes: u64,
    /// NAR bytes of the units' outputs sent to the store.
    pub output_bytes: u64,
    /// the generation that roots the build's outputs. none for a build that named one for the
    /// owner it started to write through the store.
    pub generation: Option<Generation>,
    /// how many outputs the build handed the cache.
    pub handed: usize,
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
    /// each unit that ran though nothing it reads changed, by its name, in plan order. its
    /// derivation gives different bytes from one build to the next, so it gets no cutoff or cache
    /// hit.
    pub irreproducible: Vec<(String, shikumi_state::Evidence)>,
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

/// the incremental sessions of the worktree at `root`, in `cache`. they're a directory of the
/// worktree's own among every worktree's, named for its roots directory, whose absence says the
/// worktree is gone.
pub fn sessions_of(cache: &shikumi_cache::CacheDir, root: &Path) -> shikumi_engine::Sessions {
    shikumi_engine::Sessions::of(
        cache,
        Generations::for_worktree(root, NonZeroUsize::MIN).dir(),
    )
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
    if path.is_some() {
        trace.keep();
    }
    // the additions go to a journal beside the trace as they're made, so a build killed before
    // its trace is written still names them there.
    if let Some(path) = &path {
        let journal = shikumi_trace::journal_beside(path);
        trace
            .journal_to(&journal)
            .map_err(RustError::io(&journal))?;
    }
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
        (Ok(_), Err(error)) | (Err(error), Ok(())) => Err(error),
        (Err(error), Err(trace)) => Err(RustError::BothFailed {
            error: Box::new(error),
            trace: Box::new(trace),
        }),
    }
}

/// writes `trace` to `path`, once the build that recorded it has returned. checking and
/// serializing a large build's trace is CPU work, so it's the pool's. a trace whose steps break
/// its rules is still written, as its header and a failed line naming what the build added, so
/// whoever ran the build can delete those paths, and the rule it broke is the error.
pub(crate) async fn write_trace(trace: &Arc<Trace>, path: &Path) -> Result<(), RustError> {
    let journaled = Arc::clone(trace);
    let trace = trace.clone();
    let (lines, broken) = shikumi_parallel::run(move || {
        let (finished, broken) = match trace.finish_naming_added() {
            Ok(finished) => (finished, None),
            Err(broken) => {
                let (error, named) = *broken;
                (named, Some(error))
            }
        };
        let mut lines = Vec::new();
        finished
            .write(&mut lines)
            .expect("writing to a Vec doesn't fail");
        (lines, broken)
    })
    .await;
    let path = path.to_owned();
    let journal = shikumi_trace::journal_beside(&path);
    shikumi_parallel::blocking(move || std::fs::write(&path, lines).map_err(RustError::io(&path)))
        .await?;
    // the trace now names every addition, so the journal has nothing left to say, unless an
    // append to it failed, which leaves it to be read for what it did hold.
    if let Some(failure) = journaled.journal_failure() {
        return Err(RustError::Trace(format!(
            "{failure}; the trace names every addition, and the journal is left as it was"
        )));
    }
    shikumi_parallel::blocking(move || journaled.journal_done().map_err(RustError::io(&journal)))
        .await?;
    match broken {
        Some(error) => Err(RustError::Trace(format!(
            "{error}; it's written as what the build added alone"
        ))),
        None => Ok(()),
    }
}

/// the state database at `path`, each sleep its busy handler takes while another command holds the
/// write lock recorded as a wait of `trace`'s, for a build and for the owner its keeps go to alike.
/// it blocks, so async code calls it off the runtime's workers.
pub(crate) fn traced_database(
    path: &Path,
    trace: &Trace,
) -> Result<Database, shikumi_state::StateError> {
    Database::open_with(path, Some(recording(trace)))
}

/// records each sleep of a wait for the state database's write lock as a wait of `trace`'s.
fn recording(trace: &Trace) -> shikumi_state::Contention {
    let waits = trace.waits().clone();
    Arc::new(move |busy| {
        if let shikumi_state::Busy::Slept { from_ns, to_ns } = busy {
            waits.record(
                shikumi_trace::WaitKind::Database,
                None,
                Some("the state database's write lock"),
                shikumi_parallel::owner(),
                (from_ns, from_ns, to_ns),
            );
        }
    })
}

/// what a user's first build of this generation says, where an older version built before.
const STARTS_OVER: &str = "this version of Shikumi keeps a cache of its own and reads nothing an \
     older version built, so this build started cold; the builds after it don't";

/// [`build`], recording into `trace`.
async fn build_traced(request: Request, trace: &Arc<Trace>) -> Result<Report, RustError> {
    let dir = StoreDir::default();
    // a running unit's queries take one connection each, so there's one per slot. the store
    // opens nothing until it's asked to.
    let store = Arc::new(
        WorkerStore::new(
            Endpoint::Socket(request.socket.clone()),
            dir.clone(),
            request.slots,
        )
        .with_procfs(request.machine.procfs.clone()),
    );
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
    // the boot the plan's source caches and the database's kept sessions both vouch for.
    let boot = request.machine.boot.clone();
    let planning = crate::make(&dir, &request.toolchain, &asking, &caller, (trace, &boot));
    // the state database needs nothing the plan says, so it opens beside planning.
    let opening = async {
        let (opened, span) = trace
            .time_async(
                Step::State,
                None,
                &[Release::Start],
                shikumi_parallel::start_blocking({
                    let (trace, boot) = (Arc::clone(trace), boot.clone());
                    move || {
                        let state = StateDir::for_user()?;
                        let starts_over = state.starts_over();
                        let database = traced_database(&state.database(), &trace)?.with_boot(boot);
                        Ok::<_, shikumi_state::StateError>((state, database, starts_over))
                    }
                }),
            )
            .await;
        opened
            .expect("opening the state database doesn't panic")
            .map_err(RustError::State)
            .map(|opened| (opened, span))
    };
    // each part the root joins is watched on its own, so a poll that holds the runtime's thread
    // names the part whose own work held it, not the whole build.
    let (made, ((state, database, starts_over), opened)) =
        tokio::try_join!(trace.watched(planning), trace.watched(opening))?;
    let crate::Made {
        plan,
        planned,
        span,
    } = made;
    let plan = Arc::new(plan);
    // the engine keeps the worktree's sessions, whose directory the plan's root names, so it's
    // made once the plan is, and once the state is open, which the join above waits for too.
    let mut made = span.map_or_else(Chain::start, Chain::after);
    if let Some(opened) = opened {
        made.wait_for(opened);
    }
    // the user's build lock comes first, past a chunk of the upkeep if one holds it, which is a
    // wait of its own.
    let cache = shikumi_cache::CacheDir::for_user().map_err(RustError::State)?;
    let asked = trace.now();
    let building = shikumi_parallel::blocking({
        let state = state.clone();
        move || {
            let root = shikumi_state::memory::Root::find();
            let locks = locks(&state, root.as_ref())?;
            let building = locks.building().map_err(|source| {
                RustError::State(shikumi_state::StateError::Io {
                    path: locks.file(shikumi_state::locks::Name::Build),
                    source,
                })
            })?;
            Ok::<_, RustError>((root, building, locks))
        }
    })
    .await?;
    let (root, building, locks) = building;
    made.queued(Resource::MemoryUpkeep, asked, trace.now());
    // the one read of the user's memory root a build makes. everything after its placement is
    // given this, so a test that gives a build its parts reads nothing of the machine's.
    let memory = root.clone();
    let sessions = sessions_of(&cache, plan.root());
    let placing = async {
        let placed = place((root, building), state, trace.waits()).await?;
        let engine = Engine::new(
            store.clone(),
            database.clone(),
            Config {
                dir: dir.clone(),
                work_dir: work_place(&placed.work, |dirs| &dirs.engine),
                slots: request.slots,
                cores: request.cores,
                choice: request.choice,
                cache: engine_cache(&cache, &placed.work, &locks),
                sessions: Some(sessions.clone()),
                machine: memory.as_ref().map(|root| root.machine().clone()),
            },
        )
        .await
        .map_err(RustError::Engine)?;
        Ok::<_, RustError>((placed, engine))
    };
    let (registering, registered) = shikumi_engine::Registered::pending();
    let rooting = Rooting {
        generations: Generations::for_worktree(plan.root(), request.keep),
        cached: planned == Planned::Cached,
        owner: request.owner.is_some(),
        interrupt: request.interrupt.clone(),
        registered,
    };
    // the worktree's kept generations are what eviction leaves alone, so the registration lands
    // before the engine roots anything, which it waits for, and runs beside everything before.
    let register = {
        let generations = rooting.generations.dir().to_owned();
        let database = database.clone();
        async move {
            let registered = database
                .write_blocking(move |write| shikumi_cache::register_worktree(write, &generations))
                .await;
            registering.landed(registered.as_ref().map(drop).map_err(ToString::to_string));
            registered.map_err(RustError::State)
        }
    };
    let building = async {
        // the build holds `placed`, and with it the user's build lock, until it returns.
        let (placed, (engine, fallback)) = trace
            .time_step(&mut made, Step::SandboxSetup, None, trace.watched(placing))
            .await?;
        // the install asks whether each cache tier's filesystem runs programs. the tiers the build
        // hands copies to are known once it's placed, so they're read beside the build and the
        // install, at its end, waits on no filesystem for them.
        let tiers_read = shikumi_parallel::start_blocking({
            let cache = engine_cache(&cache, &placed.work, &locks);
            move || tiers_run(&cache)
        });
        let built = trace
            .watched(engine.build_rooted(plan.clone(), trace, made, &rooting))
            .await
            .map_err(RustError::Engine)?;
        Ok::<_, RustError>((placed, engine, fallback, built, tiers_read))
    };
    let (placed, engine, fallback, mut built, tiers_read) =
        beside_registration(trace.watched(register), building).await?;
    let returned = trace.now();
    let mut generation = built.rooted_by.written().cloned();
    let cached = Arc::new(std::mem::take(&mut built.cached));
    let Summed {
        units,
        handed,
        waiting,
        ran,
        output_bytes,
        outputs,
    } = summed(
        std::mem::take(&mut built.units),
        (cached.clone(), built.handed.clone()),
        dir.clone(),
    )
    .await;
    built.units = units;
    // the worktree's owner keeps the runs' sessions, writes a generation the build named for it,
    // and lands what waits in the cache's front tier, so a build that handed anything, or found an
    // earlier build's outputs still waiting, starts one.
    let keeps = match std::mem::replace(&mut built.rooted_by, RootedBy::Nothing) {
        RootedBy::Owner { keeps, .. } => Some(keeps),
        RootedBy::Nothing | RootedBy::Generation(_) => {
            (!handed.is_empty() || !waiting.is_empty()).then(Vec::new)
        }
    };
    let seeding = if !plan.keeps_sessions() {
        Seeding::NotSupported(Unseeded::NoFixedPaths)
    } else if engine.executor() == Executor::Derivation {
        Seeding::NotSupported(Unseeded::Derivations)
    } else {
        Seeding::Supported
    };
    let mut line = BuildLine {
        memory: Some(memory_of(&placed.work, (built.filled, built.drained))),
        source_bytes_sent: built.source_bytes,
        output_bytes_sent: output_bytes,
        // what the sessions the build keeps itself reused, known once it has handed the rest to
        // its owner or, where it can't, kept them here too. the owner's line counts its own.
        reused: None,
        // the trace fills it from what the engine recorded adding.
        added: Vec::new(),
        handed: shikumi_trace::Handed::of(handed),
        waiting: shikumi_trace::Handed::of(waiting),
        copied: None,
        installed: None,
        held: Vec::new(),
        rooted: Vec::new(),
        // the trace fills it from what the engine recorded as its units began and ended.
        blocking_pool: None,
        threads: None,
        // read as the build ends, below.
        daemon: None,
        // the trace fills it from what the engine recorded committing.
        records: None,
    };
    trace.step(&mut built.chain, Step::Results, None, returned, trace.now());
    let handed_cache = engine_cache(&cache, &placed.work, &locks);
    let back = trace
        .watched(hand_back(
            Made {
                plan: &plan,
                dir: &dir,
                outputs,
                cached: Arc::clone(&cached),
                cache: &handed_cache,
                rust_project: request.rust_project.as_deref(),
                toolchain: &request.toolchain,
                memory: memory.as_ref(),
                tiers_read,
            },
            (trace, &mut built.chain),
        ))
        .await;
    let HandedBack {
        projected,
        host_variables,
        executables,
        installed,
        mut warnings,
    } = back;
    line.installed = installed;
    let owner = keeps;
    let mut reused = built.reused;
    let mut owner_keeps = 0;
    if let Some(keeps) = owner {
        let handing = Handing {
            root: plan.root(),
            store: &store,
            database: &database,
            generations: &rooting.generations,
            memory: memory.as_ref(),
        };
        let count = keeps.len();
        // the build's hold keeps everything a pending path refers to until the worktree's owner
        // holds it too, which it does across the owner's exec, before the build lets it go.
        match trace
            .watched(hand_to_owner(
                &request,
                handing,
                (keeps, &built.hold),
                (trace, &mut built.chain),
            ))
            .await?
        {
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
    } else if set_aside_in(plan.root(), memory.as_ref())
        .iter()
        .any(|parent| shikumi_engine::has_set_aside(parent))
    {
        // an owner removes what builds set aside once it's done. a build that started none
        // starts one that only removes.
        let owner = request.owner.as_deref();
        let remover = start_remover(
            owner,
            &request.socket,
            plan.root(),
            memory.as_ref(),
            &rooting.generations,
        );
        warnings.extend(remover.await);
    }
    line.reused =
        (seeding == Seeding::Supported).then(|| u64::try_from(reused).unwrap_or(u64::MAX));
    line.daemon = daemon_line(trace, &mut built.chain, &store).await;
    trace.build(line);
    projected?;
    warnings.splice(0..0, built.warnings.iter().cloned());
    if starts_over {
        warnings.insert(0, STARTS_OVER.to_owned());
    }
    let mut report = reported(
        &mut built,
        plan.units(),
        Beyond {
            fallback,
            executor: engine.executor(),
            planning: planned,
            ran,
            output_bytes,
            generation,
            seeding,
            warnings,
            host_variables,
            reused,
            owner_keeps,
            executables,
        },
    );
    report.spent.keep(plan);
    // what the build made and what made it, megabytes of maps, the engine's sandbox and the
    // connections, are let go on a blocking thread. dropped here they'd hold the runtime's thread
    // as the build returns. they go in the order they'd drop in here, the build's hold after the
    // owner holds what it kept.
    let leftovers = (
        std::mem::take(&mut built.units),
        cached,
        std::mem::take(&mut built.hold),
        engine,
        placed,
        store,
        database,
    );
    let_go(leftovers).await;
    Ok(report)
}

/// what a build's report says that the engine's result doesn't.
struct Beyond {
    fallback: Option<Fallback>,
    executor: Executor,
    planning: Planned,
    ran: usize,
    output_bytes: u64,
    generation: Option<Generation>,
    seeding: Seeding,
    warnings: Vec<String>,
    host_variables: Vec<HostVariable>,
    reused: usize,
    owner_keeps: usize,
    executables: Vec<Built>,
}

/// the report of `built`, the engine's result for a plan of `units`, which gives up what it spent.
/// what it handed the cache is the engine's count, never one of its rows: those name outputs it
/// only found too, and are taken out of it before this.
fn reported<H>(
    built: &mut shikumi_engine::Built<H>,
    units: &[shikumi_engine::Unit],
    beyond: Beyond,
) -> Report {
    Report {
        handed: built.handed.len(),
        printed: built
            .printed
            .iter()
            .map(|(unit, text)| (units[*unit].name.clone(), text.clone()))
            .collect(),
        irreproducible: built
            .irreproducible
            .iter()
            .map(|(unit, evidence)| (units[*unit].name.clone(), *evidence))
            .collect(),
        seeding: beyond.seeding,
        warnings: beyond.warnings,
        unwatched: built.unwatched,
        host_variables: beyond.host_variables,
        seeds: built.seeds,
        reused: beyond.reused,
        owner_keeps: beyond.owner_keeps,
        fallback: beyond.fallback,
        executor: beyond.executor,
        planning: beyond.planning,
        units: units.len(),
        spent: std::mem::take(&mut built.spent),
        ran: beyond.ran,
        source_bytes: built.source_bytes,
        output_bytes: beyond.output_bytes,
        generation: beyond.generation,
        executables: beyond.executables,
    }
}

/// what a build's line says of its units and what it handed the cache.
struct Summed {
    units: Vec<shikumi_engine::Produced>,
    /// the outputs the build handed the cache, as the store's paths name them.
    handed: Vec<String>,
    /// the outputs it found there whose copies still wait to be landed, named the same way.
    waiting: Vec<String>,
    ran: usize,
    output_bytes: u64,
    outputs: Vec<StorePath>,
}

/// sums `units`, and names what the build handed the cache, `handed`, and what else of `cached`
/// waits there to be landed, on the pool. each is a pass over every unit or cached row, which on
/// the runtime's thread would hold every task there as a large build ends.
async fn summed(
    units: Vec<shikumi_engine::Produced>,
    (cached, handed): (
        Arc<BTreeMap<StorePath, shikumi_cache::Cached>>,
        Vec<StorePath>,
    ),
    dir: StoreDir,
) -> Summed {
    let summing = shikumi_parallel::run(move || {
        let waiting = cached
            .values()
            .filter(|row| row.front.is_some() && handed.binary_search(&row.path).is_err())
            .map(|row| dir.display(&row.path))
            .collect();
        let handed = handed.iter().map(|path| dir.display(path)).collect();
        let ran = units
            .iter()
            .filter(|unit| matches!(unit.outcome, Outcome::Ran { .. }))
            .count();
        let output_bytes = units.iter().map(|unit| unit.sent).sum();
        let outputs = units.iter().map(|unit| unit.output.clone()).collect();
        Summed {
            units,
            handed,
            waiting,
            ran,
            output_bytes,
            outputs,
        }
    });
    summing.await
}

/// lets go of `value` on a blocking thread, named by the call that hands it over. what a build
/// holds at its end, maps of thousands of entries, lock descriptors and connections, takes
/// milliseconds to free, which on the runtime's thread would hold every task there.
#[track_caller]
fn let_go<T: Send + 'static>(value: T) -> impl Future<Output = ()> + Send + 'static {
    shikumi_parallel::blocking(move || drop(value))
}

/// what [`hand_back`] reads of a build the engine has returned.
struct Made<'a> {
    plan: &'a Arc<RustPlan>,
    dir: &'a StoreDir,
    outputs: Vec<StorePath>,
    /// the cache's rows of the outputs it's home to, which are read where the cache holds them
    /// and named by their stable names. it's shared, so the jobs that read every row take no copy.
    cached: Arc<BTreeMap<StorePath, shikumi_cache::Cached>>,
    /// the cache the engine filled, which says the tier each row's copy is in.
    cache: &'a shikumi_engine::Cache,
    rust_project: Option<&'a Path>,
    toolchain: &'a Toolchain,
    /// the user's memory root the build was placed in, where there is one.
    memory: Option<&'a shikumi_state::memory::Root>,
    /// whether each tier the build hands copies to runs programs, read beside the build.
    tiers_read: shikumi_parallel::Started<BTreeMap<PathBuf, bool>>,
}

/// what a build works out from what it made, between the engine's return and the hand-over to
/// the worktree's owner.
#[derive(Debug)]
struct HandedBack {
    projected: Result<(), RustError>,
    host_variables: Vec<HostVariable>,
    executables: Vec<Built>,
    installed: Option<shikumi_trace::Installed>,
    warnings: Vec<String>,
}

/// the project model where `made` asks for one, the caller's variables its programs read, and its
/// executables, installed where they can be. each step is a span on `chain`, the build's, the
/// install beside the others, and the work after them all is `results`. everything outside the
/// build that names an output the cache is home to names its stable name, made here for each such
/// output, so a path an editor or a person holds never comes to mean other bytes.
async fn hand_back(made: Made<'_>, (trace, chain): (&Trace, &mut Chain)) -> HandedBack {
    let Made {
        plan,
        dir,
        outputs,
        cached,
        cache,
        rust_project,
        toolchain,
        memory,
        tiers_read,
    } = made;
    let outputs = Arc::new(outputs);
    // the rows of the outputs a person or an editor is given, the executables' and every one
    // where the project model names them, and where every cached output's bytes are. each grows
    // with the build, so it's worked out on the pool.
    let preparing = shikumi_parallel::run({
        let (plan, outputs, cached, cache) =
            (plan.clone(), outputs.clone(), cached.clone(), cache.clone());
        let every = rust_project.is_some();
        move || {
            let given: BTreeSet<&StorePath> = plan
                .executables()
                .map(|executable| &outputs[executable.unit])
                .chain(outputs.iter().filter(|_| every))
                .filter(|output| cached.contains_key(*output))
                .collect();
            let rows: Vec<shikumi_cache::Cached> = given
                .into_iter()
                .map(|output| cached[output].clone())
                .collect();
            let copies: BTreeMap<StorePath, PathBuf> = cached
                .iter()
                .map(|(path, row)| (path.clone(), row.copy(&cache.dir)))
                .collect();
            let tiers: BTreeMap<StorePath, PathBuf> = cached
                .iter()
                .map(|(path, row)| (path.clone(), cache.tier_of(row)))
                .collect();
            (rows, copies, tiers)
        }
    });
    let (rows, copies, tiers) = preparing.await;
    let naming = {
        let cache = cache.dir.clone();
        shikumi_parallel::batch::side_by_side(rows, install_width(), move |row| {
            shikumi_cache::name(&cache, &row)
                .map(|named| (row.path.clone(), named))
                .map_err(|error| format!("naming {} in the cache: {error}", row.path))
        })
    };
    let (mut names, mut warnings) = (BTreeMap::new(), Vec::new());
    for named in trace.time_step(chain, Step::Naming, None, naming).await {
        match named {
            Ok((path, named)) => {
                names.insert(path, named);
            }
            Err(warning) => warnings.push(warning),
        }
    }
    let names = Arc::new(names);
    // what a step reads of an output is read where its bytes are. that's the cache's copy for one
    // the cache is home to, the store otherwise.
    let copies = Arc::new(copies);
    let on_disk = {
        let (copies, dir) = (copies.clone(), dir.clone());
        move |path: &Path| located(&dir, &copies, path)
    };
    let bin = bin_dir(plan.root());
    let mut installed_on = chain.clone();
    let installing = async {
        let mut read = match tiers_read.await {
            Ok(read) => read,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        };
        // a front copy outside the build's handed sides is a tier of its own, which nothing read
        // beside the build. only such a tier is read here, on a blocking thread.
        let unread = unread_tiers(plan.executables(), (&outputs, &tiers), &read);
        if !unread.is_empty() {
            let stray = shikumi_parallel::blocking(move || {
                unread
                    .into_iter()
                    .map(|tier| {
                        let runs = shikumi_state::memory::executes_on(&tier).unwrap_or(true);
                        (tier, runs)
                    })
                    .collect::<Vec<_>>()
            });
            read.extend(stray.await);
        }
        let listing = listed(
            plan.executables(),
            (&outputs, &names, &tiers),
            &bin,
            |tier| read.get(tier).copied().unwrap_or(true),
        );
        let installed = install_all(listing, install_width());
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
                    let (names, copies, on_disk) = (names.clone(), copies.clone(), on_disk.clone());
                    let path = path.to_owned();
                    move || {
                        let (dylibs, warnings) =
                            crate::place_proc_macros(&plan, &outputs, (&names, &copies), |copy| {
                                shikumi_state::memory::executes_on(copy).unwrap_or(true)
                            });
                        let named =
                            |output: &StorePath| match dylibs.get(output).or(names.get(output)) {
                                Some(named) => named.to_string_lossy().into_owned(),
                                None => dir.display(output),
                            };
                        let project = crate::rust_project(
                            &plan,
                            &outputs,
                            (&sysroot, &library),
                            named,
                            |path| std::fs::read_to_string(on_disk(path)),
                        )?;
                        let mut json = serde_json::to_string_pretty(&project)
                            .expect("a JSON value serializes");
                        json.push('\n');
                        std::fs::write(&path, json).map_err(RustError::io(&path))?;
                        Ok(warnings)
                    }
                });
                trace
                    .time_step(chain, Step::ProjectModel, None, modelling)
                    .await
            }
            None => Ok(Vec::new()),
        };
        // the plan reads each run's directives off disk, small files read one at a time. the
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
        (projected, host_variables)
    };
    let ((installed, installed_warnings), (projected, host_variables)) =
        tokio::join!(installing, ending);
    warnings.extend(installed_warnings);
    let projected = projected.map(|copied| warnings.extend(copied));
    chain.join(&installed_on);
    let installed_at = trace.now();
    // the executables read the plan's every one, and the install's line a statfs of the memory
    // root's filesystem, so both are worked out on a blocking thread, which lets go of the maps
    // made here as it ends.
    let finding = shikumi_parallel::blocking({
        let (plan, outputs, dir, memory) =
            (plan.clone(), outputs.clone(), dir.clone(), memory.cloned());
        move || {
            let executables: Vec<Built> = plan
                .executables()
                .map(|executable| {
                    let at = bin.join(executable.package).join(executable.file);
                    let output = &outputs[executable.unit];
                    let path = if installed.contains_key(&at) {
                        at
                    } else if let Some(named) = names.get(output) {
                        named.join(executable.file)
                    } else {
                        Path::new(&dir.display(output)).join(executable.file)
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
            let line = installed_line(&installed, memory.as_ref());
            drop((names, copies, on_disk, installed));
            (executables, line)
        }
    });
    let (executables, installed) = finding.await;
    trace.step(chain, Step::Results, None, installed_at, trace.now());
    HandedBack {
        projected,
        host_variables,
        executables,
        installed,
        warnings,
    }
}

/// what a build says of a file it placed at `at` by copy rather than by a link to its stable name.
pub(crate) fn copied(at: &Path) -> String {
    format!(
        "{} is a copy: the filesystem its output is on runs no programs",
        at.display()
    )
}

/// where a worktree's executables are, by package. each is a link to the stable name of its
/// output in the cache, which the build replaces by rename only where it names another output, so
/// a program running from here keeps the file it started from.
pub(crate) fn bin_dir(root: &Path) -> PathBuf {
    shikumi_outputs::executables_dir(root)
}

/// where `path` is on disk. that's under the cache's copy for a path in an output the cache is
/// home to, and at itself otherwise.
fn located(dir: &StoreDir, copies: &BTreeMap<StorePath, PathBuf>, path: &Path) -> PathBuf {
    let Ok(inside) = path.strip_prefix(dir.as_str()) else {
        return path.to_owned();
    };
    let mut parts = inside.components();
    let Some(base) = parts.next().and_then(|base| base.as_os_str().to_str()) else {
        return path.to_owned();
    };
    match StorePath::from_base_name(base)
        .ok()
        .and_then(|output| copies.get(&output))
    {
        Some(copy) => copy.join(parts.as_path()),
        None => path.to_owned(),
    }
}

/// puts each executable of `installing` at its place under the worktree's `bin`, `width` at once,
/// as [`install`] does. it gives the places it filled, each with how, and its warnings in
/// `installing`'s order. a copy is said by name. an executable that failed is left at its stable
/// name, and fails nothing. it prunes nothing, since a place is only ever replaced, by a rename.
async fn install_all(
    installing: Vec<(PathBuf, PathBuf, bool)>,
    width: NonZeroUsize,
) -> (BTreeMap<PathBuf, Placed>, Vec<String>) {
    // each package's directory is made once, before its executables go in side by side. made by
    // each install, every one's mkdir takes the parent directory's lock before it finds the
    // directory there, and the installs queue on that lock.
    let dirs: BTreeSet<PathBuf> = installing
        .iter()
        .map(|(_, at, _)| package_dir(at).to_owned())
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
    let placed =
        shikumi_parallel::batch::side_by_side(installing, width, move |(named, at, runs)| {
            let placed = match unmade.get(package_dir(&at)) {
                Some(error) => Err(format!("making its directory: {error}")),
                None => install(&named, &at, runs).map_err(|error| error.to_string()),
            };
            placed.map(|placed| (at.clone(), placed)).map_err(|error| {
                format!(
                    "{} isn't at {}, only at its stable name: {error}",
                    named.display(),
                    at.display()
                )
            })
        })
        .await;
    let (mut installed, mut warnings) = (BTreeMap::new(), Vec::new());
    for placed in placed {
        match placed {
            Ok((at, placed)) => {
                if placed == Placed::Copied {
                    warnings.push(copied(&at));
                }
                installed.insert(at, placed);
            }
            Err(warning) => warnings.push(warning),
        }
    }
    (installed, warnings)
}

/// how [`install`] placed an executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placed {
    Linked,
    /// the place was the link already.
    Kept,
    Copied,
}

/// what the trace says of `installed`, with whether the user's memory root's filesystem runs
/// programs, which is all a copy is ever made for.
fn installed_line(
    installed: &BTreeMap<PathBuf, Placed>,
    memory: Option<&shikumi_state::memory::Root>,
) -> Option<shikumi_trace::Installed> {
    if installed.is_empty() {
        return None;
    }
    let count = |of: Placed| {
        u32::try_from(installed.values().filter(|placed| **placed == of).count())
            .unwrap_or(u32::MAX)
    };
    Some(shikumi_trace::Installed {
        linked: count(Placed::Linked),
        kept: count(Placed::Kept),
        copied: count(Placed::Copied),
        memory_runs_programs: memory
            .and_then(|root| shikumi_state::memory::executes_on(root.dir())),
    })
}

/// each of `executables` whose output is named, with where its installed path goes under `bin`
/// and whether it can run from its copy. an output the cache is home to runs where its tier's
/// filesystem runs programs, read once a tier through `runs`. any other runs from the store.
fn listed<'p>(
    executables: impl Iterator<Item = crate::plan::Executable<'p>>,
    (outputs, names, tiers): (
        &[StorePath],
        &BTreeMap<StorePath, PathBuf>,
        &BTreeMap<StorePath, PathBuf>,
    ),
    bin: &Path,
    mut runs: impl FnMut(&Path) -> bool,
) -> Vec<(PathBuf, PathBuf, bool)> {
    let mut read: BTreeMap<&Path, bool> = BTreeMap::new();
    executables
        .filter_map(|executable| {
            let output = &outputs[executable.unit];
            let named = names.get(output)?;
            let runs = tiers.get(output).is_none_or(|tier| {
                *read
                    .entry(tier.as_path())
                    .or_insert_with(|| runs(tier.as_path()))
            });
            let at = bin.join(executable.package).join(executable.file);
            Some((named.join(executable.file), at, runs))
        })
        .collect()
}

/// whether each tier `cache` hands copies to runs programs, the stable names and each side of the
/// front tier. it's one statfs each, so it's called on a blocking thread.
fn tiers_run(cache: &shikumi_engine::Cache) -> BTreeMap<PathBuf, bool> {
    std::iter::once(cache.dir.names())
        .chain(std::iter::once(cache.handed.dir.clone()))
        .chain(cache.handed.disk.clone())
        .map(|tier| {
            let runs = shikumi_state::memory::executes_on(&tier).unwrap_or(true);
            (tier, runs)
        })
        .collect()
}

/// the tiers [`listed`] asks of for `executables` that `read` holds no answer for.
fn unread_tiers<'p>(
    executables: impl Iterator<Item = crate::plan::Executable<'p>>,
    (outputs, tiers): (&[StorePath], &BTreeMap<StorePath, PathBuf>),
    read: &BTreeMap<PathBuf, bool>,
) -> BTreeSet<PathBuf> {
    executables
        .filter_map(|executable| tiers.get(&outputs[executable.unit]))
        .filter(|tier| !read.contains_key(*tier))
        .cloned()
        .collect()
}

/// how many executables go in at once, the process's limit on its cores, `--cores`. each link or
/// copy is the kernel's work, waiting on nothing of the others'.
fn install_width() -> NonZeroUsize {
    NonZeroUsize::new(shikumi_parallel::threads()).unwrap_or(NonZeroUsize::MIN)
}

/// puts the executable `named`, a file under its output's stable name, at `at`. it's a link to
/// it, or a copy where `runs` says the filesystem behind the name runs no programs. either is made
/// under a temporary name beside it and renamed over whatever an earlier build left there, never
/// written in place. a place that's already the link to `named`, or the copy of it an earlier
/// build made and nothing has changed since, is left as it is.
pub(crate) fn install(named: &Path, at: &Path, runs: bool) -> std::io::Result<Placed> {
    if runs && std::fs::read_link(at).is_ok_and(|target| target == named) {
        return Ok(Placed::Kept);
    }
    if !runs && copied_from(at).is_some_and(|from| from == named) {
        return Ok(Placed::Kept);
    }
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
    if runs {
        std::os::unix::fs::symlink(named, &temporary)?;
    } else {
        std::fs::copy(named, &temporary)?;
    }
    std::fs::rename(&temporary, at)?;
    if runs {
        return Ok(Placed::Linked);
    }
    record_copy(named, at)?;
    Ok(Placed::Copied)
}

/// the record beside a copied place of which stable name it was copied from and how the place
/// statted once copied. a stable name is its output's content address, so a place that still
/// stats as its copy did holds that output's bytes.
fn copy_record(at: &Path) -> PathBuf {
    let file = at
        .file_name()
        .expect("an executable's place names its file")
        .to_string_lossy();
    package_dir(at).join(format!(".{file}.copied"))
}

/// how a place stats, as its copy's record keeps it. any write or replacement moves one of these.
fn place_stats(at: &Path) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(at)?;
    Ok(format!(
        "{} {} {} {} {}",
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

/// writes `at`'s copy record, naming `named`, by a rename, so a reader never sees half of one.
fn record_copy(named: &Path, at: &Path) -> std::io::Result<()> {
    let record = copy_record(at);
    let temporary = record.with_extension(format!("copied-{}", std::process::id()));
    std::fs::write(
        &temporary,
        format!("{}\n{}\n", named.display(), place_stats(at)?),
    )?;
    std::fs::rename(&temporary, &record)
}

/// the stable name the copy at `at` was made from, if its record says so and the place still
/// stats as it did once copied.
fn copied_from(at: &Path) -> Option<PathBuf> {
    let record = std::fs::read_to_string(copy_record(at)).ok()?;
    let (from, stats) = record.split_once('\n')?;
    (stats.trim_end() == place_stats(at).ok()?).then(|| PathBuf::from(from))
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
    /// the user's memory root the build was placed in, where there is one.
    memory: Option<&'a shikumi_state::memory::Root>,
}

/// hands the worktree's ingest owner what the build left it, the paths it left pending and its
/// runs' keeps, and returns without waiting for it. it starts `shikumi ingest` for the worktree
/// detached, handing it across its exec everything the build holds for it, so nothing the build
/// held is let go before the owner holds it.
///
/// where it can't hand all of that over, as over `ssh-ng`, whose connections aren't sockets to
/// hand on, or can't start the owner, the build does the owner's work itself and waits for it.
/// that keeps the same promise, slower.
async fn hand_to_owner(
    request: &Request,
    handing: Handing<'_>,
    (keeps, hold): (
        Vec<shikumi_engine::HandedKeep>,
        &shikumi_transport::WorkerHold,
    ),
    (trace, chain): (&Arc<Trace>, &mut Chain),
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
                start_owner(program, args, log, handed, (trace.as_ref(), chain)).await
            }
            Err(error) => Err(std::io::Error::other(error.to_string())),
        };
        match started {
            // the owner holds each key's lock and each connection through its own copies now.
            // the build's own copies of the keys' locks close on a blocking thread, a close each,
            // hundreds at a large build's end.
            Ok(()) => {
                let_go(keeps).await;
                return Ok(Owned::Started);
            }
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
    let mut owner = shikumi_engine::Owner::hold(
        handing.store.clone(),
        handing.database.clone(),
        StoreDir::default(),
        handing.generations.dir(),
        shikumi_transport::WorkerHold::default(),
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
    let removed = remove_here(handing.root, handing.memory).await;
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
    /// the build did the owner's work itself. `reused` counts the work products the sessions it
    /// kept for its runs reused.
    Here {
        warning: Option<String>,
        reused: usize,
        generation: Option<Generation>,
    },
}

/// what a build hands the owner it starts across its exec. `running` is the worktree's running
/// lock, which becomes its stdin, and `sockets` the connections that hold the build's temporary
/// roots.
struct Handed<'a> {
    running: std::fs::File,
    keeps: &'a [shikumi_engine::HandedKeep],
    sockets: Vec<std::os::fd::OwnedFd>,
}

/// starts the owner in a session of its own, so the terminal's Ctrl-C to the build doesn't reach
/// it, with its output going to `log`, and goes on without waiting for it. the start is on the
/// build's path, so it's a step of the build's on `chain`.
///
/// `handed` reaches it at the descriptors it has here, which its arguments name, with the keeps'
/// locks named through the file of keeps. the child clears close-on-exec on exactly those and
/// moves none, so nothing std opened to spawn it, such as the pipe a failed exec is reported on,
/// is ever overwritten.
async fn start_owner(
    program: &Path,
    args: crate::cli::IngestArgs,
    log: PathBuf,
    handed: Handed<'_>,
    (trace, chain): (&Trace, &mut Chain),
) -> std::io::Result<()> {
    trace
        .time_step(
            chain,
            Step::OwnerStart,
            None,
            spawn_owner(program, args, log, handed),
        )
        .await
}

/// [`start_owner`]'s work, which its step times.
async fn spawn_owner(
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
        .flat_map(|keep| keep.locks().map(|lock| lock.as_raw_fd()))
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
    let mut command = shikumi_descriptors::setting_its_own_limit(
        program,
        shikumi_descriptors::SetsItsOwnLimit::Ingest,
    );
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
    let spawning = shikumi_parallel::process::spawn(command, OnDrop::Leave);
    spawning.await.map(drop)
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
    memory: Option<&shikumi_state::memory::Root>,
    generations: &Generations,
) -> Option<String> {
    let Some(program) = owner else {
        return remove_here(root, memory).await;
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
    // the remover holds the worktree's running lock from before the build returns. the build
    // takes the share and hands the open lock to the child as its stdin, so a wait for the owners
    // can't slip in before the child would have taken it itself.
    let running = match shikumi_engine::running(generations).await {
        Ok(running) => running.into_file(),
        Err(_) => return remove_here(root, memory).await,
    };
    let opened = owner_log(generations.dir());
    let started = match shikumi_parallel::blocking(move || open_log(&opened)).await {
        // the child goes on alone. the runtime reaps it once it ends, or init does once the build
        // has exited.
        Ok(log) => {
            let mut remover = shikumi_descriptors::setting_its_own_limit(
                program,
                shikumi_descriptors::SetsItsOwnLimit::Ingest,
            );
            remover
                .arg(crate::cli::INGEST)
                .args(args.args())
                .stdin(running)
                .stdout(std::process::Stdio::null())
                .stderr(log)
                .process_group(0);
            shikumi_parallel::process::spawn(remover, OnDrop::Leave)
                .await
                .map(drop)
        }
        Err(error) => Err(error),
    };
    match started {
        Ok(()) => None,
        Err(_) => remove_here(root, memory).await,
    }
}

/// removes what builds of the worktree at `root` set aside, in this process, as a build that
/// can't hand it to an owner does. what it couldn't remove waits for the next remover, and comes
/// back as a warning.
async fn remove_here(root: &Path, memory: Option<&shikumi_state::memory::Root>) -> Option<String> {
    let parents = set_aside_in(root, memory);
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

/// every directory a build of the worktree at `root` sets trees aside in for a remover:
///
/// - its sessions directory in the user's cache, where a seed or a bound sets aside a slot it
///   refuses or lets go;
/// - its roots directory, where it sets aside a sessions directory it finds there;
/// - each engine work directory under the user's state, on disk and in the memory root `memory`,
///   where a build that returned sets its run directories aside.
pub(crate) fn set_aside_in(
    root: &Path,
    memory: Option<&shikumi_state::memory::Root>,
) -> Vec<PathBuf> {
    let roots = Generations::for_worktree(root, NonZeroUsize::MIN)
        .dir()
        .to_owned();
    let mut parents = vec![roots];
    if let Ok(cache) = shikumi_cache::CacheDir::for_user() {
        parents.push(sessions_of(&cache, root).dir);
    }
    if let Ok(state) = StateDir::for_user() {
        parents.extend(
            shikumi_state::memory::every_work(memory, &state)
                .into_iter()
                .map(|work| work.engine),
        );
    }
    parents
}

/// places a build under `state`, in the memory root if there is one, holding the user's build
/// lock `building`, a wait for the root's own lock recorded in `waits`.
async fn place(
    (root, building): (
        Option<shikumi_state::memory::Root>,
        shikumi_state::locks::Building,
    ),
    state: StateDir,
    waits: &shikumi_trace::Waits,
) -> Result<shikumi_state::memory::Placed, RustError> {
    let (at, on_wait) = (state.root().to_owned(), waits.on_wait());
    shikumi_parallel::blocking(move || {
        shikumi_state::memory::place((root.as_ref(), building), &state, on_wait)
    })
    .await
    .map_err(|source| RustError::State(shikumi_state::StateError::Io { path: at, source }))
}

/// the cache the engine fills for a build placed at `work`: the user's cache directory and the
/// front tier handed beside the engine's work directories.
fn engine_cache(
    cache: &shikumi_cache::CacheDir,
    work: &shikumi_state::memory::Work,
    locks: &shikumi_state::locks::Locks,
) -> shikumi_engine::Cache {
    shikumi_engine::Cache {
        dir: cache.clone(),
        handed: work_place(work, |dirs| &dirs.handed),
        locks: locks.clone(),
    }
}

/// the locks of the user whose state is in `state` and whose memory root is `root`.
pub(crate) fn locks(
    state: &StateDir,
    root: Option<&shikumi_state::memory::Root>,
) -> Result<shikumi_state::locks::Locks, RustError> {
    let caches = shikumi_state::cache_home()
        .ok_or(RustError::State(
            shikumi_state::StateError::NoCacheDirectory,
        ))?
        .join("shikumi");
    Ok(shikumi_state::locks::Locks::of(state, root, &caches))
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

/// where a build's work was, and why, for its trace. that's where it was placed, and whether it
/// stopped placing runs in memory during it, or else the memory filesystem filled. a drained build
/// has filled too, so that's read first.
fn memory_of(
    work: &shikumi_state::memory::Work,
    (filled, drained): (bool, Option<shikumi_engine::Drained>),
) -> shikumi_trace::Memory {
    use shikumi_engine::Drained;
    use shikumi_state::memory::Work;
    use shikumi_trace::Memory;
    match work {
        Work::InMemory { .. } if drained == Some(Drained::Unread) => Memory::Unread,
        Work::InMemory { .. } if drained == Some(Drained::Reserve) => Memory::Drained,
        Work::InMemory { .. } if filled => Memory::Filled,
        Work::InMemory { .. } => Memory::Used,
        Work::Short(_) => Memory::Short,
        Work::Unread(_) => Memory::Unread,
        Work::NoRoot(_) => Memory::NoFilesystem,
    }
}

/// the build line's reading of the daemon processes that served `store`'s connections, a step of
/// `chain`'s own, for a trace its process keeps. none for one it doesn't, which reads nothing of
/// /proc.
pub(crate) async fn daemon_line(
    trace: &Trace,
    chain: &mut shikumi_trace::Chain,
    store: &WorkerStore,
) -> Option<Box<shikumi_trace::Daemon>> {
    if !trace.kept() {
        return None;
    }
    let connections = trace
        .time_step(chain, Step::DaemonRead, None, store.connections())
        .await;
    Some(Box::new(daemon_of(trace, connections)))
}

fn daemon_of(trace: &Trace, connections: shikumi_transport::Connections) -> shikumi_trace::Daemon {
    shikumi_trace::Daemon {
        open: connections.open,
        found: connections.found,
        other_form: connections.other_form,
        unread: u32::try_from(connections.unread.len()).unwrap_or(u32::MAX),
        unread_reads: connections
            .unread
            .iter()
            .map(|unread| shikumi_trace::UnreadRead {
                pid: unread.pid,
                read: unread.read,
                // a read that failed without a word still says which read it was.
                error: shikumi_contract::Text::new(unread.error.as_str()).unwrap_or_else(|_| {
                    shikumi_contract::Text::new("no error given").expect("the text isn't blank")
                }),
            })
            .collect(),
        class: connections.class,
        connections: connections
            .opened
            .into_iter()
            .map(|opened| shikumi_trace::DaemonConnection {
                began_ns: trace.since_start(opened.began_ns),
                connected_ns: trace.since_start(opened.connected_ns),
                greeted_ns: trace.since_start(opened.greeted_ns),
                served: opened.served.map(|served| shikumi_trace::ServingProcess {
                    pid: served.pid,
                    started: shikumi_trace::Interval {
                        start_ns: trace.since_start(served.started_ns.0),
                        end_ns: trace.since_start(served.started_ns.1),
                    },
                    on_cpu_ns: served.on_cpu_ns,
                    run_delay_ns: served.run_delay_ns,
                    class: served.class,
                }),
            })
            .collect(),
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

shikumi_closed::closed_set! {
    /// the run a trace of an ingest owner's work comes from, which names it beside the build's.
    pub enum OwnerTrace {
        /// the owner a build started, `.ingest` after the build's trace.
        Started,
        /// a wait for the owner, which does its work if none is at it, `.wait` after the build's.
        Waited,
    }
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
/// the store waits on this one rather than opening again. dropping it ends the task where it is,
/// so a greet still unanswered is cut off and its connection closed.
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

/// runs `building`, the build's setup and its engine's build, beside `register`, the worktree's
/// registration, which the engine's roots wait for on their own. planning never waits for the
/// registration's commit.
async fn beside_registration<T>(
    register: impl Future<Output = Result<(), RustError>>,
    building: impl Future<Output = Result<T, RustError>>,
) -> Result<T, RustError> {
    let (registered, built) = tokio::join!(register, building);
    let built = built?;
    registered?;
    Ok(built)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    // the state database a build or an owner opens for its trace records each sleep of a write
    // held up by another command's as a wait on the database, so an owner's record says how long
    // it waited for SQLite's write lock.
    #[test]
    fn a_traced_database_names_its_waits_for_the_write_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite");
        let holder = Database::open(&path).unwrap();
        let trace = Trace::start();
        // the holder keeps the lock until the waiter has slept once on it, so the waiter's wait
        // is recorded whatever either thread's start costs.
        let (slept, asleep) = std::sync::mpsc::channel::<()>();
        let slept = std::sync::Mutex::new(slept);
        let recorded = recording(&trace);
        let contention: shikumi_state::Contention = Arc::new(move |busy| {
            let woke = matches!(busy, shikumi_state::Busy::Slept { .. });
            recorded(busy);
            if woke {
                let _ = slept.lock().unwrap().send(());
            }
        });
        let waiter = Database::open_with(&path, Some(contention)).unwrap();
        std::thread::scope(|scope| {
            let (holding, held) = std::sync::mpsc::channel();
            scope.spawn(move || {
                holder
                    .write(move |_| {
                        holding.send(()).unwrap();
                        asleep.recv().unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            held.recv().unwrap();
            waiter.write(|_| Ok(())).unwrap();
        });
        let waited: u64 = trace
            .finish()
            .unwrap()
            .waits
            .iter()
            .filter(|wait| wait.kind() == shikumi_trace::WaitKind::Database)
            .map(|wait| wait.ended_ns() - wait.began_ns())
            .sum();
        assert!(
            waited > 0,
            "the write's wait for the lock, held until it slept once, recorded no wait"
        );
    }

    // whether a copy's filesystem runs programs is read once a tier, however many executables'
    // copies are in it: four in the front tier and one at the stable names make two readings, and
    // an output the cache isn't home to makes none and runs from the store.
    #[test]
    fn a_listing_reads_each_tier_s_filesystem_once() {
        let output = |n: usize| {
            StorePath::from_base_name(&format!("{n:0>32}-out{n}")).expect("a store path")
        };
        let outputs: Vec<StorePath> = (0..6).map(output).collect();
        let names: BTreeMap<StorePath, PathBuf> = outputs
            .iter()
            .map(|path| (path.clone(), PathBuf::from("/named").join(path.base_name())))
            .collect();
        let (front, named) = (PathBuf::from("/handed"), PathBuf::from("/cache/named"));
        let tiers: BTreeMap<StorePath, PathBuf> = outputs[..5]
            .iter()
            .enumerate()
            .map(|(n, path)| (path.clone(), if n < 4 { &front } else { &named }.clone()))
            .collect();
        let executables = (0..6).map(|unit| crate::plan::Executable {
            unit,
            test: false,
            package: "p",
            directory: Path::new("/p"),
            target: "t",
            file: "t",
        });
        let mut read = Vec::new();
        let listed = listed(
            executables,
            (&outputs, &names, &tiers),
            Path::new("/bin"),
            |tier| {
                read.push(tier.to_owned());
                tier != front
            },
        );
        read.sort();
        assert_eq!(read, [named.clone(), front.clone()], "{read:?}");
        let runs: Vec<bool> = listed.iter().map(|(_, _, runs)| *runs).collect();
        assert_eq!(runs, [false, false, false, false, true, true]);
    }

    // the install reads at its end only a tier the build didn't read beside it: the stable names
    // and the front tier's sides are read once the build is placed, so of executables in those
    // and in a front copy outside both sides, only that last tier is left.
    #[test]
    fn the_install_reads_only_tiers_the_build_didn_t_read_beside_it() {
        let output = |n: usize| {
            StorePath::from_base_name(&format!("{n:0>32}-out{n}")).expect("a store path")
        };
        let outputs: Vec<StorePath> = (0..4).map(output).collect();
        let (front, named, stray) = (
            PathBuf::from("/handed"),
            PathBuf::from("/cache/named"),
            PathBuf::from("/elsewhere/handed"),
        );
        let tiers: BTreeMap<StorePath, PathBuf> = [&front, &front, &named, &stray]
            .into_iter()
            .zip(&outputs)
            .map(|(tier, path)| (path.clone(), tier.clone()))
            .collect();
        let read: BTreeMap<PathBuf, bool> = [(front.clone(), false), (named.clone(), true)].into();
        let executables = (0..4).map(|unit| crate::plan::Executable {
            unit,
            test: false,
            package: "p",
            directory: Path::new("/p"),
            target: "t",
            file: "t",
        });
        let unread = unread_tiers(executables, (&outputs, &tiers), &read);
        assert_eq!(unread, BTreeSet::from([stray]), "{unread:?}");
    }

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

    /// how long a test waits for something the code under test has to do before calling it hung:
    /// far past what any load makes it take, so the wait fails only when it would never come.
    const HANG: Duration = Duration::from_secs(30);

    /// waits up to [`HANG`] for `count` to reach `want`, and says whether it did.
    async fn reaches(count: &std::sync::atomic::AtomicUsize, want: usize) -> bool {
        let deadline = tokio::time::Instant::now() + HANG;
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
            // the three a build takes first, two for operations, one of which its hold keeps, and
            // one for its NAR reads. the rest of the pool opens only once those are answered.
            let opens = 3;
            let planned = tokio::time::timeout(HANG, async {
                tokio::time::sleep(Duration::from_millis(20)).await;
            })
            .await;
            assert!(planned.is_ok(), "planning waited on the greet");
            assert!(
                reaches(&taken, opens).await,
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
                opens,
                "the step that asked opened connections of its own"
            );
        });
    }

    // a build that keeps no trace reads nothing of the daemon's processes and has no line for
    // them, and one that keeps a trace reads them as a step of its own: of the two, one step.
    #[test]
    fn a_build_with_no_trace_reads_none_of_the_daemon_s_processes() {
        let directory = tempfile::tempdir().unwrap();
        let (socket, taken, _) = silent_daemon(directory.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let store = worker_store(socket);
            let trace = Trace::start();
            let _opening = Opening::start(store.clone(), Arc::new(Trace::start()));
            assert!(reaches(&taken, 3).await, "the build opened no connections");
            let mut chain = shikumi_trace::Chain::start();
            assert_eq!(daemon_line(&trace, &mut chain, &store).await, None);
            trace.keep();
            assert!(daemon_line(&trace, &mut chain, &store).await.is_some());
            let read = trace.finish().unwrap();
            assert_eq!(
                read.spans
                    .iter()
                    .filter(|span| span.step() == Step::DaemonRead)
                    .count(),
                1,
                "the read isn't a step of its own: {:?}",
                read.spans
            );
        });
    }

    // a build that never asks the store ends without waiting on a greet the daemon is slow to
    // answer, and keeps none of the connections it opened. the daemon never answers, so an end
    // that waited on the greet would never come: the build runs on a thread of its own, and this
    // one waits for its end no longer than [`HANG`].
    #[test]
    fn a_build_that_needs_no_store_finishes_without_waiting_on_a_slow_greet() {
        use std::sync::atomic::Ordering;
        let directory = tempfile::tempdir().unwrap();
        let (socket, taken, closed) = silent_daemon(directory.path());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (ended, ending) = std::sync::mpsc::channel();
        let building = std::thread::spawn(move || {
            runtime.block_on(async {
                let store = worker_store(socket);
                let opening = Opening::start(store, Arc::new(Trace::start()));
                assert!(reaches(&taken, 3).await, "the build opened no connections");
                drop(opening);
                ended.send(()).unwrap();
                // the runtime goes on, as the command's does past a build, so a connection closes
                // because the build let it go, not because the process ended.
                assert!(
                    reaches(&closed, 3).await,
                    "the build kept {} of the connections it opened",
                    3 - closed.load(Ordering::SeqCst)
                );
            });
        });
        assert!(
            ending.recv_timeout(HANG).is_ok(),
            "the build's end waited on the greet the daemon never answers"
        );
        building.join().unwrap();
    }

    /// a planned one-binary package in a workspace under `directory`, with a made-up output for
    /// each unit and the binary's output in the cache's front tier as a handed one's would be.
    struct App {
        runtime: tokio::runtime::Runtime,
        dir: StoreDir,
        toolchain: Toolchain,
        plan: Arc<RustPlan>,
        outputs: Vec<StorePath>,
        cached: BTreeMap<StorePath, shikumi_cache::Cached>,
        cache: shikumi_engine::Cache,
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
            let caller = crate::Caller::current().unwrap().at(&ws);
            let boot = shikumi_stat::Boot::unknown();
            let planning = crate::plan(
                &dir,
                &toolchain,
                &cargo_toml,
                Selection::Tests,
                Choice::Edit,
                &caller,
                (&planned, &boot),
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
            let output = outputs[executable.unit].clone();
            let row = shikumi_cache::Cached {
                path: output.clone(),
                nar_hash: shikumi_derivation::Sha256::from_bytes([0; 32]),
                bytes: 0,
                references: Vec::new(),
                stats: shikumi_cache::CopyStats::of(&staged).unwrap(),
                front: Some(staged),
            };
            let cached = BTreeMap::from([(output, row)]);
            Self {
                runtime,
                dir,
                toolchain,
                plan,
                outputs,
                cached,
                cache: shikumi_engine::Cache {
                    dir: shikumi_cache::CacheDir::new(directory.join("cache")),
                    handed: shikumi_engine::WorkPlace::on_disk(directory.join("handed")),
                    locks: shikumi_state::locks::Locks::at(&directory.join("locks")),
                },
                installed,
            }
        }

        fn made<'a>(
            &'a self,
            cached: &BTreeMap<StorePath, shikumi_cache::Cached>,
            rust_project: Option<&'a Path>,
        ) -> Made<'a> {
            let cached = Arc::new(cached.clone());
            // the build starts its tiers' reading as it's placed. here it starts as the build is
            // handed.
            let _entered = self.runtime.enter();
            let tiers_read = shikumi_parallel::start_blocking({
                let cache = self.cache.clone();
                move || tiers_run(&cache)
            });
            Made {
                plan: &self.plan,
                dir: &self.dir,
                outputs: self.outputs.clone(),
                cached,
                cache: &self.cache,
                rust_project,
                toolchain: &self.toolchain,
                memory: None,
                tiers_read,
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
    // work is a span on its chain: the model and the caller's variables one after the other, the
    // install beside them, and the results after all of them. that holds for a build that writes
    // the project model and installs an executable from the cache, and for one that does neither.
    #[test]
    fn a_build_s_work_after_the_engine_returns_is_spans_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let app = App::new(directory.path());
        let model = directory.path().join("rust-project.json");
        let both = [
            Step::Naming,
            Step::ProjectModel,
            Step::CallerVariables,
            Step::Install,
            Step::Results,
        ];
        let neither = [
            Step::Naming,
            Step::CallerVariables,
            Step::Install,
            Step::Results,
        ];
        let empty = BTreeMap::new();
        let builds = [
            (&app.cached, Some(model.as_path()), &both[..]),
            (&empty, None, &neither[..]),
        ];
        for (cached, rust_project, steps) in builds {
            let trace = Trace::start();
            let mut chain = Chain::start();
            let made = app.made(cached, rust_project);
            let back = app.runtime.block_on(hand_back(made, (&trace, &mut chain)));
            assert!(back.projected.is_ok(), "{:?}", back.projected);
            assert!(
                rust_project.is_none_or(Path::exists),
                "the model wasn't written"
            );
            let placed = back
                .executables
                .iter()
                .any(|built| built.path == app.installed);
            assert_eq!(placed, !cached.is_empty(), "{:?}", back.executables);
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

    // the hand-back's work that grows with the build runs off the runtime's thread: the rows it
    // names and where every cached output's bytes are, the statfs of a tier nothing read beside
    // the build, and the executables with the install's line. each is a job from its own call,
    // and a hand-back's trace has at most one job from each.
    #[test]
    fn the_hand_back_s_work_over_every_output_runs_in_jobs_off_the_runtime_s_thread() {
        let directory = tempfile::tempdir().unwrap();
        let app = App::new(directory.path());
        let trace = Arc::new(Trace::start());
        let mut chain = Chain::start();
        let made = app.made(&app.cached, None);
        app.runtime
            .block_on(trace.watched(hand_back(made, (&*trace, &mut chain))));
        let waits = trace.finish().unwrap().waits;
        let source = include_str!("build.rs");
        let found: Vec<(&str, usize)> = ["let preparing =", "let stray =", "let finding ="]
            .into_iter()
            .map(|call| {
                let line = shikumi_testing::job_line_of(source, call);
                (call, jobs_at(&waits, "crates/rust/src/build.rs", line))
            })
            .collect();
        assert!(
            found.iter().all(|(_, jobs)| *jobs <= 1),
            "one made more than one job from its own call: {found:?}"
        );
    }

    // the build line's sums over every unit and its names of what the build handed the cache run
    // off the runtime's thread, as a job from their own call, and a trace has at most one job
    // from it.
    #[test]
    fn a_build_line_s_sums_over_every_unit_are_a_job_off_the_runtime_s_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        runtime.block_on(trace.watched(summed(
            Vec::new(),
            (Arc::new(BTreeMap::new()), Vec::new()),
            StoreDir::default(),
        )));
        let waits = trace.finish().unwrap().waits;
        let line = shikumi_testing::job_line_of(include_str!("build.rs"), "let summing =");
        let jobs = jobs_at(&waits, "crates/rust/src/build.rs", line);
        assert!(jobs <= 1, "the sums made {jobs} jobs from build.rs:{line}");
    }

    // an output an earlier build handed over, whose copy no owner has landed yet, is named as
    // waiting, never as this build's own. one that has landed is named by neither.
    #[test]
    fn a_build_line_tells_what_it_handed_over_from_what_was_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("copy");
        std::fs::write(&copy, "x").unwrap();
        let stats = shikumi_cache::CopyStats::of(&copy).unwrap();
        let row = |name: &str, front: Option<PathBuf>| {
            let base = format!("00000000000000000000000000000000-{name}");
            let path = StorePath::from_base_name(&base).unwrap();
            let row = shikumi_cache::Cached {
                path: path.clone(),
                nar_hash: shikumi_derivation::Sha256::from_bytes([1; 32]),
                bytes: 1,
                references: Vec::new(),
                stats: stats.clone(),
                front,
            };
            (path, row)
        };
        let rows = [
            row("landed", None),
            row("made", Some(copy.clone())),
            row("waiting", Some(copy.clone())),
        ];
        let made = vec![rows[1].0.clone()];
        let dir = StoreDir::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let summed = runtime.block_on(summed(
            Vec::new(),
            (Arc::new(BTreeMap::from(rows.clone())), made),
            dir.clone(),
        ));
        assert_eq!(summed.handed, [dir.display(&rows[1].0)]);
        assert_eq!(summed.waiting, [dir.display(&rows[2].0)]);
    }

    // a build tells its user how many outputs it handed the cache by the engine's count. here
    // that's two, beside one row still in the front tier that an earlier build left, so a count of
    // the rows says one, and a count of the rows once they're taken out says none.
    #[test]
    fn a_report_says_how_many_outputs_the_build_handed_the_cache() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("found");
        std::fs::write(&copy, "x").unwrap();
        let path = StorePath::from_base_name("00000000000000000000000000000000-found").unwrap();
        let found = shikumi_cache::Cached {
            path: path.clone(),
            nar_hash: shikumi_derivation::Sha256::from_bytes([1; 32]),
            bytes: 1,
            references: Vec::new(),
            stats: shikumi_cache::CopyStats::of(&copy).unwrap(),
            front: Some(copy),
        };
        let mut built = shikumi_engine::Built {
            units: Vec::new(),
            asked: shikumi_engine::Asked::Store(None),
            source_bytes: 0,
            rooted_by: RootedBy::Nothing,
            cached: BTreeMap::from([(path, found)]),
            handed: ["made", "also-made"]
                .map(|name| {
                    let base = format!("00000000000000000000000000000000-{name}");
                    StorePath::from_base_name(&base).unwrap()
                })
                .into(),
            seeds: shikumi_engine::Seeds::default(),
            filled: false,
            drained: None,
            reused: 0,
            warnings: Vec::new(),
            unwatched: None,
            printed: Vec::new(),
            irreproducible: Vec::new(),
            chain: Chain::start(),
            hold: (),
            spent: shikumi_engine::Spent::default(),
        };
        let report = reported(
            &mut built,
            &[],
            Beyond {
                fallback: None,
                executor: Executor::OwnedSandbox,
                planning: Planned::Cached,
                ran: 0,
                output_bytes: 0,
                generation: None,
                seeding: Seeding::Supported,
                warnings: Vec::new(),
                host_variables: Vec::new(),
                reused: 0,
                owner_keeps: 0,
                executables: Vec::new(),
            },
        );
        let mut said = Vec::new();
        crate::cli::say(&report, &mut Vec::new(), &mut said).unwrap();
        let said = String::from_utf8(said).unwrap();
        assert!(said.contains("; 2 outputs handed to the cache"), "{said}");
    }

    // a program running from its stable place in the worktree goes on running when the next
    // build puts a new one there: the new link is made beside it and renamed over it, never
    // written in place, so the running program keeps the file it started from.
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
        install(&first, &at, true).unwrap();
        let mut running = std::process::Command::new(&at).arg("2").spawn().unwrap();
        install(&second, &at, true)
            .unwrap_or_else(|error| panic!("the next build couldn't replace it: {error}"));
        let ended = running.wait().unwrap();
        assert!(
            ended.success(),
            "the running program was disturbed: {ended}"
        );
        assert_eq!(std::fs::read(&at).unwrap(), std::fs::read(&second).unwrap());
    }

    // where the memory filesystem runs no programs, a place that holds the copy an earlier build
    // made of the same stable name is kept, so a no-op copies nothing. a place changed since, or
    // copied from another name, is copied again.
    #[test]
    fn a_copy_of_the_same_stable_name_is_kept_and_a_changed_one_copied_again() {
        let directory = tempfile::tempdir().unwrap();
        let named = |name: &str, bytes: &str| {
            let named = directory.path().join(name);
            std::fs::write(&named, bytes).unwrap();
            named
        };
        let (first, second) = (
            named("first", "#!/bin/sh\nexit 0\n"),
            named("second", "#!/bin/sh\nexit 1\n"),
        );
        let at = bin_dir(directory.path()).join("package").join("tool");
        std::fs::create_dir_all(package_dir(&at)).unwrap();
        assert_eq!(install(&first, &at, false).unwrap(), Placed::Copied);
        assert_eq!(
            install(&first, &at, false).unwrap(),
            Placed::Kept,
            "the same stable name was copied again"
        );
        std::fs::write(&at, "edited").unwrap();
        assert_eq!(install(&first, &at, false).unwrap(), Placed::Copied);
        assert_eq!(std::fs::read(&at).unwrap(), std::fs::read(&first).unwrap());
        assert_eq!(install(&second, &at, false).unwrap(), Placed::Copied);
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

    // what a build added is in the store whatever its steps' record says, so a trace that breaks
    // the trace's rules is still written, naming those paths in a failed line, and the rule it
    // broke is the build's error beside any of the build's own: whether the build failed or
    // built, whoever ran it can delete what it added.
    #[test]
    fn a_trace_that_breaks_its_rules_still_names_what_the_build_added() {
        let added = "/nix/store/00000000000000000000000000000000-a".to_owned();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for built in [
            Err(RustError::Tool {
                tool: "rustc".to_owned(),
                detail: "refused".to_owned(),
            }),
            Ok(()),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("trace.jsonl");
            let trace = Arc::new(Trace::start());
            trace.added([added.clone()]);
            // a step recorded as starting before the trace did breaks its rules.
            trace.record(
                shikumi_trace::Step::Planning,
                None,
                &[shikumi_trace::Release::Start],
                0u64,
                1u64,
            );
            let failed = built.is_err();
            let said = runtime
                .block_on(traced(&trace, Some(&path), built))
                .unwrap_err()
                .to_string();
            assert!(
                said.contains("the build's trace") && (!failed || said.contains("rustc: refused")),
                "the errors: {said}"
            );
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let lines = shikumi_trace::read(&text);
            let ended = shikumi_trace::Line::Failed(shikumi_trace::FailedLine {
                added: vec![added.clone()],
            });
            assert!(
                lines
                    .as_ref()
                    .is_ok_and(|lines| lines.last() == Some(&ended)),
                "a broken trace of a build that {} doesn't name what it added: {lines:?}",
                if failed { "failed" } else { "built" }
            );
        }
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

    /// the job waits `waits` holds from the line `line` of the file ending in `file`.
    fn jobs_at(waits: &[shikumi_trace::WaitLine], file: &str, line: u32) -> usize {
        waits
            .iter()
            .filter(|wait| {
                wait.kind() == shikumi_trace::WaitKind::Job
                    && wait
                        .site()
                        .is_some_and(|site| site.file.ends_with(file) && site.line.get() == line)
            })
            .count()
    }

    // starting the worktree's owner, whose hook makes std fork the whole build, and letting go
    // of what a build holds at its end, each run off the runtime's thread as a job of the build's
    // task from its own call, and a build's trace has at most one job from each.
    #[test]
    fn the_owner_s_start_and_what_a_build_lets_go_are_jobs_off_the_runtime_s_thread() {
        let directory = tempfile::tempdir().unwrap();
        let owner = owner_program(directory.path(), "true");
        let generations = Generations::for_worktree(directory.path(), NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let let_go_at = line!() + 15;
        let started = runtime.block_on(trace.watched(async {
            let running = shikumi_engine::running(&generations).await.unwrap();
            let handed = Handed {
                running: running.into_file(),
                keeps: &[],
                sockets: Vec::new(),
            };
            let started = start_owner(
                owner.path(),
                ingest_args(directory.path()),
                directory.path().join("ingest.log"),
                handed,
                (trace.as_ref(), &mut Chain::start()),
            )
            .await;
            let_go(vec![0u8; 1 << 20]).await;
            started
        }));
        assert!(started.is_ok(), "the owner didn't start: {started:?}");
        let waits = trace.finish().unwrap().waits;
        let source = include_str!("build.rs");
        let spawn_at = shikumi_testing::job_line_of(source, "let spawning =");
        // `let_go` names its caller's line, and its own body is the job.
        shikumi_testing::job_line_of(source, "shikumi_parallel::blocking(move || drop(value))");
        let found = [
            (
                "the owner's start",
                jobs_at(&waits, "crates/rust/src/build.rs", spawn_at),
            ),
            (
                "what the build let go",
                jobs_at(&waits, "crates/rust/src/build.rs", let_go_at),
            ),
        ];
        assert!(
            found.iter().all(|(_, jobs)| *jobs <= 1),
            "one made more than one job from its own call: {found:?}"
        );
    }

    // the owner's start is on the build's path, after its results, so it's a step of the build's
    // own, released by what came before it, which the critical path and the verdict name.
    #[test]
    fn the_owner_s_start_is_a_step_of_the_build_s() {
        let directory = tempfile::tempdir().unwrap();
        let owner = owner_program(directory.path(), "true");
        let generations = Generations::for_worktree(directory.path(), NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let trace = Trace::start();
        let started = runtime.block_on(async {
            let running = shikumi_engine::running(&generations).await.unwrap();
            let handed = Handed {
                running: running.into_file(),
                keeps: &[],
                sockets: Vec::new(),
            };
            start_owner(
                owner.path(),
                ingest_args(directory.path()),
                directory.path().join("ingest.log"),
                handed,
                (&trace, &mut Chain::start()),
            )
            .await
        });
        assert!(started.is_ok(), "the owner didn't start: {started:?}");
        let spans = trace.finish().unwrap().spans;
        assert!(
            spans.iter().any(|span| span.step() == Step::OwnerStart),
            "the owner's start is no step of the build's: {spans:?}"
        );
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
            (&Trace::start(), &mut Chain::start()),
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
                None,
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
        let lock = shikumi_state::lock::take(&lock_path, |_| {})
            .unwrap()
            .into_file();
        let values = shikumi_engine::KeepArgs {
            lock: lock.into_raw_fd(),
            keeping: None,
            at: directory.path().join(format!("{:064x}", 1)),
            sessions: directory.path().to_owned(),
            key: shikumi_derivation::Sha256::from_bytes([1; 32]),
            name: shikumi_derivation::StoreName::new("out".to_owned()).unwrap(),
            reads: PathBuf::from("reads"),
            seed: shikumi_trace::Seed::Own,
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
                (&Trace::start(), &mut Chain::start()),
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
                keeping: None,
                at: directory
                    .path()
                    .join(format!("{at:064x}{}", "s".repeat(LONG))),
                sessions: directory.path().join("s".repeat(LONG)),
                key: shikumi_derivation::Sha256::from_bytes([1; 32]),
                name: shikumi_derivation::StoreName::new("out".to_owned()).unwrap(),
                reads: PathBuf::from("r".repeat(LONG)),
                seed: shikumi_trace::Seed::Own,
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
                (&Trace::start(), &mut Chain::start()),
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
    // since the build's outputs are handed over whatever happens here. one whose place is the
    // link it would make already is left as it is, and nothing an earlier build left is pruned.
    #[test]
    fn installing_places_only_what_changed_and_a_failure_fails_nothing() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let bin = bin_dir(directory.path());
        let named = directory.path().join("named").join("tool");
        std::fs::create_dir_all(named.parent().unwrap()).unwrap();
        std::fs::write(&named, "new").unwrap();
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
        let installing = vec![
            (named.clone(), kept.clone(), true),
            (named.clone(), blocked.clone(), true),
        ];
        let (installed, warnings) =
            runtime.block_on(install_all(installing, NonZeroUsize::new(2).unwrap()));
        assert_eq!(
            installed.keys().cloned().collect::<BTreeSet<_>>(),
            BTreeSet::from([kept.clone()])
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains(&blocked.display().to_string()));
        assert_eq!(std::fs::read_link(&kept).unwrap(), named);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "new");
        assert!(old.exists(), "an earlier build's executable was pruned");
        let linked = std::fs::symlink_metadata(&kept).unwrap();
        runtime.block_on(install_all(
            vec![(named.clone(), kept.clone(), true)],
            NonZeroUsize::MIN,
        ));
        let again = std::fs::symlink_metadata(&kept).unwrap();
        assert_eq!(
            (linked.ino(), linked.ctime(), linked.ctime_nsec()),
            (again.ino(), again.ctime(), again.ctime_nsec()),
            "a place that was already the link was made again"
        );
    }

    // an executable whose output is on a filesystem that runs no programs, as a memory root
    // mounted `noexec` is, is placed by copy, and the build says so by name. one whose output's
    // filesystem runs programs is a link to its stable name.
    #[test]
    fn installing_where_programs_dont_run_copies_and_says_so() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let bin = bin_dir(directory.path());
        let named = directory.path().join("named");
        std::fs::create_dir_all(&named).unwrap();
        let installing: Vec<(PathBuf, PathBuf, bool)> = [("one", "tool"), ("two", "tests")]
            .iter()
            .map(|(package, file)| {
                let at = named.join(format!("{package}-{file}"));
                std::fs::write(&at, format!("{package} {file}")).unwrap();
                (at, bin.join(package).join(file), false)
            })
            .collect();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (installed, warnings) = runtime.block_on(install_all(
            installing.clone(),
            NonZeroUsize::new(2).unwrap(),
        ));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        for ((from, at, _), warning) in installing.iter().zip(&warnings) {
            assert_eq!(
                installed.get(at),
                Some(&Placed::Copied),
                "{} wasn't installed",
                at.display()
            );
            assert!(warning.contains("runs no programs"), "{warning}");
            let (placed, source) = (at.symlink_metadata().unwrap(), from.metadata().unwrap());
            assert!(
                placed.is_file() && placed.ino() != source.ino(),
                "{} isn't a copy of its own",
                at.display()
            );
            assert_eq!(std::fs::read(at).unwrap(), std::fs::read(from).unwrap());
        }
    }

    // a build's planning starts while its worktree's registration is held open, as by a committer
    // that hasn't run it yet, and the build still ends with the registration's outcome.
    #[test]
    fn planning_starts_while_the_worktree_s_registration_is_held_open() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let planned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (release, held) = tokio::sync::oneshot::channel::<()>();
        let register = async move {
            let _ = held.await;
            Ok(())
        };
        let building = {
            let planned = std::sync::Arc::clone(&planned);
            async move {
                planned.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }
        };
        // the registration is let go after a second, or as soon as planning has started.
        let watching = {
            let planned = std::sync::Arc::clone(&planned);
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                while !planned.load(std::sync::atomic::Ordering::SeqCst)
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                let before = planned.load(std::sync::atomic::Ordering::SeqCst);
                let _ = release.send(());
                before
            }
        };
        let (built, planned_while_held) = runtime
            .block_on(async { tokio::join!(beside_registration(register, building), watching) });
        assert!(
            planned_while_held,
            "planning waited for the worktree's registration to land"
        );
        assert!(built.is_ok());
    }
}
