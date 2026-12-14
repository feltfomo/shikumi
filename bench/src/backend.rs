//! the Rust backend measured through the product: `shikumi build` timed from outside as the Cargo
//! baseline times `cargo`. it's the one path from a real build to a record: [`row`] times a
//! [`Job`] in a [`Session`] and makes its record, which both `shikumi-bench backend` and the bar
//! take their rows from, with [`Lineage`] following which outputs a seeded run made and
//! [`Pending`] holding a row's record until the [`reference`] build its outputs are held to is in.
//!
//! what a record says comes from what the command left: its trace for the buckets, which units
//! ran and the bytes sent, and its state database for each unit's output. `shikumi-bench backend`
//! gives each build a workspace new to the store and a state directory of its own, so every unit
//! runs and no action index from another build stands in for one, and an untimed build of the same
//! workspace by the other executor, with its own state, is the reference.

use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};

use shikumi_contract::{Identifier, Sha256, Text};
use shikumi_derivation::StoreDir;
use shikumi_rust::{Selection, Toolchain};
use shikumi_sandbox::count::Counts;
use shikumi_state::{Database, StateDir};
use shikumi_trace::{Executor, Line, Outcome as UnitOutcome, Run, Trace, monotonic_ns, unix_ms};
use shikumi_transport::{CliStore, Endpoint, StoreTransport, WorkerStore};

use crate::bar::{Part, Parts};
use crate::measure::CpuReading;
use crate::record::{
    Candidate, Cpu, Fixture, Identity, LateStep, Machine, Mechanism, NixEnvironment,
    NixImplementation, Outcome, Record, RecordParts, RunIdentity, Scenario, Stretch, Transport,
    Warm,
};
use crate::steps;
use shikumi_fixtures::rust_workspace::{RustWorkspace, RustWorkspaceParams};

/// how `shikumi build` is run and what its records say of where it ran.
#[derive(Debug, Clone)]
pub struct Shikumi {
    pub selection: Selection,
    /// the `shikumi` command, which finds its toolchain as it would for a user.
    pub shikumi: PathBuf,
    /// the toolchain directory, whose cargo writes each workspace's lock before the timer starts.
    pub toolchain: PathBuf,
    pub slots: NonZeroUsize,
    pub socket: PathBuf,
    /// the Cargo home the command plans with, when the fixture brings one: a checkout's, which
    /// holds the registry crates Cargo resolves offline. without one, the command inherits this
    /// process's.
    pub cargo_home: Option<PathBuf>,
    pub machine: Machine,
    pub environment: NixEnvironment,
    pub run: RunIdentity,
    /// where a round's worktrees' sessions go, for a build whose placement places them, as
    /// [`Shikumi::in_round`] sets it; none otherwise.
    pub sessions: Option<PathBuf>,
}

impl Shikumi {
    /// this build as round `round` runs it: its worktrees' sessions in that round's place, where
    /// its placement places them.
    pub fn in_round(&self, round: u32) -> Self {
        Self {
            sessions: self
                .run
                .placement
                .as_ref()
                .and_then(|placement| placement.sessions(round)),
            ..self.clone()
        }
    }
}

/// places the sessions of the worktree at `root` in `place` before `backend`'s build of it, as
/// [`crate::placement::plant_sessions`] does, in the memory root the build finds: in `namespace`
/// where the build runs in one, through this harness's own program run there, since the root a
/// namespace's build finds is on its own memory filesystem.
async fn plant_sessions(
    place: &Path,
    root: &Path,
    namespace: Option<&crate::memory_fs::Private>,
) -> Result<(), String> {
    let sessions = shikumi_rust::sessions_dir(root);
    let Some(namespace) = namespace else {
        let place = place.to_owned();
        return shikumi_parallel::blocking(move || {
            let root = shikumi_state::memory::Root::find()
                .ok_or("placing sessions needs a memory root, and there's none")?;
            crate::placement::plant_sessions(&root, &place, &sessions)
        })
        .await;
    };
    let bench =
        std::env::current_exe().map_err(|e| format!("finding the bench's own program: {e}"))?;
    let mut command = namespace.plant_command(&bench, place, &sessions)?;
    let output = shikumi_parallel::blocking(move || command.output())
        .await
        .map_err(|e| format!("placing sessions in the row's namespace: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "placing sessions in the row's namespace: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// what a backend measurement runs.
#[derive(Debug, Clone)]
pub struct Backend {
    /// the first iteration's seed; each later one adds its number.
    pub seed: u64,
    pub params: RustWorkspaceParams,
    pub executor: Executor,
    pub iterations: u32,
    pub work_dir: PathBuf,
    pub shikumi: Shikumi,
    /// the memory filesystem the builds' memory root is on, which each job's end sweeps.
    pub memory: PathBuf,
}

/// one `shikumi build` as it was timed.
pub(crate) struct Timed {
    started_at_unix_ms: u64,
    start_ns: u64,
    wall_time_ns: u64,
    cpu: CpuReading,
    /// how long the worktree's ingest owner was waited for after the command, outside its wall
    /// time; none for an executor no owner follows.
    owner_wait_ns: Option<u64>,
    /// the calls the build made, its ingest owner's included, when it was counted, which makes
    /// its times no measurement.
    counts: Option<Counts>,
    /// the monotonic-clock reading at which the command's output last gave bytes, on either
    /// stream: the end of its report. none for a counted build, whose output isn't timed.
    said_ns: Option<u64>,
    /// the most memory the bench's cgroup held at once from the command's start to its exit, its
    /// owner's work in that time among it; none where it can't be read.
    peak_memory_bytes: Option<u64>,
    /// the machine around the command, none where it can't be read.
    conditions: Option<crate::record::Conditions>,
    /// the load held across the command, for a row near the reserve.
    load: Option<crate::load::HeldLoad>,
}

/// the store and the Nix every record of a measurement names, opened once for it.
pub(crate) struct Session {
    store: WorkerStore,
    nix: NixImplementation,
    toolchain: Toolchain,
}

impl Session {
    pub(crate) async fn open(shikumi: &Shikumi, work_dir: &Path) -> Result<Self, String> {
        let dir = StoreDir::default();
        let toolchain =
            Toolchain::from_links(&shikumi.toolchain, &dir).map_err(|e| e.to_string())?;
        let cli = CliStore::connect(dir.clone(), work_dir)
            .await
            .map_err(|e| format!("finding the Nix on the PATH: {e}"))?;
        let store = WorkerStore::connect(
            Endpoint::Socket(shikumi.socket.clone()),
            dir,
            NonZeroUsize::MIN,
        )
        .await
        .map_err(|e| format!("connecting to {}: {e}", shikumi.socket.display()))?;
        let trust = store.trust().await.map_err(|e| e.to_string())?;
        let nix = crate::nix::implementation(
            cli.implementation(),
            shikumi.environment,
            crate::nix::settings()?,
            trust,
        )?;
        Ok(Self {
            store,
            nix,
            toolchain,
        })
    }

    pub(crate) async fn close(self) -> Result<(), String> {
        self.store.close().await.map_err(|e| e.to_string())
    }

    /// writes `root`'s `Cargo.lock`, which planning reads with `--locked`, before any timer. the
    /// future owns what it reads, so a caller can run the locks of several copies side by side.
    pub(crate) fn lock(
        &self,
        root: &Path,
    ) -> impl Future<Output = Result<(), String>> + Send + 'static {
        lock(self.toolchain.cargo.clone(), root.to_owned())
    }
}

/// one timed `shikumi build` and what its record names.
pub(crate) struct Job<'a> {
    pub(crate) root: &'a Path,
    pub(crate) state: &'a Path,
    pub(crate) trace: &'a Path,
    pub(crate) executor: Executor,
    pub(crate) scenario: Scenario,
    pub(crate) fixture: &'a Fixture,
    /// what each of the fixture's packages' units' names begin with.
    pub(crate) crates: &'a [String],
    pub(crate) iteration: u32,
    /// whether the build's calls are counted, which slows them, so its record's times are no
    /// measurement.
    pub(crate) counted: bool,
    /// the memory filesystem of its own a short-memory row's build runs on.
    pub(crate) short: Option<Short<'a>>,
}

/// what a timed run does around its command: whether it's counted, the memory filesystem a
/// short-memory row's build joins, and the slots a row near the reserve sizes its load for.
#[derive(Debug, Clone, Copy)]
struct Around<'a> {
    counted: bool,
    namespace: Option<&'a crate::memory_fs::Private>,
    near: Option<usize>,
}

impl<'a> Around<'a> {
    /// an uncounted run, in `namespace` if one is given, with no load.
    fn plain(namespace: Option<&'a crate::memory_fs::Private>) -> Self {
        Self {
            counted: false,
            namespace,
            near: None,
        }
    }
}

/// a short-memory row's build's own memory filesystem: the namespace it and its owner's wait
/// join, and what the filesystem had as the build started.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Short<'a> {
    pub(crate) namespace: &'a crate::memory_fs::Private,
    pub(crate) memory: crate::record::ShortStart,
}

/// which units' outputs, in one worktree's builds so far, a run that started from an earlier
/// session made, by unit name. a unit that ran says so for itself; one an index found keeps what
/// its output was.
#[derive(Debug, Default)]
pub(crate) struct Lineage(std::collections::HashMap<String, bool>);

impl Lineage {
    /// takes in a build's unit lines and says how many of the units it names end with an output
    /// a seeded run made.
    fn after(&mut self, lines: &[Line]) -> u32 {
        let mut seeded = 0;
        for line in lines {
            let Line::Unit(unit) = line else { continue };
            let name = unit.unit.as_str();
            let made_seeded = match unit.outcome {
                UnitOutcome::Ran {
                    run: Run::OwnedSandbox { seeded, .. },
                    ..
                } => Some(seeded),
                UnitOutcome::Ran { .. } | UnitOutcome::Failed { .. } => Some(false),
                // a node isn't a run, and its output is what its inputs' outputs make it.
                UnitOutcome::Reused | UnitOutcome::Written => None,
            };
            // a unit an index found keeps what its output was, so only a run changes the entry.
            let made_seeded = match (made_seeded, self.0.get_mut(name)) {
                (Some(made), Some(known)) => {
                    *known = made;
                    made
                }
                (Some(made), None) => {
                    self.0.insert(name.to_owned(), made);
                    made
                }
                (None, known) => known.is_some_and(|known| *known),
            };
            seeded += u32::from(made_seeded);
        }
        seeded
    }
}

