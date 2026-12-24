//! the overhead measurement: the overhead fixture's units built by the engine, through either
//! executor, one record per build. docs/bench/fixtures.md, under "An overhead fixture", says what
//! each shape's record measures. each build's units are new to the store, so every one of them
//! runs. [`again`] measures a command that finds its work done instead.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;
use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_contract::{Identifier, Sha256, Text};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Plan, Produced, Unit};
use shikumi_outputs::{Asking, Generations, Rooted};
use shikumi_state::Database;
use shikumi_trace::{BuildLine, Chain, Outcome as UnitOutcome, Step, Trace, monotonic_ns, unix_ms};
use shikumi_transport::{CliStore, Endpoint, StoreTransport, Trust, WorkerStore};

use crate::fixture::overhead::{self, Shape, UnitGraph};
use crate::measure::CpuReading;
use crate::record::{
    Candidate, Cpu, Fixture, Identity, Machine, Mechanism, NixEnvironment, Outcome, Record,
    RecordParts, RunIdentity, Scenario, Transport,
};
use crate::steps;

/// what an overhead measurement runs.
#[derive(Debug, Clone)]
pub struct Overhead {
    pub shape: Shape,
    pub units: NonZeroU32,
    /// what every unit's builder does.
    pub action: overhead::Action,
    pub executor: Executor,
    pub iterations: u32,
    pub machine: Machine,
    pub environment: NixEnvironment,
    /// the static busybox each unit runs, at `<package>/bin/busybox` in the store.
    pub busybox: PathBuf,
    /// the package of the program every derivation starts with, a store path.
    pub witness: PathBuf,
    pub socket: PathBuf,
    pub work_dir: PathBuf,
    /// units run at once, and connections in each of the transport's pools.
    pub slots: NonZeroUsize,
    pub run: RunIdentity,
    /// the memory filesystem the builds' memory root is on, which each iteration's end sweeps.
    pub memory: PathBuf,
}

/// the fixture's units as a plan: each one's action makes its output, named after the unit and
/// the build, so no build finds another's outputs. a fan-in unit declares every unit it reaches as
/// an input, as the Rust backend declares every library a crate reaches, so its action names, and
/// its sandbox binds, as many paths as such a crate's.
#[derive(Debug)]
struct Units {
    units: Vec<Unit>,
    names: Vec<String>,
    /// what every unit's program does.
    action: overhead::Action,
    busybox: Busybox,
    system: String,
}

/// the static busybox every unit runs, which a sized output is also made of.
#[derive(Debug, Clone)]
struct Busybox {
    package: StorePath,
    /// the binary's path, the same on the host and in a sandbox, since the store is bound at its
    /// own directory.
    binary: PathBuf,
    /// how long the binary is.
    bytes: NonZeroU64,
    /// the package of the program each unit's derivation starts with.
    witness: StorePath,
}

impl Busybox {
    /// the busybox at `binary`, `<package>/bin/busybox` in the store, and the witness package at
    /// `witness`.
    fn at(binary: PathBuf, witness: &Path) -> Result<Self, String> {
        let package = StoreDir::default()
            .parse(
                &binary
                    .ancestors()
                    .nth(2)
                    .ok_or("busybox is at <package>/bin/busybox")?
                    .to_string_lossy(),
            )
            .map_err(|e| e.to_string())?;
        let length = std::fs::metadata(&binary)
            .map_err(|e| format!("reading {}: {e}", binary.display()))?
            .len();
        let bytes =
            NonZeroU64::new(length).ok_or_else(|| format!("{} is empty", binary.display()))?;
        Ok(Self {
            package,
            binary,
            bytes,
            witness: StoreDir::default()
                .parse(&witness.to_string_lossy())
                .map_err(|e| e.to_string())?,
        })
    }

    /// how many whole copies of the binary a sized output is cut from.
    fn copies(&self, output_bytes: NonZeroU64) -> u64 {
        output_bytes.get().div_ceil(self.bytes.get())
    }

    /// a unit's action, named `name`, for `system`: this busybox doing what `does` says.
    fn action(&self, name: &str, system: &str, does: overhead::Action) -> Result<Action, String> {
        let program = Action::new(
            StoreName::new(name.to_owned()).map_err(|e| e.to_string())?,
            Family::new("overhead").map_err(|e| e.to_string())?,
            Work::Compile,
            Writes::Directory,
            system,
            Program {
                package: self.package.clone(),
                path: "bin/busybox".to_owned(),
            },
            self.witness.clone(),
        );
        Ok(doing(program, does, self))
    }
}