/// a timed job's record, waiting on its reference build if its outputs are held to one.
pub(crate) struct Row {
    pub(crate) record: Pending,
    /// the timed build's calls, when the job counted them.
    pub(crate) counts: Option<Counts>,
    /// every store path the row's timed build added, its owners' included, which the job deletes
    /// once its record is written and nothing it keeps roots them.
    pub(crate) added: Vec<String>,
}

/// a row's record before the digest its outputs are held to is in. it's checked as the record
/// when it's made, with its own digest standing in for the reference, so a build whose record is
/// refused for anything else stops its job as soon as it's timed; [`Pending::finish`] checks it
/// again with the reference.
#[derive(Debug)]
pub(crate) struct Pending {
    /// the record's parts, an outcome of a build among them, whose identity [`Pending::finish`]
    /// fills.
    parts: RecordParts,
    /// the build's action index, held to a reference; none when a seeded run made one of them.
    outputs: Option<Side>,
    /// the executor the timed build ran under: its reference is the other's.
    executor: Executor,
}

impl Pending {
    pub(crate) fn new(
        parts: RecordParts,
        outputs: Option<Side>,
        executor: Executor,
    ) -> Result<Self, RowError> {
        if !matches!(parts.outcome, Outcome::Build { .. }) {
            return Err(RowError::Failed(
                "a row's record is of a build, so its outcome is a build's".to_owned(),
            ));
        }
        // its own digest stands in for the reference's until that's built, so a record refused
        // for anything else stops its job now.
        let identity = match &outputs {
            Some(side) => {
                let own = identity(&side.entries);
                Identity::Compared {
                    outputs: own,
                    reference: own,
                    coverage: Some(crate::record::Coverage::whole(side.entries.len())),
                }
            }
            None => Identity::Seeded,
        };
        let pending = Self {
            parts,
            outputs,
            executor,
        };
        pending.record(identity)?;
        Ok(pending)
    }

    /// whether the record waits on a reference build's digest.
    pub(crate) fn needs_reference(&self) -> bool {
        self.outputs.is_some()
    }

    pub(crate) fn scenario(&self) -> Scenario {
        self.parts.scenario
    }

    pub(crate) fn candidate(&self) -> &Candidate {
        &self.parts.candidate
    }

    /// the executor its reference builds with, the timed build's other.
    pub(crate) fn reference_executor(&self) -> Executor {
        match self.executor {
            Executor::OwnedSandbox => Executor::Derivation,
            Executor::Derivation => Executor::OwnedSandbox,
        }
    }

    /// the timed build's action index, which its reference's is compared with.
    pub(crate) fn side(&self) -> Option<&Side> {
        self.outputs.as_ref()
    }

    /// the record, its outputs held to `reference`, the action index a reference build of the
    /// state it built gave, which a record that needs none has none of, beside what `marked` says
    /// each side's state database marks.
    pub(crate) fn finish(
        self,
        reference: Option<&Side>,
        marked: &Marked,
    ) -> Result<Record, RowError> {
        let identity = match (&self.outputs, reference) {
            (Some(outputs), Some(reference)) => compare(outputs, reference, marked)?,
            (None, None) => Identity::Seeded,
            (Some(_), None) => {
                return Err(RowError::Failed(
                    "a record held to a reference was finished with none".to_owned(),
                ));
            }
            (None, Some(_)) => {
                return Err(RowError::Failed(
                    "a record whose outputs a seeded run made was given a reference".to_owned(),
                ));
            }
        };
        self.record(identity)
    }

    /// the record with `identity`.
    fn record(&self, identity: Identity) -> Result<Record, RowError> {
        let mut parts = self.parts.clone();
        if let Outcome::Build { identity: held, .. } = &mut parts.outcome {
            *held = identity;
        }
        Record::new(parts).map_err(|e| RowError::Refused(e.to_string()))
    }
}

/// why a timed job gave no row.
#[derive(Debug)]
pub(crate) enum RowError {
    /// the build ran and its record's checks refused what it did, as for a build that ran nothing
    /// its row has to build: a finding about the build, whose round is worth keeping.
    Refused(String),
    /// anything else.
    Failed(String),
}

impl From<String> for RowError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<RowError> for String {
    fn from(error: RowError) -> Self {
        match error {
            RowError::Refused(why) | RowError::Failed(why) => why,
        }
    }
}

/// times `job`'s build and makes its record from what the build left behind, marking each part
/// of the job in `parts`. its outputs are held to a reference build unless a seeded run made one
/// of them, which the record waits on.
pub(crate) async fn row(
    shikumi: &Shikumi,
    session: &Session,
    job: &Job<'_>,
    lineage: &mut Lineage,
    parts: &mut Parts,
) -> Result<Row, RowError> {
    parts.next(Part::Timed);
    let namespace = job.short.map(|short| short.namespace);
    // read as near the timed build's start as the bench can, and without taking the lock, so no
    // owner waits on it.
    let beside_owner = match job.scenario.led() {
        true => Some(
            shikumi_parallel::blocking({
                let root = job.root.to_owned();
                move || owner_at_work(&root)
            })
            .await
            .map_err(|e| format!("reading whether the worktree's owner is at work: {e}"))?,
        ),
        false => None,
    };
    let timed = run(
        shikumi,
        job.root,
        job.executor,
        job.state,
        Some(job.trace),
        Around {
            counted: job.counted,
            namespace,
            // a row held near the reserve sizes its load for the slots its build runs.
            near: job.scenario.near_reserve().then_some(shikumi.slots.get()),
        },
    )
    .await?;
    // taken before the owner's upkeep can move the sessions, so what they share still stands.
    let at_return = match job.short {
        Some(short) => Some(short_reading(short, job.root).await?),
        None => None,
    };
    parts.next(Part::OwnerWait);
    let timed = owner_waited(
        shikumi,
        job.root,
        job.executor,
        job.state,
        Some(job.trace),
        timed,
        namespace,
    )
    .await?;
    parts.next(Part::Trace);
    // read at once, while the clocks the conversion pairs have drifted least.
    let tail = shikumi_trace::Tail {
        written_ns: written(job.trace, timed.start_ns),
        said_ns: timed
            .said_ns
            .and_then(|said| said.checked_sub(timed.start_ns)),
    };
    // counted before any reference build, which may keep sessions of its own.
    let work_products = shikumi_parallel::start_blocking({
        let (root, view) = (job.root.to_owned(), namespace.map(|n| n.view()));
        move || sessions_after(&root, view)
    })
    .await
    .expect("counting files doesn't panic")
    .map_err(|e| format!("counting the build's work products: {e}"))?;
    // a short-memory row's sessions are read where its builds and their owners found them.
    let short_memory = match (job.short, at_return) {
        (Some(short), Some(at_return)) => Some(
            short
                .memory
                .after(at_return, short_reading(short, job.root).await?),
        ),
        _ => None,
    };
    let path = job.trace.to_owned();
    let text = shikumi_parallel::blocking(move || std::fs::read_to_string(path))
        .await
        .map_err(|e| format!("reading {}: {e}", job.trace.display()))?;
    let (version, lines) = crate::traces::read(&text)?;
    let (trace, ran, before_ns) = rebuild(&lines, &timed, job.executor)?;
    let steps = steps::of(trace).map_err(|e| e.to_string())?;
    let (late, critical_path) = waits(&lines, before_ns, timed.wall_time_ns, tail);
    let built = crates_built(job.crates, &ran);
    let sent = build_line(&lines)
        .ok_or_else(|| "the build's trace doesn't say what it sent".to_owned())?;
    let mut added = sent.added.clone();
    let owned = owner_added(job.trace).await?;
    let owner_reused = owned.reused.filter(|_| version.owner_has_reused());
    added.extend(owned.added);
    parts.next(Part::Outputs);
    let (entries, families) = shikumi_parallel::start_blocking({
        let state = job.state.to_owned();
        move || {
            state_copy(&state, |database| {
                let entries = outputs(database)?;
                let families = families(database, &entries)?;
                Ok((entries, families))
            })
        }
    })
    .await
    .expect("reading a state database doesn't panic")?;
    let seeded_outputs = lineage.after(&lines);
    let warm = warm_state(
        &lines,
        job.executor,
        &families,
        (work_products, seeded_outputs),
        owner_reused,
    )?;
    let seeded = warm.is_some_and(|warm| warm.seeded_outputs > 0);
    let digest = (!seeded).then(|| Side {
        entries,
        state: job.state.to_owned(),
    });
    parts.next(Part::Record);
    let model = job.fixture.model().map_err(|e| e.to_string())?;
    let units = model.graph.units;
    let mechanism = match job.executor {
        Executor::OwnedSandbox => Mechanism::OwnedSandbox,
        Executor::Derivation => Mechanism::DerivationPerUnit,
    };
    let expected = job
        .scenario
        .expected_built(&model, mechanism)
        .ok_or_else(|| "a backend job is a Rust build".to_owned())?;
    let parts = RecordParts {
        started_at_unix_ms: timed.started_at_unix_ms,
        machine: shikumi.machine.clone(),
        nix: Some(session.nix.clone()),
        candidate: Candidate {
            name: Identifier::new("shikumi").expect("a literal identifier"),
            // the command and the harness are one workspace's, at the record's commit.
            version: Text::new(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?,
            mechanism,
        },
        run: shikumi.run.clone(),
        transport: Some(Transport::DaemonSocket),
        fixture: job.fixture.clone(),
        scenario: job.scenario,
        selection: Some(shikumi.selection),
        incremental: Some(warm.is_some()),
        iteration: job.iteration,
        slots: Some(
            NonZeroU32::new(u32::try_from(shikumi.slots.get()).unwrap_or(u32::MAX))
                .expect("a slot count above zero fits"),
        ),
        wall_time_ns: timed.wall_time_ns,
        cpu: Cpu::Job {
            job: timed.cpu.job,
            machine: timed.cpu.machine,
        },
        buckets: steps.buckets,
        covered_ns: steps.covered_ns,
        outcome: Outcome::Build {
            built,
            skipped: units - built,
            expected_built: expected,
            source_bytes_sent: sent.source_bytes_sent + owned.source_bytes,
            output_bytes_sent: sent.output_bytes_sent + owned.output_bytes,
            // the identity is the pending record's to fill.
            identity: Identity::Seeded,
            warm,
            late: Some(late),
            critical_path: Some(critical_path),
            owner_wait_ns: timed.owner_wait_ns,
            trace_version: Some(version),
        },
        store_valid_paths: None,
        peak_memory_bytes: timed.peak_memory_bytes,
        conditions: timed.conditions,
        short_memory,
        beside_owner,
        load: timed.load,
    };
    Ok(Row {
        record: Pending::new(parts, digest, job.executor)?,
        counts: timed.counts,
        added,
    })
}

/// a reference build: the workspace at `root` built by `executor`, untimed, from an empty start,
/// with its state under `state`, which holds no action index yet, and its trace at `trace`. it
/// gives the action index it recorded, and every store path it added.
pub(crate) async fn reference(
    shikumi: &Shikumi,
    root: &Path,
    executor: Executor,
    state: &Path,
    trace: &Path,
) -> Result<(Side, Vec<String>), String> {
    build(shikumi, root, executor, state, Some(trace), false, None).await?;
    let added = added_by(trace).await?;
    let read = state.to_owned();
    let entries = shikumi_parallel::start_blocking(move || state_copy(&read, outputs))
        .await
        .expect("reading a state database doesn't panic")?;
    Ok((
        Side {
            entries,
            state: state.to_owned(),
        },
        added,
    ))
}

/// one cold record per iteration, each of a workspace new to the store, held to a build of the
/// same workspace by the other executor with its own state.
pub async fn measure(
    backend: &Backend,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
) -> Result<(), String> {
    let session = Session::open(&backend.shikumi, &backend.work_dir).await?;
    for iteration in 0..backend.iterations {
        let seed = backend.seed + u64::from(iteration);
        let workspace =
            RustWorkspace::generate(seed, backend.params.clone()).map_err(|e| e.to_string())?;
        let rendered = workspace.render();
        let run_dir = backend.work_dir.join(format!("seed-{seed}"));
        let root = run_dir.join("ws");
        let fixture = Fixture::RustWorkspace {
            seed,
            parameters: backend.params.clone(),
            digest: rendered.digest(),
        };
        shikumi_parallel::start_blocking({
            let root = root.clone();
            move || rendered.write_new(&root)
        })
        .await
        .expect("writing a workspace doesn't panic")
        .map_err(|e| format!("writing the workspace to {}: {e}", root.display()))?;
        session.lock(&root).await?;
        let root = shikumi_parallel::blocking(move || std::fs::canonicalize(root))
            .await
            .map_err(|e| e.to_string())?;
        let crates = workspace.unit_prefixes();
        let reference_state = run_dir.join("reference-state");
        let trace = run_dir.join("trace.jsonl");
        let job = Job {
            root: &root,
            state: &run_dir.join("state"),
            trace: &trace,
            executor: backend.executor,
            scenario: Scenario::Cold,
            fixture: &fixture,
            crates: &crates,
            iteration,
            counted: false,
            short: None,
        };
        let mut ran = crate::store::Ran {
            worktrees: vec![root.clone()],
            traces: row_traces(&trace).into(),
            ..crate::store::Ran::sweeping(&backend.memory)
        };
        let measured = async {
            let row = row(
                &backend.shikumi,
                &session,
                &job,
                &mut Lineage::default(),
                &mut Parts::unmarked(),
            )
            .await?;
            ran.added = row.added;
            // one job is one row, so its reference builds as soon as it's timed.
            let (side, marked) = match (row.record.needs_reference(), row.record.side()) {
                (true, Some(candidate)) => {
                    let [_, traced] = row_traces(&trace);
                    let executor = row.record.reference_executor();
                    let (side, added) =
                        reference(&backend.shikumi, &root, executor, &reference_state, &traced)
                            .await?;
                    ran.added.extend(added);
                    let nominated = nominated(candidate, &side);
                    let marked = if nominated.is_empty() {
                        Marked::default()
                    } else {
                        let (marked, built) =
                            marked(&backend.shikumi.socket, [candidate, &side], &nominated).await?;
                        ran.added.extend(built);
                        marked
                    };
                    (Some(side), marked)
                }
                _ => (None, Marked::default()),
            };
            write(&row.record.finish(side.as_ref(), &marked)?)
        }
        .await;
        // the workspace's roots keep what its builds added live; the trace and the state stay.
        crate::store::end_job(&run_dir.join("ws"), measured, ran).await?;
    }
    session.close().await
}

/// what a build's units started from, as the build recorded it. a build is incremental when any
/// output is in the incremental family, which only a unit with a session builds in. a derivation
/// starts every unit from an empty session and keeps none, so its build line says it reused
/// nothing at all, and it has no warm state. a build that handed runs' keeps to its owner counts
/// only those it kept itself, and its owner's trace, `owner_reused`, counts the rest, so the row
/// takes the sum. an incremental build in the owned sandbox whose line says nothing is an error,
/// not a row that reused nothing.
fn warm_state(
    lines: &[Line],
    executor: Executor,
    families: &[Option<shikumi_contract::Family>],
    (work_products, seeded_outputs): (u32, u32),
    owner_reused: Option<u64>,
) -> Result<Option<Warm>, String> {
    let incremental = shikumi_rust::RustFamily::DevIncremental.as_str();
    if !families
        .iter()
        .flatten()
        .any(|family| family.as_str() == incremental)
    {
        return Ok(None);
    }
    let reused = build_line(lines).map(|build| {
        build
            .reused
            .map(|kept| kept.saturating_add(owner_reused.unwrap_or(0)))
    });
    let reused = match (executor, reused) {
        (Executor::Derivation, Some(None)) => return Ok(None),
        (_, Some(Some(reused))) => reused,
        (Executor::OwnedSandbox, Some(None)) | (_, None) => {
            return Err(
                "an incremental build's trace, and its owner's, don't say what its sessions \
                 reused"
                    .to_owned(),
            );
        }
    };
    let seeded = lines
        .iter()
        .filter(|line| {
            matches!(
                line,
                Line::Unit(unit) if matches!(
                    unit.outcome,
                    UnitOutcome::Ran {
                        run: Run::OwnedSandbox { seeded: true, .. },
                        ..
                    }
                )
            )
        })
        .count();
    Ok(Some(Warm {
        seeded: u32::try_from(seeded).unwrap_or(u32::MAX),
        seeded_outputs,
        work_products,
        reused: u32::try_from(reused).unwrap_or(u32::MAX),
    }))
}

/// what the trace says the whole build sent and reused.
fn build_line(lines: &[Line]) -> Option<&shikumi_trace::BuildLine> {
    lines.iter().find_map(|line| match line {
        Line::Build(build) => Some(build),
        _ => None,
    })
}

/// the output family each of `entries`' outputs was recorded in, in their order.
fn families(
    database: &Database,
    entries: &[(shikumi_derivation::StorePath, shikumi_derivation::StorePath)],
) -> Result<Vec<Option<shikumi_contract::Family>>, String> {
    let records = database
        .read(|read| read.outputs(entries.iter().map(|(_, output)| output)))
        .map_err(|e| e.to_string())?;
    Ok(entries
        .iter()
        .map(|(_, output)| {
            records
                .get(output)
                .and_then(|record| record.facts.family.clone())
        })
        .collect())
}

/// whether an owner of the worktree at `root` is at work now: a process /proc/locks lists a
/// lock for on the worktree's running lock's inode holds that file open, as its /proc/<pid>/fd
/// says.
fn owner_at_work(root: &Path) -> std::io::Result<bool> {
    let generations = shikumi_outputs::Generations::for_worktree(root, std::num::NonZeroUsize::MIN);
    let lock = shikumi_engine::running_lock(&generations);
    let meta = match std::fs::metadata(&lock) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let holds = |pid: u32| holds_open(pid, &lock);
    Ok(lock_held(
        &std::fs::read_to_string("/proc/locks")?,
        &meta,
        holds,
    ))
}

/// whether process `pid` has `file` open, by its /proc/<pid>/fd links; a process gone, or one
/// whose descriptors can't be read, doesn't.
fn holds_open(pid: u32, file: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| std::fs::read_link(entry.path()).ok())
        .any(|target| target == file)
}

/// whether `locks`, /proc/locks' text, lists a lock that a process `holds` the file `meta` is of
/// open for. a line names its file by a device and an inode, `MM:mm:inode`, as Linux 7.3.3's lists
/// `3: FLOCK  ADVISORY  READ 733490 00:25:269 0 EOF`, after the holder's pid. the device there is
/// the filesystem's, which on btrfs isn't the subvolume's device `stat` gives, so a line is
/// matched by its inode and held only by a process that has the file open.
fn lock_held(locks: &str, meta: &std::fs::Metadata, holds: impl Fn(u32) -> bool) -> bool {
    use std::os::unix::fs::MetadataExt;
    let inode = meta.ino().to_string();
    locks.lines().any(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        fields.windows(2).any(|pair| {
            pair[1].rsplit(':').next() == Some(inode.as_str())
                && pair[1].matches(':').count() == 2
                && pair[0].parse::<u32>().is_ok_and(&holds)
        })
    })
}

/// the worktree at `root`'s sessions as a command in the short-memory row's namespace reads them.
async fn short_reading(
    short: Short<'_>,
    root: &Path,
) -> Result<crate::record::SessionsAfter, String> {
    let bench =
        std::env::current_exe().map_err(|e| format!("finding the bench's own program: {e}"))?;
    let sessions = shikumi_rust::sessions_dir(root);
    let mut command = short.namespace.sessions_command(&bench, &sessions)?;
    let output = shikumi_parallel::blocking(move || command.output()).await;
    crate::memory_fs::read_sessions(output)
}

/// the work products the sessions of the worktree at `root` hold after its build, read through
/// `namespace`, the build's own memory filesystem's where it had one: the worktree's link to them
/// names a path in that filesystem, which the bench sees only through the namespace.
fn sessions_after(root: &Path, namespace: Option<crate::memory_fs::View>) -> std::io::Result<u32> {
    let sessions = shikumi_rust::sessions_dir(root);
    let at = match namespace {
        Some(namespace) => namespace.outside(&sessions)?.0,
        None => sessions,
    };
    work_products(&at)
}

/// the object files in the newest finished session of each crate a build kept under `sessions`,
/// which rustc names `*.o`; none when it kept no sessions. rustc keeps a crate's newest session
/// and the one before it (rustc 1.99.0 `rustc_incremental/src/persist/fs.rs`,
/// `all_except_most_recent`), each `s-<time>-<random>-<hash>` once finished, the time in base 36,
/// so only the newest holds the work products the build left; the older one's are its own.
fn work_products(sessions: &Path) -> std::io::Result<u32> {
    let mut count = 0u32;
    let mut pending = vec![sessions.to_owned()];
    while let Some(dir) = pending.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut newest: Option<(u128, String)> = None;
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            match finished_session(&name) {
                Some(time) if kind.is_dir() => {
                    if newest.as_ref().is_none_or(|(at, _)| time > *at) {
                        newest = Some((time, name));
                    }
                }
                _ if kind.is_dir() && !name.starts_with("s-") => pending.push(entry.path()),
                _ => {}
            }
        }
        if let Some((_, session)) = newest {
            count += objects(&dir.join(session))?;
        }
    }
    Ok(count)
}