impl Units {
    fn new(graph: &UnitGraph, salt: &str, busybox: Busybox) -> Self {
        let index: std::collections::HashMap<&str, usize> = graph
            .units()
            .iter()
            .enumerate()
            .map(|(i, unit)| (unit.name.as_str(), i))
            .collect();
        let direct: Vec<Vec<usize>> = graph
            .units()
            .iter()
            .map(|unit| {
                unit.inputs
                    .iter()
                    .map(|input| index[input.as_str()])
                    .collect()
            })
            .collect();
        let inputs = match graph.shape() {
            Shape::Wide | Shape::Chain => direct,
            Shape::FanIn => reach(&direct),
        };
        Self {
            units: graph
                .units()
                .iter()
                .zip(inputs)
                .map(|(unit, inputs)| Unit {
                    name: unit.name.as_str().to_owned(),
                    inputs,
                })
                .collect(),
            names: graph
                .units()
                .iter()
                .map(|unit| format!("{salt}-{}", unit.name))
                .collect(),
            action: graph.action(),
            busybox,
            system: shikumi_derivation::system(),
        }
    }

    /// the first unit that takes no input. every graph starts with one.
    fn first_leaf(&self) -> usize {
        self.units
            .iter()
            .position(|unit| unit.inputs.is_empty())
            .expect("a unit's inputs name earlier units, so the first takes none")
    }

    /// the same units with the first leaf's output renamed, so its action and the actions of the
    /// units that take its output are new. the rest are as they were.
    fn edited(mut self, salt: &str) -> Self {
        let leaf = self.first_leaf();
        self.names[leaf] = format!("{salt}-edited-{}", self.units[leaf].name);
        self
    }

    /// how many units an edit of the first leaf runs: the leaf and the units that take its output.
    /// those remake their empty outputs under unchanged names, and both executors address an
    /// output by its content, so their outputs are the paths they were and early cutoff stops the
    /// edit there.
    fn run_by_edit(&self) -> usize {
        let leaf = self.first_leaf();
        1 + self
            .units
            .iter()
            .filter(|unit| unit.inputs.contains(&leaf))
            .count()
    }
}

impl Plan for Units {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let mut action = self
            .busybox
            .action(&self.names[unit], &self.system, self.action)?;
        // a chain's unit doesn't read its input, but takes it, so it can't start before it.
        for input in inputs {
            action = action.input(input.clone());
        }
        Ok(action)
    }
}

/// every unit an input of each unit reaches, its inputs included, earliest first: what a unit
/// that declares its reach takes. inputs name earlier units, so one pass in order sees each
/// input's reach before the unit that takes it.
fn reach(direct: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut reach: Vec<Vec<usize>> = Vec::with_capacity(direct.len());
    let mut marked = vec![false; direct.len()];
    for inputs in direct {
        let mut reached = Vec::new();
        for &input in inputs {
            for &unit in reach[input].iter().chain(std::iter::once(&input)) {
                if !marked[unit] {
                    marked[unit] = true;
                    reached.push(unit);
                }
            }
        }
        for &unit in &reached {
            marked[unit] = false;
        }
        reached.sort_unstable();
        reach.push(reached);
    }
    reach
}

/// `action` running the busybox applets that do what `does` says, into a file `out` in the output.
/// the output is a directory, as the owned sandbox makes it, and is made here too if it isn't
/// there, as under a daemon. a sized output is the copies of the binary written end to end, then
/// cut to its size. `truncate` shortens it in place, so no pipe's reader stops before its writer.
/// a unit has no PATH, so the shell names each applet through the binary, which its first copy,
/// `$1`, is.
fn doing(action: Action, does: overhead::Action, busybox: &Busybox) -> Action {
    match does {
        overhead::Action::EmptyOutput => action
            .arg("sh")
            .arg("-c")
            .arg(Template::text(
                "\"$1\" mkdir -p \"$0\" && \"$1\" touch \"$0/out\"".to_owned(),
            ))
            .arg(Template::output())
            .arg(Template::text(busybox.binary.to_string_lossy())),
        overhead::Action::PrintedLines { lines } => action
            .arg("sh")
            .arg("-c")
            .arg(Template::text(format!(
                "\"$1\" mkdir -p \"$0\" && \"$1\" touch \"$0/out\" && \"$1\" seq 1 {lines}"
            )))
            .arg(Template::output())
            .arg(Template::text(busybox.binary.to_string_lossy())),
        overhead::Action::RepeatedProgram { bytes } => {
            let mut action = action
                .arg("sh")
                .arg("-c")
                .arg(Template::text(format!(
                    "\"$1\" mkdir -p \"$0\" && \"$1\" cat \"$@\" > \"$0/out\" \
                     && \"$1\" truncate -s {bytes} \"$0/out\""
                )))
                .arg(Template::output());
            for _ in 0..busybox.copies(bytes) {
                action = action.arg(Template::text(busybox.binary.to_string_lossy()));
            }
            action
        }
    }
}

/// writes at `path` what a unit whose action is `does` writes as its output, by running the unit's
/// own command outside the sandbox, so a reference is made the one way an output is. it runs with
/// no environment, as a unit has none but what its action sets.
fn write_as_a_unit(does: overhead::Action, busybox: &Busybox, path: &Path) -> Result<(), String> {
    let action = busybox.action("reference", &shikumi_derivation::system(), does)?;
    let status = std::process::Command::new(&busybox.binary)
        .env_clear()
        .args(action.args(&path.to_string_lossy()))
        // a unit that prints prints for its build's log, never for the bench's own report.
        .stdout(std::process::Stdio::null())
        .status()
        .map_err(|e| format!("running {}: {e}", busybox.binary.display()))?;
    if !status.success() {
        return Err(format!(
            "a unit's command for {} ended with {status}",
            path.display()
        ));
    }
    Ok(())
}

/// the NAR hash of the output every unit of a graph whose action is `action` writes, made in
/// `work_dir` by [`write_as_a_unit`] and streamed through the hash a buffer at a time.
fn output_hash(
    action: overhead::Action,
    busybox: &Busybox,
    work_dir: &Path,
) -> Result<shikumi_derivation::Sha256, String> {
    std::fs::create_dir_all(work_dir)
        .map_err(|e| format!("creating {}: {e}", work_dir.display()))?;
    let path = work_dir.join(format!("reference-output-{}", std::process::id()));
    let hashed = write_as_a_unit(action, busybox, &path).and_then(|()| {
        let mut hashing = shikumi_derivation::Hashing::new(std::io::sink());
        shikumi_derivation::dump_into(&path, &mut hashing)
            .map_err(|e| format!("hashing {}: {e}", path.display()))?;
        Ok(hashing.finish().0)
    });
    let removed = shikumi_tree::remove_tree(&path);
    let hash = hashed?;
    removed.map_err(|e| format!("removing {}: {e}", path.display()))?;
    Ok(hash)
}

/// the digest of the program this process runs.
fn this_program() -> Result<Sha256, String> {
    let path = std::env::current_exe().map_err(|e| format!("finding this program: {e}"))?;
    std::fs::read(&path)
        .map(|bytes| Sha256::of(&bytes))
        .map_err(|e| format!("reading {}: {e}", path.display()))
}

/// a digest over each unit's name and output NAR hash, in unit order.
fn identity(names: &[String], hashes: &[shikumi_derivation::Sha256]) -> Sha256 {
    let mut text = String::new();
    for (name, hash) in names.iter().zip(hashes) {
        text.push_str(name);
        text.push('\t');
        text.push_str(&hash.to_hex());
        text.push('\n');
    }
    Sha256::of(text.as_bytes())
}

/// what a timed second command changes, after the untimed first built everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Again {
    /// nothing: every unit's action is in the index and its output in its home, so the command
    /// is what a no-op build costs.
    Unchanged,
    /// the first leaf's output name, so it and the units that take its output run again.
    Edit,
}

/// what's shared by every command an overhead measurement runs.
struct Setup {
    dir: StoreDir,
    graph: UnitGraph,
    busybox: Busybox,
    choice: Choice,
}