/// the time of a finished rustc session named `name`, `s-<time>-<random>-<hash>`; none for a
/// session still working or anything else.
fn finished_session(name: &str) -> Option<u128> {
    let mut parts = name.strip_prefix("s-")?.splitn(3, '-');
    let (time, _random, tail) = (parts.next()?, parts.next()?, parts.next()?);
    (tail != "working").then_some(())?;
    u128::from_str_radix(time, 36).ok()
}

/// the `*.o` files under `dir`.
fn objects(dir: &Path) -> std::io::Result<u32> {
    let mut count = 0u32;
    let mut pending = vec![dir.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.path().extension().is_some_and(|e| e == "o") {
                count += 1;
            }
        }
    }
    Ok(count)
}

/// writes the workspace's `Cargo.lock`, which planning reads with `--locked`, before any timer.
async fn lock(cargo: PathBuf, root: PathBuf) -> Result<(), String> {
    let output = tokio::process::Command::new(&cargo)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .output()
        .await
        .map_err(|e| format!("running {}: {e}", cargo.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "cargo generate-lockfile: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}

/// runs `shikumi build` on the workspace at `root` by `executor` with its state under `state`,
/// timing it, with the machine's CPU time across it, when it writes its trace to `trace`; then,
/// outside the timer, waits for its worktree's owner. both run in `namespace` when it's given.
pub(crate) async fn build(
    backend: &Shikumi,
    root: &Path,
    executor: Executor,
    state: &Path,
    trace: Option<&Path>,
    counted: bool,
    namespace: Option<&crate::memory_fs::Private>,
) -> Result<Timed, String> {
    let around = Around {
        counted,
        ..Around::plain(namespace)
    };
    let timed = run(backend, root, executor, state, trace, around).await?;
    owner_waited(backend, root, executor, state, trace, timed, namespace).await
}

/// `timed`, a build [`run`] ran, once its worktree's owner has been waited for, as [`build`]
/// waits, with how long the wait took.
async fn owner_waited(
    backend: &Shikumi,
    root: &Path,
    executor: Executor,
    state: &Path,
    trace: Option<&Path>,
    timed: Timed,
    namespace: Option<&crate::memory_fs::Private>,
) -> Result<Timed, String> {
    let owner_wait_ns = match executor {
        Executor::OwnedSandbox => {
            Some(wait_for_owner(backend, root, state, trace, namespace).await?)
        }
        Executor::Derivation => None,
    };
    Ok(Timed {
        owner_wait_ns,
        ..timed
    })
}

/// the build of a back-to-back row that goes first: the owned sandbox's build of the workspace at
/// `root`, untimed, writing its trace to `trace`, and not waiting for its worktree's owner, whose
/// work the timed build after it meets. [`added_by`] names what it added once the timed build's
/// wait is over.
pub(crate) async fn lead(
    backend: &Shikumi,
    root: &Path,
    state: &Path,
    trace: &Path,
) -> Result<(), String> {
    run(
        backend,
        root,
        Executor::OwnedSandbox,
        state,
        Some(trace),
        Around::plain(None),
    )
    .await
    .map(drop)
}

/// the traces a [`row`] whose job's trace is `trace` has its builds write: the timed build's, then
/// its reference build's.
pub(crate) fn row_traces(trace: &Path) -> [PathBuf; 2] {
    [trace.to_owned(), trace.with_extension("reference.jsonl")]
}

/// what the build whose trace is at `trace` added, whether it finished or failed, its worktree's
/// owner's adds included, once every owner of the worktree is done.
pub(crate) async fn added_by(trace: &Path) -> Result<Vec<String>, String> {
    let path = trace.to_owned();
    let text = shikumi_parallel::blocking(move || std::fs::read_to_string(path))
        .await
        .map_err(|e| format!("reading {}: {e}", trace.display()))?;
    let (_, lines) = crate::traces::read(&text)?;
    let mut added = match (build_line(&lines), lines.last()) {
        (Some(build), _) => build.added.clone(),
        (None, Some(Line::Failed(failed))) => failed.added.clone(),
        (None, _) => {
            return Err(format!(
                "{} doesn't say what its build added",
                trace.display()
            ));
        }
    };
    added.extend(owner_added(trace).await?.added);
    Ok(added)
}

/// runs `shikumi build` as [`build`] does, without waiting for the owner. a counted build is
/// started from a thread the counter's filter is on, and is over once its ingest owner is too.
async fn run(
    backend: &Shikumi,
    root: &Path,
    executor: Executor,
    state: &Path,
    trace: Option<&Path>,
    around: Around<'_>,
) -> Result<Timed, String> {
    let Around {
        counted,
        namespace,
        near,
    } = around;
    if let Some(place) = &backend.sessions {
        plant_sessions(place, root, namespace).await?;
    }
    let mut command = command(backend, root, executor, state, trace)?;
    // a row near the reserve holds its load from just before the timer to just after it, sized
    // from the same reading of the machine the engine makes.
    let load = match near {
        Some(slots) => {
            let machine = shikumi_state::memory::Machine::host();
            let sized = crate::load::size(&machine, Path::new("/proc"), slots)?;
            Some(
                crate::load::Load::hold(sized, machine)
                    .map_err(|e| format!("holding the row's load: {e}"))?,
            )
        }
        None => None,
    };
    if let Some(namespace) = namespace {
        namespace
            .join(&mut command)
            .map_err(|e| format!("joining the row's memory filesystem: {e}"))?;
    }
    let around = crate::measure::ConditionsReading::now();
    let least = crate::measure::LeastAvailable::start();
    let peak = crate::measure::PeakMemory::start();
    let started_at_unix_ms = unix_ms();
    let cpu = CpuReading::now().map_err(|e| e.to_string())?;
    let start_ns = monotonic_ns();
    let running = |error: std::io::Error| format!("running {}: {error}", backend.shikumi.display());
    let (output, counts, said_ns) = match counted {
        true => {
            let (output, counts) = shikumi_parallel::start_blocking(move || {
                shikumi_sandbox::count::count(|| command.output())
            })
            .await
            .expect("counting a build doesn't panic")
            .map_err(running)?;
            (output.map_err(running)?, Some(counts), None)
        }
        false => {
            let (output, said) = output_said(command).await.map_err(running)?;
            (output, None, said)
        }
    };
    let wall_time_ns = monotonic_ns() - start_ns;
    let load = load.map(crate::load::Load::release);
    let cpu = CpuReading::now()
        .and_then(|now| now.since(cpu))
        .map_err(|e| e.to_string())?;
    let peak_memory_bytes = peak.and_then(crate::measure::PeakMemory::read);
    let least = least.stop();
    let conditions = around
        .zip(crate::measure::ConditionsReading::now())
        .map(|(start, end)| start.until(end, least));
    // what the build said beside its trace, outside the timer: its warnings and where its
    // incremental sessions came from, which no record carries.
    if let Some(trace) = trace {
        let said = trace.with_extension("stderr");
        let (to, stderr) = (said.clone(), output.stderr.clone());
        shikumi_parallel::blocking(move || std::fs::write(to, stderr))
            .await
            .map_err(|e| format!("writing {}: {e}", said.display()))?;
    }
    if !output.status.success() {
        let failed = format!(
            "shikumi build of {} failed: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        // what the failed build added goes now, as a finished job's does once it's recorded.
        let deleted = match trace {
            Some(trace) => delete_failed(trace).await,
            None => Ok(()),
        };
        return Err(match deleted {
            Ok(()) => failed,
            Err(error) => format!("{failed}; deleting what it added: {error}"),
        });
    }
    Ok(Timed {
        started_at_unix_ms,
        start_ns,
        wall_time_ns,
        cpu,
        owner_wait_ns: None,
        counts,
        said_ns,
        peak_memory_bytes,
        conditions,
        load,
    })
}

/// runs `command` as `Output` does, with no input, and says when its output last gave bytes, on
/// either stream: both are read as they're written, so that moment is when the command wrote its
/// last. its standard output closes only as its process exits, so no earlier moment of its end
/// shows on it.
async fn output_said(
    command: std::process::Command,
) -> std::io::Result<(std::process::Output, Option<u64>)> {
    use tokio::io::AsyncReadExt;
    async fn drain(
        mut pipe: impl tokio::io::AsyncRead + Unpin,
    ) -> std::io::Result<(Vec<u8>, Option<u64>)> {
        let (mut read, mut buffer, mut last) = (Vec::new(), vec![0; 64 << 10], None);
        loop {
            let got = pipe.read(&mut buffer).await?;
            if got == 0 {
                return Ok((read, last));
            }
            last = Some(monotonic_ns());
            read.extend_from_slice(&buffer[..got]);
        }
    }
    let mut command = tokio::process::Command::from(command);
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn()?;
    let out = child.stdout.take().expect("the command's output is piped");
    let err = child.stderr.take().expect("the command's errors are piped");
    let ((stdout, out_said), (stderr, err_said)) = tokio::try_join!(drain(out), drain(err))?;
    let status = child.wait().await?;
    Ok((
        std::process::Output {
            status,
            stdout,
            stderr,
        },
        out_said.max(err_said),
    ))
}

/// `state` as the `XDG_STATE_HOME` a build is given: absolute, since Shikumi ignores a relative
/// one, as the XDG base directory specification says, and would keep its state in the user's own
/// directory instead.
fn state_home(state: &Path) -> Result<PathBuf, String> {
    std::path::absolute(state).map_err(|e| format!("finding where {} is: {e}", state.display()))
}

/// the `XDG_CACHE_HOME` a build whose state is `state` is given, inside its state, so the outputs
/// its Shikumi's cache keeps are the job's, go with the job's trees, and never meet the user's own
/// cache or another candidate's.
fn cache_home(state: &Path) -> Result<PathBuf, String> {
    Ok(state_home(state)?.join("cache"))
}

/// the `shikumi build` command [`run`] runs.
fn command(
    backend: &Shikumi,
    root: &Path,
    executor: Executor,
    state: &Path,
    trace: Option<&Path>,
) -> Result<std::process::Command, String> {
    let mut command = std::process::Command::new(&backend.shikumi);
    let invocation = shikumi_rust::cli::Invocation {
        manifest_path: root.join("Cargo.toml"),
        selection: backend.selection,
        toolchain: backend.toolchain.clone(),
        executor,
        slots: backend.slots,
        socket: backend.socket.clone(),
        trace: trace.map(Path::to_owned),
    };
    command
        .arg("build")
        .args(invocation.args())
        .env("XDG_STATE_HOME", state_home(state)?)
        .env("XDG_CACHE_HOME", cache_home(state)?);
    if let Some(home) = &backend.cargo_home {
        command.env("CARGO_HOME", home);
    }
    Ok(command)
}

/// the owned sandbox's build of the workspace at `root`, untimed, following each process
/// `follow` picks, its ingest owner included; then, as [`build`] does, its owner is waited for.
pub(crate) async fn traced(
    backend: &Shikumi,
    root: &Path,
    state: &Path,
    trace: &Path,
    follow: impl Fn(&[String]) -> bool + Send + 'static,
) -> Result<Vec<shikumi_sandbox::count::Followed>, String> {
    let mut command = command(backend, root, Executor::OwnedSandbox, state, Some(trace))?;
    let running = |error: std::io::Error| format!("running {}: {error}", backend.shikumi.display());
    let (output, _, followed) = shikumi_parallel::start_blocking(move || {
        shikumi_sandbox::count::trace(|| command.output(), follow)
    })
    .await
    .expect("following a build doesn't panic")
    .map_err(running)?;
    let output = output.map_err(running)?;
    if !output.status.success() {
        return Err(format!(
            "shikumi build of {} failed: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    wait_for_owner(backend, root, state, Some(trace), None).await?;
    Ok(followed)
}

/// waits, once a build's command has returned and outside its timer, until the worktree at
/// `root` has no owner at work: its ingest owner has done what the build handed it, or, with no
/// owner at work, the wait has done the owner's work. so no owner's work overlaps the next
/// measurement. it gives how long that took.
async fn wait_for_owner(
    backend: &Shikumi,
    root: &Path,
    state: &Path,
    trace: Option<&Path>,
    namespace: Option<&crate::memory_fs::Private>,
) -> Result<u64, String> {
    let invocation = shikumi_rust::cli::IngestArgs {
        worktree: root.to_owned(),
        socket: backend.socket.clone(),
        trace: trace.map(|trace| shikumi_rust::OwnerTrace::Waited.of(trace)),
        wait: true,
        set_aside_only: false,
        keeps: None,
        hold_sockets: Vec::new(),
    };
    let mut command = std::process::Command::new(&backend.shikumi);
    command
        .arg(shikumi_rust::cli::INGEST)
        .args(invocation.args())
        .env("XDG_STATE_HOME", state_home(state)?)
        .env("XDG_CACHE_HOME", cache_home(state)?);
    // the owner works on the memory filesystem its build ran on, so a wait that does the owner's
    // work has to see that one.
    if let Some(namespace) = namespace {
        namespace
            .join(&mut command)
            .map_err(|e| format!("joining the row's memory filesystem: {e}"))?;
    }
    let start_ns = monotonic_ns();
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .map_err(|e| format!("running {}: {e}", backend.shikumi.display()))?;
    let waited_ns = monotonic_ns() - start_ns;
    if !output.status.success() {
        return Err(format!(
            "waiting for the ingest owner of {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(waited_ns)
}

/// what the worktree's ingest owner did for the build whose trace is `trace`, from the owner's
/// own trace and the wait's, where either did any of its work: what it added and the NAR bytes it
/// sent, which the build's row counts as its own, and what the sessions it kept for the build
/// reused.
async fn owner_added(trace: &Path) -> Result<Owned, String> {
    let mut owned = Owned::default();
    for path in [
        shikumi_rust::OwnerTrace::Started.of(trace),
        shikumi_rust::OwnerTrace::Waited.of(trace),
    ] {
        let reading = path.clone();
        let text = match shikumi_parallel::blocking(move || std::fs::read_to_string(reading)).await
        {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("reading {}: {error}", path.display())),
        };
        let (_, lines) = crate::traces::read(&text)?;
        let line = build_line(&lines)
            .ok_or_else(|| format!("{} doesn't say what its owner added", path.display()))?;
        owned.added.extend(line.added.iter().cloned());
        owned.source_bytes += line.source_bytes_sent;
        owned.output_bytes += line.output_bytes_sent;
        if let Some(reused) = line.reused {
            owned.reused = Some(owned.reused.unwrap_or(0).saturating_add(reused));
        }
    }
    Ok(owned)
}

/// what a build's ingest owner added and sent, and the work products the sessions it kept for
/// the build reused, where it kept any.
#[derive(Debug, Default)]
struct Owned {
    added: Vec<String>,
    source_bytes: u64,
    output_bytes: u64,
    reused: Option<u64>,
}

/// deletes what a failed build's trace at `trace` says it added.
async fn delete_failed(trace: &Path) -> Result<(), String> {
    let path = trace.to_owned();
    let text = shikumi_parallel::blocking(move || std::fs::read_to_string(path))
        .await
        .map_err(|e| format!("reading {}: {e}", trace.display()))?;
    let (_, lines) = crate::traces::read(&text)?;
    let Some(Line::Failed(failed)) = lines.last() else {
        return Err(format!(
            "{} doesn't end with a failed build's line",
            trace.display()
        ));
    };
    shikumi_cleanup::delete_added(failed.added.clone()).await
}

/// the command's trace placed on the timer's clock, and the units an executor ran. the trace
/// starts inside the command, after the timer, and says when only to the millisecond, so its
/// spans are placed that much later, never past the build's end: what the command did before its
/// trace started is uncovered time, never time moved outside the timer.
fn rebuild(
    lines: &[Line],
    timed: &Timed,
    executor: Executor,
) -> Result<(Trace, Vec<String>, u64), String> {
    let Some(Line::Header(header)) = lines.first() else {
        return Err("the trace has no header".to_owned());
    };
    let last_end = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.end_ns()),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    // the trace's start on the clock the timer read, which every process on the machine shares.
    let late = header
        .started_at_monotonic_ns
        .saturating_sub(timed.start_ns)
        .min(timed.wall_time_ns.saturating_sub(last_end));
    let trace = Trace::starting_at(timed.start_ns);
    let mut ran = Vec::new();
    for line in &lines[1..] {
        match line {
            // the spans keep their order, so each one's releases name the same spans here.
            Line::Span(span) => {
                let shift = timed.start_ns + late;
                let released: Vec<shikumi_trace::Release> = span
                    .released()
                    .iter()
                    .map(|release| shifted(release, shift))
                    .collect();
                // a release part way through a unit's step names that span by its unit.
                let unit = span
                    .unit()
                    .map(|unit| shikumi_trace::UnitName::new(unit.as_str()))
                    .transpose()
                    .map_err(|error| format!("a span's unit: {error}"))?;
                trace.record(
                    span.step(),
                    unit.as_ref(),
                    &released,
                    shift + span.start_ns(),
                    shift + span.end_ns(),
                );
            }
            Line::Unit(unit) => {
                if let UnitOutcome::Ran { run, .. } = unit.outcome {
                    let by = match run {
                        Run::Derivation => Executor::Derivation,
                        Run::OwnedSandbox { .. } => Executor::OwnedSandbox,
                    };
                    if by != executor {
                        return Err(format!(
                            "{} ran under {by:?}, not the {executor:?} asked for",
                            unit.unit
                        ));
                    }
                    ran.push(unit.unit.as_str().to_owned());
                }
            }
            Line::Header(_) => return Err("the trace has a second header".to_owned()),
            Line::Build(_)
            | Line::Failed(_)
            | Line::Wake(_)
            | Line::LockWait(_)
            | Line::Wait(_)
            | Line::Publish(_)
            | Line::Landing(_) => {}
        }
    }
    Ok((trace, ran, late))
}

/// what a build's trace says of its waits: every step past the late bound, and its critical path
/// over the build's `wall_ns`, whose trace started `before_ns` after the timer did.
fn waits(
    lines: &[Line],
    before_ns: u64,
    wall_ns: u64,
    tail: shikumi_trace::Tail,
) -> (Vec<LateStep>, Vec<Stretch>) {
    let spans = steps::spans(lines);
    let late = shikumi_trace::past_bound(&spans)
        .iter()
        .map(LateStep::of)
        .collect();
    let units: Vec<shikumi_trace::UnitLine> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some(unit.clone()),
            _ => None,
        })
        .collect();
    (
        late,
        Stretch::path(&spans, &units, before_ns, wall_ns, tail),
    )
}

/// when the build's trace at `path` was written, as nanoseconds after its timer started at the
/// monotonic-clock reading `start_ns`: its last modification, which is on the realtime clock, put
/// on the monotonic one by a reading of each taken together now. none if the file's time can't
/// be read or falls before the timer, since then nothing can be told apart by it.
fn written(path: &Path, start_ns: u64) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let (now, now_ns) = (std::time::SystemTime::now(), shikumi_trace::monotonic_ns());
    let ago = u64::try_from(now.duration_since(modified).ok()?.as_nanos()).ok()?;
    now_ns.checked_sub(ago)?.checked_sub(start_ns)
}

/// how many of the workspace's packages had a unit run: a unit is named for its package, its
/// version and what it makes, so a package's units begin with its prefix, `<name>-<version>-`.
fn crates_built(prefixes: &[String], ran: &[String]) -> u32 {
    let built = prefixes
        .iter()
        .filter(|prefix| ran.iter().any(|unit| unit.starts_with(prefix.as_str())))
        .count();
    u32::try_from(built).unwrap_or(u32::MAX)
}

/// refuses a round in which two Shikumi builds, each with its state under one of `states`,
/// recorded an output at the same store path, naming the paths: the second build would have found
/// the first's outputs in the store, and its rows would measure a warm store as a cold one.
pub(crate) async fn distinct_outputs(states: &[PathBuf]) -> Result<(), String> {
    let states = states.to_vec();
    shikumi_parallel::start_blocking(move || {
        let recorded = states
            .iter()
            .map(|state| {
                Ok(state_copy(state, outputs)?
                    .into_iter()
                    .map(|(_, output)| output.base_name().to_owned())
                    .collect())
            })
            .collect::<Result<Vec<Vec<String>>, String>>()?;
        match shared(&recorded).as_slice() {
            [] => Ok(()),
            shared => Err(format!(
                "the round's Shikumi builds recorded {} outputs at the same store paths, such as {}",
                shared.len(),
                shared.iter().take(3).cloned().collect::<Vec<_>>().join(", ")
            )),
        }
    })
    .await
    .expect("reading state databases doesn't panic")
}

/// the paths more than one of `recorded` holds, sorted.
fn shared(recorded: &[Vec<String>]) -> Vec<String> {
    let mut holders: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for paths in recorded {
        let distinct: std::collections::BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        for path in distinct {
            *holders.entry(path).or_default() += 1;
        }
    }
    holders
        .into_iter()
        .filter(|&(_, holders)| holders > 1)
        .map(|(path, _)| path.to_owned())
        .collect()
}

/// copies the state database of the build whose `XDG_STATE_HOME` is `state` to `to`, opening it
/// read-only, with SQLite's online backup: the bench's own state crate can be newer than the
/// candidate that wrote it, and opening a database brings its schema up to the opener's version,
/// which the candidate would then refuse.
pub(crate) fn copy_state(state: &Path, to: &Path) -> Result<(), String> {
    backup_state(&StateDir::in_state_home(state).database(), to)
}

fn backup_state(source: &Path, copy: &Path) -> Result<(), String> {
    if let Some(parent) = copy.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    rusqlite::Connection::open_with_flags(
        source,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .and_then(|opened| opened.backup(rusqlite::MAIN_DB, copy, rusqlite::backup::NO_PROGRESS))
    .map_err(|e| format!("copying {} to {}: {e}", source.display(), copy.display()))
}

/// runs `read` on a copy of the state database of the build whose `XDG_STATE_HOME` is `state`,
/// made as [`copy_state`] makes one, and removes the copy; the state crate opens, and migrates,
/// the copy beside it.
fn state_copy<T>(
    state: &Path,
    read: impl FnOnce(&Database) -> Result<T, String>,
) -> Result<T, String> {
    let source = StateDir::in_state_home(state).database();
    let mut dir = state.as_os_str().to_owned();
    dir.push(".read");
    let dir = PathBuf::from(dir);
    let removed = |dir: &Path| match shikumi_tree::remove_tree(dir) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("removing {}: {error}", dir.display()))
        }
        _ => Ok(()),
    };
    removed(&dir)?;
    let copy = StateDir::in_state_home(&dir).database();
    backup_state(&source, &copy)?;
    let read = Database::open(&copy)
        .map_err(|e| e.to_string())
        .and_then(|database| read(&database));
    removed(&dir)?;
    read
}

/// every unit's action and output, as the build's own state database recorded them.
fn outputs(
    database: &Database,
) -> Result<Vec<(shikumi_derivation::StorePath, shikumi_derivation::StorePath)>, String> {
    let mut entries = database
        .read(|read| read.action_entries())
        .map_err(|e| e.to_string())?;
    entries.sort();
    Ok(entries)
}

/// one build's action index, as its state database at `state` recorded it, which Shikumi's check
/// of the derivations two builds differ on reads and writes.
#[derive(Debug, Clone)]
pub(crate) struct Side {
    pub(crate) entries: Vec<(shikumi_derivation::StorePath, shikumi_derivation::StorePath)>,
    pub(crate) state: PathBuf,
}

/// the derivations each of a timed build's and its reference's state databases marks as giving
/// different bytes from one build to the next, among those nominated to Shikumi's check.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Marked {
    pub(crate) candidate: std::collections::BTreeSet<shikumi_derivation::StorePath>,
    pub(crate) reference: std::collections::BTreeSet<shikumi_derivation::StorePath>,
}

/// the derivations both builds ran that gave different outputs: what the bench nominates to
/// Shikumi's check. a derivation only one ran was given another input, and isn't nominated.
pub(crate) fn nominated(candidate: &Side, reference: &Side) -> Vec<shikumi_derivation::StorePath> {
    let theirs: std::collections::HashMap<_, _> = reference.entries.iter().cloned().collect();
    candidate
        .entries
        .iter()
        .filter(|(drv, output)| theirs.get(drv).is_some_and(|their| their != output))
        .map(|(drv, _)| drv.clone())
        .collect()
}

/// a timed build's outputs held to its reference's. the marked sets come from each side's state
/// database and have to be the same: a mismatch refuses the row. with none marked, every action is
/// compared. with some, the digests leave out each marked derivation and every derivation only
/// one side ran, which a marked input gave other bytes to, since every other action both ran is
/// held to the same output; a nominated derivation the check found reproducible stays in, and
/// refuses the row.
pub(crate) fn compare(
    candidate: &Side,
    reference: &Side,
    marked: &Marked,
) -> Result<Identity, RowError> {
    if marked.candidate != marked.reference {
        let names = |set: &std::collections::BTreeSet<shikumi_derivation::StorePath>| {
            set.iter()
                .map(|drv| drv.base_name().to_owned())
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(RowError::Refused(format!(
            "the build's state database marks [{}] as giving different bytes from one build to the next, and its reference's marks [{}]",
            names(&marked.candidate),
            names(&marked.reference)
        )));
    }
    if marked.candidate.is_empty() {
        return Ok(Identity::Compared {
            outputs: identity(&candidate.entries),
            reference: identity(&reference.entries),
            coverage: Some(crate::record::Coverage::whole(candidate.entries.len())),
        });
    }
    let ran = |side: &Side| -> std::collections::HashSet<shikumi_derivation::StorePath> {
        side.entries.iter().map(|(drv, _)| drv.clone()).collect()
    };
    let (ours, theirs) = (ran(candidate), ran(reference));
    // TODO: hold every action both sides ran to the same output again once Shikumi's trust layer
    // for outputs that differ per build lands. until then nothing records the input a marked
    // derivation's dependents were built from, so they can't be verified, and only Shikumi's own
    // marks are left out, with the coverage saying how much was compared.
    let kept = |side: &Side, other: &std::collections::HashSet<_>| {
        side.entries
            .iter()
            .filter(|(drv, _)| !marked.candidate.contains(drv) && other.contains(drv))
            .cloned()
            .collect::<Vec<_>>()
    };
    let (compared, held) = (kept(candidate, &theirs), kept(reference, &ours));
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Ok(Identity::Compared {
        outputs: identity(&compared),
        reference: identity(&held),
        coverage: Some(crate::record::Coverage {
            compared: count(compared.len()),
            actions: count(candidate.entries.len()),
            marked: count(marked.candidate.len()),
        }),
    })
}

/// runs Shikumi's build-twice check of `nominated` against each side's state database, through
/// the daemon at `socket`, and reads back which of them each marks. returns the outputs the
/// check's builds gave, every one of a derivation the round's builds made, for the round to delete
/// with the rest of what it added.
pub(crate) async fn marked(
    socket: &Path,
    sides: [&Side; 2],
    nominated: &[shikumi_derivation::StorePath],
) -> Result<(Marked, Vec<String>), String> {
    let dir = StoreDir::default();
    let store = WorkerStore::connect(
        Endpoint::Socket(socket.to_owned()),
        dir.clone(),
        NonZeroUsize::MIN,
    )
    .await
    .map_err(|e| format!("connecting to {}: {e}", socket.display()))?;
    let mut marks = Vec::with_capacity(2);
    let mut added = Vec::new();
    for side in sides {
        let database = Database::open(&StateDir::in_state_home(&side.state).database())
            .map_err(|e| e.to_string())?;
        let built = shikumi_push::check_reproducibility(&store, &database, nominated)
            .await
            .map_err(|e| format!("Shikumi's check of the derivations the builds differ on: {e}"))?;
        added.extend(built.iter().map(|path| dir.display(path)));
        let wanted = nominated.to_vec();
        let found = database
            .read(move |read| read.reproducibility(&wanted))
            .map_err(|e| e.to_string())?;
        marks.push(
            found
                .into_iter()
                .filter(|(_, state)| {
                    matches!(state, shikumi_state::Reproducibility::Irreproducible(_))
                })
                .map(|(drv, _)| drv)
                .collect(),
        );
    }
    let reference = marks.pop().unwrap_or_default();
    let candidate = marks.pop().unwrap_or_default();
    Ok((
        Marked {
            candidate,
            reference,
        },
        added,
    ))
}

/// one digest of a build's actions and the outputs they gave. outputs are content-addressed, so
/// two builds agree on it exactly when every unit gave the same bytes.
fn identity(entries: &[(shikumi_derivation::StorePath, shikumi_derivation::StorePath)]) -> Sha256 {
    let mut text = String::new();
    for (action, output) in entries {
        text.push_str(&action.to_string());
        text.push('\t');
        text.push_str(&output.to_string());
        text.push('\n');
    }
    Sha256::of(text.as_bytes())
}

/// `release` as a monotonic-clock reading `shift` after the trace it was written against started,
/// which is what recording it again takes.
fn shifted(release: &shikumi_trace::Release, shift: u64) -> shikumi_trace::Release {
    release
        .map_times(|at| Some(shift + at))
        .expect("a shift gives every time")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> shikumi_derivation::StorePath {
        shikumi_derivation::StorePath::from_base_name(&format!(
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}"
        ))
        .unwrap()
    }

    /// an action index of `(derivation, output)` names.
    fn side(entries: &[(&str, &str)]) -> Side {
        Side {
            entries: entries
                .iter()
                .map(|(drv, output)| (path(drv), path(output)))
                .collect(),
            state: PathBuf::new(),
        }
    }

    fn marked(names: &[&str]) -> Marked {
        let set: std::collections::BTreeSet<_> = names.iter().map(|name| path(name)).collect();
        Marked {
            candidate: set.clone(),
            reference: set,
        }
    }

    fn digests(identity: Identity) -> (Sha256, Sha256, Option<crate::record::Coverage>) {
        match identity {
            Identity::Compared {
                outputs,
                reference,
                coverage,
            } => (outputs, reference, coverage),
            other => panic!("{other:?} isn't a comparison"),
        }
    }

    // a derivation both state databases mark, the clock's script run here, gives each side other
    // bytes, and each side builds what reads it as a derivation of its own: the comparison leaves
    // both out, holds every other action, and says how much it compared. the bench nominates only
    // what both sides ran with different outputs.
    #[test]
    fn a_marked_derivation_and_what_it_gave_other_inputs_are_left_out() {
        let ours = side(&[
            ("lib.drv", "lib"),
            ("run.drv", "run-1"),
            ("reader-1.drv", "reader-1"),
        ]);
        let theirs = side(&[
            ("lib.drv", "lib"),
            ("run.drv", "run-2"),
            ("reader-2.drv", "reader-2"),
        ]);
        assert_eq!(nominated(&ours, &theirs), vec![path("run.drv")]);
        let (outputs, reference, coverage) =
            digests(compare(&ours, &theirs, &marked(&["run.drv"])).unwrap());
        assert_eq!(outputs, reference);
        assert_eq!(
            coverage,
            Some(crate::record::Coverage {
                compared: 1,
                actions: 3,
                marked: 1,
            })
        );
    }

    // a wrong output outside the marked cone is still compared, and differs; a nominated
    // derivation the check found reproducible isn't marked, so it stays in, and differs.
    #[test]
    fn a_wrong_output_outside_the_cone_and_a_reproducible_nominee_still_differ() {
        let ours = side(&[("lib.drv", "lib-planted-wrong"), ("run.drv", "run-1")]);
        let theirs = side(&[("lib.drv", "lib"), ("run.drv", "run-2")]);
        let (outputs, reference, _) =
            digests(compare(&ours, &theirs, &marked(&["run.drv"])).unwrap());
        assert_ne!(outputs, reference, "a planted wrong output was left out");
        let ours = side(&[("lib.drv", "lib-1")]);
        let theirs = side(&[("lib.drv", "lib-2")]);
        assert_eq!(nominated(&ours, &theirs), vec![path("lib.drv")]);
        let (outputs, reference, coverage) =
            digests(compare(&ours, &theirs, &Marked::default()).unwrap());
        assert_ne!(outputs, reference, "a reproducible nominee was left out");
        // with nothing marked, the record still says it compared every action.
        assert_eq!(coverage, Some(crate::record::Coverage::whole(1)));
    }

    // the marked set is Shikumi's on both sides: two state databases that mark different
    // derivations refuse the row, naming both sets.
    #[test]
    fn marked_sets_that_differ_between_the_sides_refuse_the_row() {
        let ours = side(&[("run.drv", "run-1")]);
        let theirs = side(&[("run.drv", "run-2")]);
        let differ = Marked {
            candidate: [path("run.drv")].into(),
            reference: std::collections::BTreeSet::new(),
        };
        match compare(&ours, &theirs, &differ) {
            Err(RowError::Refused(why)) => assert!(why.contains("run.drv"), "{why}"),
            other => panic!("the row wasn't refused: {other:?}"),
        }
    }
    use crate::record::CpuTime;

    /// a trace's header line at the trace crate's own version.
    fn header(started_ms: u64, monotonic_ns: u64) -> String {
        format!(
            "{{\"kind\":\"header\",\"schema_version\":{{\"major\":{},\"minor\":{}}},\
             \"started_at_unix_ms\":{started_ms},\"started_at_monotonic_ns\":{monotonic_ns}}}",
            shikumi_trace::TraceVersion::MAJOR,
            shikumi_trace::TraceVersion::MINOR
        )
    }

    // a build the bench runs keeps Shikumi's cache inside its own state, so the outputs it caches
    // are the job's, go with the job's trees, and never meet the user's own cache.
    #[test]
    fn a_build_keeps_its_cache_inside_its_state() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state-0");
        let backend = Shikumi {
            selection: Selection::Default,
            shikumi: PathBuf::from("shikumi"),
            toolchain: directory.path().join("toolchain"),
            slots: NonZeroUsize::MIN,
            socket: PathBuf::from("/nix/var/nix/daemon-socket/socket"),
            cargo_home: None,
            machine: crate::measure::machine(None).unwrap(),
            environment: NixEnvironment::Host,
            run: crate::record::RunIdentity {
                commit: crate::record::Commit::new("3a0bd5a0b432f2d07237e04e4c460cdd7939ce6d")
                    .unwrap(),
                repetition: 0,
                built: None,
                placement: None,
            },
            sessions: None,
        };
        let command = command(
            &backend,
            directory.path(),
            Executor::OwnedSandbox,
            &state,
            None,
        )
        .unwrap();
        let env: std::collections::HashMap<_, _> = command
            .get_envs()
            .map(|(name, value)| (name.to_owned(), value.map(ToOwned::to_owned)))
            .collect();
        assert_eq!(
            env.get(std::ffi::OsStr::new("XDG_CACHE_HOME")),
            Some(&Some(state.join("cache").into_os_string())),
            "{env:?}"
        );
    }

    // a candidate an older Shikumi built keeps its state database as it wrote it when the bench
    // reads it: its version, so its own next build opens it, and its bytes. the copy the bench
    // read goes with the read.
    #[test]
    fn reading_a_candidates_state_leaves_its_database_as_it_wrote_it() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state-0");
        let database = StateDir::in_state_home(&state).database();
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../crates/state/tests/fixtures/v6.sqlite");
        std::fs::copy(&fixture, &database).unwrap();
        std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).unwrap();
        let written = std::fs::read(&database).unwrap();
        state_copy(&state, outputs).unwrap();
        let version: i64 = rusqlite::Connection::open_with_flags(
            &database,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap()
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
        assert_eq!(
            version, 6,
            "reading the state migrated the candidate's database"
        );
        assert!(
            std::fs::read(&database).unwrap() == written,
            "reading the state changed the candidate's database"
        );
        let left: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["state-0"], "the read's copy stayed");
    }

    // outputs two builds both recorded are named, each once, whatever else either holds; builds
    // that share nothing pass.
    #[test]
    fn outputs_two_builds_share_are_named() {
        let of = |paths: &[&str]| {
            paths
                .iter()
                .map(|path| path.to_string())
                .collect::<Vec<_>>()
        };
        let recorded = [of(&["a", "b", "b"]), of(&["b", "c"]), of(&["d"])];
        assert_eq!(shared(&recorded), ["b"]);
        assert!(shared(&[of(&["a"]), of(&["c"])]).is_empty());
    }

    // a crate keeps its newest session and the one before it, the work products the older shares
    // with the newer among its files: only the newest's objects are the build's work products.
    #[test]
    fn work_products_count_only_each_crate_s_newest_session() {
        let sessions = tempfile::tempdir().unwrap();
        let krate = sessions.path().join("key/session/p-0abc");
        for (session, objects) in [
            ("s-ho1hx6r9o8-1qjomia-erfgnj6un8", 3),
            ("s-ho1hxgozz9-1llcpyr-2lsvlqh9h2", 2),
            ("s-ho1hxzzzzz-0kguwtp-working", 5),
        ] {
            std::fs::create_dir_all(krate.join(session)).unwrap();
            for object in 0..objects {
                std::fs::write(krate.join(session).join(format!("{object}.o")), "").unwrap();
            }
        }
        std::fs::write(krate.join("s-ho1hxgozz9-1llcpyr.lock"), "").unwrap();
        assert_eq!(work_products(sessions.path()).unwrap(), 2);
    }

    // a short-memory row's sessions are in its namespace's memory filesystem, which outside the
    // namespace is the machine's: they're counted, and said to be in memory, through the
    // namespace, where the worktree's link to them finds nothing from outside.
    #[test]
    fn a_short_memory_row_s_sessions_are_read_through_its_namespace() {
        let root = tempfile::tempdir().unwrap();
        let sessions = shikumi_rust::sessions_dir(root.path());
        std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
        let private = crate::memory_fs::Private::start(16 << 20).unwrap();
        let mut command = std::process::Command::new("sh");
        command
            .args([
                "-c",
                "d=/dev/shm/bench-sessions/key/session/p-0abc/s-ho1hx6r9o8-1qjomia-erfgnj6un8 \
                 && mkdir -p $d && : > $d/0.o && ln -s /dev/shm/bench-sessions \"$1\"",
                "sh",
            ])
            .arg(&sessions);
        private.join(&mut command).unwrap();
        let made = command.output().unwrap();
        assert!(made.status.success(), "{made:?}");
        assert_eq!(
            sessions_after(root.path(), Some(private.view())).unwrap(),
            1
        );
        assert_eq!(sessions_after(root.path(), None).unwrap(), 0);
    }

    // a lock on the file is found by its inode whatever device /proc/locks names, as btrfs names
    // the filesystem's where stat gives the subvolume's, and it counts only for a process that has
    // the file open; a lock on another file, or on the same inode for a process without the file,
    // doesn't.
    #[test]
    fn a_lock_is_found_by_its_file_and_its_holder() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("running.lock");
        std::fs::write(&file, "").unwrap();
        let meta = std::fs::metadata(&file).unwrap();
        // a device other than the one stat gives, as on btrfs.
        let elsewhere = format!(
            "{:02x}:{:02x}:{}",
            rustix::fs::major(meta.dev()),
            rustix::fs::minor(meta.dev()) + 1,
            meta.ino()
        );
        let held = format!("1: FLOCK  ADVISORY  READ 4242 {elsewhere} 0 EOF\n");
        assert!(lock_held(&held, &meta, |pid| pid == 4242));
        assert!(!lock_held(&held, &meta, |_| false));
        let other = format!("1: FLOCK  ADVISORY  READ 4242 {elsewhere}0 0 EOF\n");
        assert!(!lock_held(&other, &meta, |_| true));
        assert!(!lock_held("", &meta, |_| true));
    }

    // this process holds a file it opened, by its /proc/self/fd links, and not one it didn't.
    #[test]
    fn a_process_holds_the_files_it_has_open() {
        let directory = tempfile::tempdir().unwrap();
        let (open, closed) = (
            directory.path().join("open"),
            directory.path().join("closed"),
        );
        let _file = std::fs::File::create(&open).unwrap();
        std::fs::write(&closed, "").unwrap();
        assert!(holds_open(std::process::id(), &open));
        assert!(!holds_open(std::process::id(), &closed));
    }

    // a work directory given relative reaches Shikumi as an absolute state home, which it keeps
    // rather than falling back to the user's own directory.
    #[test]
    fn a_relative_state_reaches_a_build_absolute() {
        let given = Path::new("work/round-0/state");
        let home = state_home(given).unwrap();
        assert!(home.is_absolute(), "{}", home.display());
        assert!(home.ends_with(given));
    }

    /// a trace that started `started_ms` milliseconds into both clocks, the monotonic one as
    /// [`timed`]'s timer reads it.
    fn lines(started_ms: u64, run: &str) -> Vec<Line> {
        let monotonic = started_ms * 1_000_000;
        let text = format!(
            "{}\n\
             {{\"kind\":\"span\",\"step\":\"connect\",\"unit\":null,\"start_ns\":0,\"end_ns\":100,\
             \"released\":[{{\"kind\":\"start\"}}]}}\n\
             {{\"kind\":\"span\",\"step\":\"compile\",\"unit\":\"c0001-0.1.0-codegen\",\
             \"start_ns\":200,\"end_ns\":900,\"released\":[{{\"kind\":\"after\",\"span\":0}}]}}\n\
             {{\"kind\":\"unit\",\"unit\":\"c0001-0.1.0-codegen\",\"outcome\":{{\"kind\":\"ran\",\"run\":{run},\"provenance\":\"asserted\"}}}}\n",
            header(started_ms, monotonic)
        );
        shikumi_trace::read(&text).unwrap()
    }

    const OWNED: &str = r#"{"executor":"owned-sandbox","fused":false,"seeded":false}"#;

    /// a build whose timer started `started_ms` milliseconds into both clocks.
    fn timed(started_ms: u64, wall_time_ns: u64) -> Timed {
        Timed {
            started_at_unix_ms: started_ms,
            start_ns: started_ms * 1_000_000,
            wall_time_ns,
            cpu: CpuReading {
                job: None,
                machine: CpuTime::default(),
            },
            owner_wait_ns: None,
            counts: None,
            said_ns: None,
            peak_memory_bytes: None,
            conditions: None,
            load: None,
        }
    }

    // the trace starts inside the command, a few milliseconds after the timer: its spans move
    // later by that much, and never so far that one ends after the build did.
    #[test]
    fn a_trace_is_placed_after_the_timer_and_never_past_the_build() {
        let (trace, ran, _) = rebuild(
            &lines(1_000, OWNED),
            &timed(997, 3_000_000_000),
            Executor::OwnedSandbox,
        )
        .unwrap();
        assert_eq!(ran, ["c0001-0.1.0-codegen"]);
        let steps = steps::of(trace).unwrap();
        let connect = steps
            .buckets
            .iter()
            .find(|b| b.step == shikumi_trace::Step::Connect.into());
        assert_eq!(connect.unwrap().first_start_ns, 3_000_000);
        let (trace, _, _) = rebuild(
            &lines(1_000, OWNED),
            &timed(997, 1_000),
            Executor::OwnedSandbox,
        )
        .unwrap();
        let steps = steps::of(trace).unwrap();
        assert!(steps.buckets.iter().all(|b| b.last_end_ns <= 1_000));
    }

    // the trace starts a few milliseconds after the timer, while the command starts up: that's
    // the critical path's start-up, not time after its last step.
    #[test]
    fn a_trace_started_after_the_timer_puts_the_gap_in_start_up() {
        let timed = timed(997, 3_000_000_000);
        let lines = lines(1_000, OWNED);
        let (_, _, before_ns) = rebuild(&lines, &timed, Executor::OwnedSandbox).unwrap();
        let (_, path) = waits(&lines, before_ns, timed.wall_time_ns, Default::default());
        let spent = |on| {
            path.iter()
                .find(|stretch| stretch.on == crate::retired::OnPath::Current(on))
                .map_or(0, |stretch| stretch.ns)
        };
        assert_eq!(spent(shikumi_trace::Critical::Startup), 3_000_000);
        assert_eq!(
            spent(shikumi_trace::Critical::Ended),
            3_000_000_000 - 3_000_000 - 900
        );
    }

    // a step released part way through a unit's compile, as a fused pair's metadata is, keeps
    // its unit and the compile's when the trace is placed on the timer's clock, so the release
    // still names a span that covers it.
    #[test]
    fn a_release_part_way_through_a_compile_survives_the_placing() {
        let lines = shikumi_trace::read(&format!(
            "{}\n\
             {{\"kind\":\"span\",\"step\":\"connect\",\"unit\":null,\"start_ns\":0,\"end_ns\":100,\
             \"released\":[{{\"kind\":\"start\"}}]}}\n\
             {{\"kind\":\"span\",\"step\":\"compile\",\"unit\":\"c0001-0.1.0-codegen\",\
             \"start_ns\":200,\"end_ns\":900,\"released\":[{{\"kind\":\"after\",\"span\":0}}]}}\n\
             {{\"kind\":\"span\",\"step\":\"output-add\",\"unit\":\"c0001-0.1.0-codegen\",\
             \"start_ns\":500,\"end_ns\":600,\"released\":[{{\"kind\":\"partway\",\
             \"step\":\"compile\",\"unit\":\"c0001-0.1.0-codegen\",\"at_ns\":500}}]}}\n",
            header(1_000, 1_000_000_000)
        ))
        .unwrap();
        let (trace, _, _) =
            rebuild(&lines, &timed(1_000, 3_000_000_000), Executor::OwnedSandbox).unwrap();
        let finished = trace
            .finish()
            .expect("the placed trace keeps the trace's rules");
        let units: Vec<Option<&str>> = finished
            .spans
            .iter()
            .map(|span| span.unit().map(|unit| unit.as_str()))
            .collect();
        assert_eq!(
            units,
            [
                None,
                Some("c0001-0.1.0-codegen"),
                Some("c0001-0.1.0-codegen")
            ]
        );
    }

    #[test]
    fn a_unit_another_executor_ran_is_refused() {
        let error = rebuild(
            &lines(1_000, r#"{"executor":"derivation"}"#),
            &timed(1_000, 1_000_000),
            Executor::OwnedSandbox,
        )
        .err()
        .unwrap();
        assert!(error.contains("not the OwnedSandbox asked for"), "{error}");
    }

    // a crate counts once however many of its units ran, and a name that only starts like another
    // crate's isn't that crate.
    #[test]
    fn a_crate_is_built_once_whichever_of_its_units_ran() {
        let ran = [
            "c0001-0.1.0-metadata",
            "c0001-0.1.0-codegen",
            "c0001-0.1.0-test-lib",
            "c00010-0.1.0-codegen",
        ]
        .map(str::to_owned);
        let prefixes = ["c0001-0.1.0-", "c0002-0.1.0-", "c0010-0.1.0-"].map(str::to_owned);
        assert_eq!(crates_built(&prefixes, &ran), 1);
    }

    // what a row says of its units' warm state is what the build did: none when no output is in
    // the incremental family or a derivation built it, as many seeded units as the trace says,
    // whatever a cold build usually does, and the work products its sessions line says were
    // reused.
    #[test]
    fn a_row_s_warm_state_is_what_its_build_recorded() {
        let family = |name: &str| Some(shikumi_contract::Family::new(name).unwrap());
        let ran = |name: &str, seeded: bool| {
            Line::Unit(shikumi_trace::UnitLine {
                unit: Text::new(name).unwrap(),
                outcome: UnitOutcome::Ran {
                    run: Run::OwnedSandbox {
                        fused: false,
                        seeded,
                    },
                    provenance: shikumi_trace::Provenance::Asserted,
                },
                tool: None,
                parts: Vec::new(),
                holds: Vec::new(),
                ran_out: None,
                session_ran_out: None,
                irreproducible: None,
            })
        };
        let incremental = [family("rust-dev"), family("rust-dev-incremental")];
        let lines = [ran("a", true), ran("b", true), ran("c", false)];
        assert_eq!(
            warm_state(
                &lines,
                Executor::OwnedSandbox,
                &[family("rust-dev"), None],
                (5, 2),
                None,
            ),
            Ok(None),
            "no unit was incremental"
        );
        let error =
            warm_state(&lines, Executor::OwnedSandbox, &incremental, (5, 2), None).unwrap_err();
        assert!(
            error.contains("don't say what its sessions reused"),
            "{error}"
        );
        let mut lines = lines.to_vec();
        let keeps_none = shikumi_trace::BuildLine {
            source_bytes_sent: 1,
            output_bytes_sent: 1,
            reused: None,
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
            memory: None,
        };
        lines.push(Line::Build(keeps_none.clone()));
        assert_eq!(
            warm_state(&lines, Executor::Derivation, &incremental, (5, 2), None),
            Ok(None),
            "a derivation build keeps no sessions"
        );
        assert!(
            warm_state(&lines, Executor::OwnedSandbox, &incremental, (5, 2), None).is_err(),
            "an owned build that says it keeps no sessions, with no owner that kept them, passed"
        );
        assert!(
            warm_state(
                &lines,
                Executor::OwnedSandbox,
                &incremental,
                (5, 2),
                Some(3)
            )
            .is_err(),
            "an owned build whose line says it keeps no sessions passed on its owner's count"
        );
        // a build counts the sessions it kept itself and its owner those it was handed; the row
        // takes their sum, with none from an owner handed nothing.
        lines.pop();
        lines.push(Line::Build(shikumi_trace::BuildLine {
            source_bytes_sent: 1,
            output_bytes_sent: 1,
            reused: Some(4),
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
            memory: None,
        }));
        for (owner, reused) in [(Some(3), 7), (None, 4)] {
            assert_eq!(
                warm_state(&lines, Executor::OwnedSandbox, &incremental, (5, 2), owner),
                Ok(Some(Warm {
                    seeded: 2,
                    seeded_outputs: 2,
                    work_products: 5,
                    reused
                })),
                "the owner's count is {owner:?}"
            );
        }
    }

    // an output keeps the lineage of the run that made it: a seeded run's output counts in every
    // later build that finds it in the index, until a run from an empty start replaces it.
    #[test]
    fn a_kept_output_keeps_whether_a_seeded_run_made_it() {
        let unit = |name: &str, outcome: UnitOutcome| {
            Line::Unit(shikumi_trace::UnitLine {
                unit: Text::new(name).unwrap(),
                outcome,
                tool: None,
                parts: Vec::new(),
                holds: Vec::new(),
                ran_out: None,
                session_ran_out: None,
                irreproducible: None,
            })
        };
        let ran = |seeded| UnitOutcome::Ran {
            run: Run::OwnedSandbox {
                fused: false,
                seeded,
            },
            provenance: shikumi_trace::Provenance::Asserted,
        };
        let mut lineage = Lineage::default();
        assert_eq!(
            lineage.after(&[unit("a", ran(false)), unit("b", ran(false))]),
            0
        );
        assert_eq!(
            lineage.after(&[unit("a", ran(true)), unit("b", UnitOutcome::Reused)]),
            1
        );
        assert_eq!(
            lineage.after(&[
                unit("a", UnitOutcome::Reused),
                unit("b", UnitOutcome::Reused)
            ]),
            1,
            "a build that ran nothing keeps the seeded output"
        );
        assert_eq!(
            lineage.after(&[unit("a", ran(false)), unit("b", UnitOutcome::Reused)]),
            0
        );
    }
}