impl Setup {
    fn new(overhead: &Overhead) -> Result<Self, String> {
        let dir = StoreDir::default();
        let busybox = Busybox::at(overhead.busybox.clone(), &overhead.witness)?;
        let choice = match overhead.executor {
            Executor::OwnedSandbox => Choice::Edit,
            Executor::Derivation => Choice::Derivations,
        };
        Ok(Self {
            graph: UnitGraph::generate(overhead.shape, overhead.units, overhead.action),
            dir,
            busybox,
            choice,
        })
    }
}

/// one command, as a user's pays for it: opening the store, the engine's sandbox probe, the build
/// and rooting its outputs, timed from before the connection to after the root.
struct Command {
    started_at_unix_ms: u64,
    wall_time_ns: u64,
    /// the job's and the whole machine's CPU over the same time.
    cpu: CpuReading,
    /// this process's own, where the engine ran.
    own_cpu: crate::record::CpuTime,
    trace: Trace,
    units: Vec<Produced>,
    /// each unit's output's NAR hash, in unit order.
    hashes: Vec<shikumi_derivation::Sha256>,
    trust: Trust,
}

impl Command {
    fn ran(&self) -> usize {
        self.units
            .iter()
            .filter(|unit| matches!(unit.outcome, UnitOutcome::Ran { .. }))
            .count()
    }
}

/// runs one command building `plan`, with its state, roots and sandbox runs under `work`, which a
/// later command can find again. a command that fails notes in `ran` what its trace says it
/// added, since the trace goes with it.
async fn command(
    overhead: &Overhead,
    setup: &Setup,
    plan: Arc<Units>,
    work: &Path,
    ran: &mut crate::store::Ran,
) -> Result<Command, String> {
    let dir = &setup.dir;
    let database = Database::open(&work.join("state.sqlite"))
        .map_err(|e| e.to_string())?
        .with_boot(shikumi_state::Boot::host());
    let generations = Generations::new(work.join("roots"), NonZeroUsize::MIN);
    let started_at_unix_ms = unix_ms();
    let cpu = CpuReading::now().map_err(|e| e.to_string())?;
    let own_cpu = crate::measure::own_cpu()?;
    let start_ns = monotonic_ns();
    let trace = Arc::new(Trace::starting_at(start_ns));
    let parts = async {
        let mut chain = Chain::start();
        let store = trace
            .time_step(
                &mut chain,
                Step::Connect,
                None,
                WorkerStore::connect(
                    Endpoint::Socket(overhead.socket.clone()),
                    dir.clone(),
                    overhead.slots,
                ),
            )
            .await
            .map_err(|e| format!("connecting to {}: {e}", overhead.socket.display()))?;
        let store = Arc::new(store);
        let (engine, fallback) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: dir.clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(work.join("engine")),
                slots: overhead.slots,
                // the measurement's own read of the machine, as a `shikumi build` makes its one.
                cores: std::thread::available_parallelism().unwrap_or(std::num::NonZeroUsize::MIN),
                choice: setup.choice,
                cache: shikumi_engine::Cache {
                    dir: shikumi_cache::CacheDir::new(work.join("cache")),
                    handed: shikumi_engine::WorkPlace::on_disk(work.join("handed")),
                    locks: shikumi_state::locks::Locks::at(&work.join("locks")),
                    fetching: shikumi_engine::Fetching::on_disk(work.join("fetches")),
                },
                sessions: None,
                machine: None,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
        if let Some(fallback) = fallback {
            return Err(format!(
                "the owned sandbox can't be measured here: {fallback}"
            ));
        }
        let built = engine
            .build(plan, &trace, chain)
            .await
            .map_err(|e| e.to_string())?;
        let rooted = Rooted::new(built.outputs(), |path| built.cached.contains_key(path));
        let mut chain = built.chain.clone();
        let start = trace.now();
        let asking = Asking::Store {
            store: store.as_ref(),
            hold: &built.hold,
            valid: &BTreeSet::new(),
        };
        let written = generations
            .write_rooted(dir, &rooted, asking, |_| {})
            .await
            .map_err(|e| format!("rooting the build: {e}"))?
            .expect("a write that may ask the store writes a generation");
        let step = match written.by.asked_store() {
            true => Step::Rooting,
            false => Step::RootingFiles,
        };
        trace.step(&mut chain, step, None, start, trace.now());
        drop(built.hold);
        let wall_time_ns = monotonic_ns() - start_ns;
        let own_cpu = crate::measure::own_cpu()?.since(own_cpu);
        let cpu = CpuReading::now()
            .and_then(|now| now.since(cpu))
            .map_err(|e| e.to_string())?;
        // the bench writes the build's roots itself, in a directory of this command's own, so every
        // path they link to is one it added. the engine recorded the rest.
        let (roots, store_dir) = (work.join("roots"), dir.clone());
        let roots =
            shikumi_parallel::start_blocking(move || shikumi_engine::linked(&roots, &store_dir))
                .await
                .expect("reading links doesn't panic")
                .map_err(|e| format!("reading the build's roots: {e}"))?;
        trace.added(roots);
        trace.build(BuildLine {
            source_bytes_sent: built.source_bytes,
            output_bytes_sent: built.units.iter().map(|unit| unit.sent).sum(),
            ..BuildLine::default()
        });
        let trust = store.trust().await.map_err(|e| e.to_string())?;
        drop(engine);
        // each output's hash is where its home says it: its row's in the cache, and the daemon's in
        // the store.
        let stored: Vec<StorePath> = rooted.store_part().into_iter().collect();
        let recorded: BTreeMap<StorePath, shikumi_derivation::Sha256> = store
            .query_path_info(&stored)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|info| (info.path, info.nar_hash))
            .collect();
        let hashes: Vec<shikumi_derivation::Sha256> = built
            .units
            .iter()
            .map(|unit| match built.cached.get(&unit.output) {
                Some(row) => row.nar_hash,
                None => recorded[&unit.output],
            })
            .collect();
        Arc::try_unwrap(store)
            .map_err(|_| "the engine kept the store open".to_owned())?
            .close()
            .await
            .map_err(|e| e.to_string())?;
        Ok((wall_time_ns, (cpu, own_cpu), built.units, hashes, trust))
    }
    .await;
    let (wall_time_ns, (cpu, own_cpu), units, hashes, trust) = match parts {
        Ok(parts) => parts,
        Err(error) => return Err(left(&trace, error, ran)),
    };
    let trace = match Arc::try_unwrap(trace) {
        Ok(trace) => trace,
        Err(trace) => return Err(left(&trace, "the build kept its trace".to_owned(), ran)),
    };
    Ok(Command {
        started_at_unix_ms,
        wall_time_ns,
        cpu,
        own_cpu,
        trace,
        units,
        hashes,
        trust,
    })
}

/// notes in `ran` what the command whose trace is `trace` added before it failed with `error`, and
/// gives the error. the engine records each path as it adds it, so the trace's end says what a
/// failed command left in the store, as a failed build's does.
fn left(trace: &Trace, error: String, ran: &mut crate::store::Ran) -> String {
    trace.failed();
    match trace.finish() {
        Ok(finished) => {
            ran.added.extend(added(&finished));
            error
        }
        Err(problem) => format!("{error}; and reading what it added from its trace: {problem}"),
    }
}

/// the store paths a finished command's trace says it added.
fn added(finished: &shikumi_trace::Finished) -> Vec<String> {
    finished
        .end
        .as_ref()
        .map(|end| end.added().to_vec())
        .unwrap_or_default()
}

/// a fresh salt for one iteration's outputs, so no iteration finds another's.
fn salt(iteration: u32) -> String {
    format!("o{}-{iteration}", unix_ms())
}

/// measures `overhead`, handing each record to `write`, and writes each build's trace to
/// `<traces>/<iteration>.jsonl` when `traces` names a directory.
pub async fn measure(
    overhead: &Overhead,
    traces: Option<&Path>,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
) -> Result<(), String> {
    let setup = Setup::new(overhead)?;
    if let Some(traces) = traces {
        made(traces)?;
    }
    let cli = CliStore::connect(setup.dir.clone(), &overhead.work_dir)
        .await
        .map_err(|e| format!("finding the Nix on the PATH: {e}"))?;
    let settings = crate::nix::settings()?;
    let fixture = Fixture::Overhead {
        shape: overhead.shape,
        units: overhead.units,
        action: setup.graph.action(),
        digest: setup.graph.digest(),
    };
    // what each executor is measured as: its mechanism and the candidate's name.
    let (mechanism, candidate) = match overhead.executor {
        Executor::OwnedSandbox => (Mechanism::OwnedSandbox, "shikumi-owned-sandbox"),
        Executor::Derivation => (Mechanism::DerivationPerUnit, "shikumi-derivations"),
    };
    let candidate = Identifier::new(candidate).map_err(|e| e.to_string())?;
    let written = output_hash(setup.graph.action(), &setup.busybox, &overhead.work_dir)?;
    let scenario = Scenario::do_nothing(overhead.shape);
    let program = shikumi_parallel::blocking(this_program).await?;
    for iteration in 0..overhead.iterations {
        let salt = salt(iteration);
        let plan = Arc::new(Units::new(&setup.graph, &salt, setup.busybox.clone()));
        let work = overhead.work_dir.join(&salt);
        let mut job = crate::store::Ran::sweeping(&overhead.memory);
        let measured = async {
            let ran = command(overhead, &setup, plan.clone(), &work, &mut job).await?;
            let built = ran.ran();
            let finished = ran.trace.finish().map_err(|e| e.to_string())?;
            if let Some(traces) = traces {
                write_trace(&finished, &trace_of(traces, iteration))?;
            }
            let steps = steps::of_finished(&finished);
            let reference = vec![written; plan.names.len()];
            let record = Record::new(RecordParts {
                started_at_unix_ms: ran.started_at_unix_ms,
                machine: overhead.machine.clone(),
                nix: Some(crate::nix::implementation(
                    cli.implementation(),
                    overhead.environment,
                    settings,
                    ran.trust,
                )?),
                candidate: Candidate {
                    name: candidate.clone(),
                    version: Text::new(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?,
                    mechanism,
                },
                run: overhead.run.clone(),
                transport: Some(Transport::DaemonSocket),
                fixture: fixture.clone(),
                scenario,
                selection: None,
                incremental: None,
                iteration,
                slots: Some(
                    NonZeroU32::new(u32::try_from(overhead.slots.get()).unwrap_or(u32::MAX))
                        .expect("a slot count above zero fits"),
                ),
                wall_time_ns: ran.wall_time_ns,
                cpu: Cpu::Job {
                    job: ran.cpu.job,
                    machine: ran.cpu.machine,
                },
                buckets: steps.buckets,
                covered_ns: steps.covered_ns,
                outcome: Outcome::Build {
                    built: u32::try_from(built).map_err(|e| e.to_string())?,
                    skipped: u32::try_from(ran.units.len() - built).map_err(|e| e.to_string())?,
                    expected_built: overhead.units.get(),
                    source_bytes_sent: 0,
                    output_bytes_sent: ran.units.iter().map(|unit| unit.sent).sum(),
                    identity: Identity::Compared {
                        outputs: identity(&plan.names, &ran.hashes),
                        reference: identity(&plan.names, &reference),
                        coverage: Some(crate::record::Coverage::whole(plan.names.len())),
                    },
                    warm: None,
                    late: Some(
                        shikumi_trace::past_bound(&finished.spans, &finished.wakes)
                            .iter()
                            .map(crate::record::LateStep::of)
                            .collect(),
                    ),
                    held: Some(
                        shikumi_trace::held(&finished.spans, &finished.wakes, &finished.waits)
                            .iter()
                            .map(crate::record::HeldPoll::of)
                            .collect(),
                    ),
                    // its trace starts with the timer.
                    critical_path: Some(crate::record::Stretch::path(
                        &finished.spans,
                        &finished.units,
                        &finished.waits,
                        (0, ran.wall_time_ns),
                        // the engine runs in the harness's process, whose trace is never written.
                        shikumi_trace::Tail::default(),
                    )),
                    // the engine finishes its own work, so no owner follows it.
                    owner_wait_ns: None,
                    // the trace is the harness's own, made in this process.
                    trace_version: Some(crate::traces::ReadVersion::CURRENT),
                },
                store_valid_paths: None,
                peak_memory_bytes: None,
                conditions: None,
                short_memory: None,
                beside_owner: None,
                load: None,
                in_process: Some(crate::record::InProcess {
                    program,
                    cpu: ran.own_cpu,
                }),
            })
            .map_err(|e| e.to_string())?;
            job.added.extend(added(&finished));
            write(&record)
        }
        .await;
        crate::store::end_job(&work, measured, job).await?;
    }
    Ok(())
}

/// builds the graph once untimed, then times a second command that finds that build's state,
/// with the graph as `again` leaves it, and writes its trace to `<traces>/<iteration>.jsonl`. a
/// line per iteration on `summary` gives the command's wall and machine CPU time, which a trace
/// doesn't carry. the second command has to run exactly the units the change reaches before early
/// cutoff, or the measurement stops. a no-op that ran something measures something else. no record
/// scenario describes these builds, so none is written.
pub async fn again(
    overhead: &Overhead,
    again: Again,
    traces: &Path,
    summary: &mut dyn Write,
) -> Result<(), String> {
    let setup = Setup::new(overhead)?;
    made(traces)?;
    for iteration in 0..overhead.iterations {
        let salt = salt(iteration);
        let work = overhead.work_dir.join(&salt);
        let first = Units::new(&setup.graph, &salt, setup.busybox.clone());
        let (second, expected) = match again {
            Again::Unchanged => (Units::new(&setup.graph, &salt, setup.busybox.clone()), 0),
            Again::Edit => {
                let edited = Units::new(&setup.graph, &salt, setup.busybox.clone()).edited(&salt);
                let expected = edited.run_by_edit();
                (edited, expected)
            }
        };
        let mut job = crate::store::Ran::sweeping(&overhead.memory);
        let measured = async {
            let untimed = command(overhead, &setup, Arc::new(first), &work, &mut job).await?;
            job.added
                .extend(added(&untimed.trace.finish().map_err(|e| e.to_string())?));
            // the timed command's first commit syncs the database's directory, and on btrfs that
            // can commit the whole transaction, with whatever metadata the untimed build left
            // uncommitted, when the inode's log can't be used (Linux v7.3.1, fs/btrfs/file.c,
            // `btrfs_sync_file`). the edit would then pay for the build before it.
            crate::measure::flush_step(
                Text::new("overhead flush").expect("a fixed step name is valid text"),
            )
            .await;
            let timed = command(overhead, &setup, Arc::new(second), &work, &mut job).await?;
            let finished = timed.trace.finish().map_err(|e| e.to_string())?;
            job.added.extend(added(&finished));
            let ran = timed.ran();
            if ran != expected {
                return Err(format!(
                    "iteration {iteration}'s second build ran {ran} units, where its change runs \
                     {expected}"
                ));
            }
            let path = trace_of(traces, iteration);
            write_trace(&finished, &path)?;
            writeln!(
                summary,
                "iteration={iteration}\twall_ns={}\tmachine_user_ns={}\tmachine_system_ns={}\t\
                 ran={ran}\tunits={}\ttrace={}",
                timed.wall_time_ns,
                timed.cpu.machine.user_ns,
                timed.cpu.machine.system_ns,
                timed.units.len(),
                path.display(),
            )
            .map_err(|e| format!("writing the summary: {e}"))
        }
        .await;
        crate::store::end_job(&work, measured, job).await?;
    }
    Ok(())
}

/// makes the directory traces are written to.
pub(crate) fn made(traces: &Path) -> Result<(), String> {
    std::fs::create_dir_all(traces).map_err(|e| format!("creating {}: {e}", traces.display()))
}

/// where iteration `iteration`'s trace goes in `traces`.
fn trace_of(traces: &Path, iteration: u32) -> PathBuf {
    traces.join(format!("{iteration}.jsonl"))
}

fn write_trace(finished: &shikumi_trace::Finished, path: &Path) -> Result<(), String> {
    let mut out = BufWriter::new(
        File::create(path).map_err(|e| format!("creating {}: {e}", path.display()))?,
    );
    finished
        .write(&mut out)
        .and_then(|()| out.flush())
        .map_err(|e| format!("writing {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the test busybox, as a fixture runs it.
    fn busybox() -> Busybox {
        Busybox::at(
            shikumi_testing::busybox(),
            Path::new("/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-witness"),
        )
        .unwrap()
    }

    // a fan-in unit has to bind what a crate with the same reach binds, so its plan declares
    // every unit it reaches, though the graph names only a few.
    #[test]
    fn a_fan_in_unit_declares_every_unit_it_reaches() {
        let graph = UnitGraph::generate(
            Shape::FanIn,
            NonZeroU32::new(40).unwrap(),
            overhead::Action::EmptyOutput,
        );
        let units = Units::new(&graph, "s", busybox());
        for (i, unit) in units.units().iter().enumerate() {
            assert_eq!(unit.inputs, (0..i).collect::<Vec<_>>(), "unit {i}");
        }
        assert_eq!(reach(&[vec![], vec![0], vec![], vec![1, 2]])[3], [0, 1, 2]);
    }

    // every record's identity is held to a reference output, which a unit's own command makes as a
    // directory. it's hashed and gone, so no measurement stops at it or leaves one behind.
    #[test]
    fn a_reference_output_is_hashed_and_leaves_nothing() {
        let work = tempfile::tempdir().unwrap();
        let empty = output_hash(overhead::Action::EmptyOutput, &busybox(), work.path()).unwrap();
        let again = output_hash(overhead::Action::EmptyOutput, &busybox(), work.path()).unwrap();
        assert_eq!(empty, again);
        assert_eq!(std::fs::read_dir(work.path()).unwrap().count(), 0);
    }

    // a unit that prints writes the empty output one that does nothing does, so what a store pays
    // for its lines is all that sets the two apart. its command prints each line it says it does.
    #[test]
    fn a_printing_unit_prints_its_lines_and_writes_an_empty_output() {
        let work = tempfile::tempdir().unwrap();
        let prints = overhead::Action::PrintedLines {
            lines: NonZeroU32::new(1000).unwrap(),
        };
        assert_eq!(
            output_hash(prints, &busybox(), work.path()).unwrap(),
            output_hash(overhead::Action::EmptyOutput, &busybox(), work.path()).unwrap()
        );
        let action = busybox()
            .action("printing", "x86_64-linux", prints)
            .unwrap();
        let printed = std::process::Command::new(shikumi_testing::busybox())
            .env_clear()
            .args(action.args(&work.path().join("out").to_string_lossy()))
            .output()
            .unwrap();
        assert!(printed.status.success(), "{printed:?}");
        let printed = String::from_utf8(printed.stdout).unwrap();
        assert_eq!(printed.lines().count(), 1000);
        assert!(printed.starts_with("1\n2\n") && printed.ends_with("1000\n"));
    }

    // a timed second build stops the measurement unless it ran exactly what the edit made new, so
    // the count has to follow the graph and early cutoff. the leaf's dependents remake the same
    // empty outputs under the same names, so a chain's edit stops at its second unit.
    #[test]
    fn an_edit_runs_the_first_leaf_and_what_takes_its_output() {
        let busybox = busybox();
        for (shape, units, expected) in [
            (Shape::Wide, 5, 1),
            (Shape::Chain, 1, 1),
            (Shape::Chain, 5, 2),
            (Shape::FanIn, 1, 1),
            (Shape::FanIn, 6, 6),
        ] {
            let graph = UnitGraph::generate(
                shape,
                NonZeroU32::new(units).unwrap(),
                overhead::Action::EmptyOutput,
            );
            let plain = Units::new(&graph, "s", busybox.clone());
            let edited = Units::new(&graph, "s", busybox.clone()).edited("s");
            assert_eq!(edited.run_by_edit(), expected, "{shape:?} {units}");
            let renamed = plain
                .names
                .iter()
                .zip(&edited.names)
                .filter(|(a, b)| a != b)
                .count();
            assert_eq!(renamed, 1, "{shape:?} {units}");
        }
    }

    // a sized output is the unit's program copied end to end and cut to its size, below one copy,
    // at exactly two and between copies, so what an executor hashes, scans and adds is a
    // binary's bytes. the unit's command makes it with no PATH, as in a sandbox.
    #[test]
    fn a_sized_output_is_its_program_repeated_and_cut() {
        let busybox = busybox();
        let program = std::fs::read(&busybox.binary).unwrap();
        let length = busybox.bytes.get();
        let dir = tempfile::tempdir().unwrap();
        for bytes in [1, length - 1, 2 * length, 2 * length + 7] {
            let does = overhead::Action::RepeatedProgram {
                bytes: NonZeroU64::new(bytes).unwrap(),
            };
            let path = dir.path().join(format!("out-{bytes}"));
            write_as_a_unit(does, &busybox, &path).unwrap();
            let written = std::fs::read(path.join("out")).unwrap();
            let expected: Vec<u8> = program
                .iter()
                .copied()
                .cycle()
                .take(usize::try_from(bytes).unwrap())
                .collect();
            assert!(written == expected, "{bytes} bytes");
        }
    }
}
