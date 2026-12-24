//! the engine driving the owned sandbox, against a store held in memory that keeps its paths on
//! disk, where a unit binds them as it would a daemon's. what a daemon's sandbox gives a derivation
//! is checked in the conformance VMs.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{
    Derivation, FixedHash, Ingestion, Outputs, Sha256, StoreDerivation, StoreName, StorePath,
};
use shikumi_engine::layout::{ENGINES, JOBSERVER, LOCK, STAGING};
use shikumi_engine::{Choice, Engine, EngineError, Executor, Input, Node, Pair, Plan, Unit};
use shikumi_state::{Database, Provenance};
use shikumi_testing::{assert_all_gone, running, runtime};
use shikumi_trace::{Line, Outcome, Run, Step, Trace};
use shikumi_transport::{MemoryStore, StoreTransport};

mod common;
#[path = "common/config.rs"]
mod config;
#[path = "common/memory.rs"]
mod memory;
#[path = "common/programs.rs"]
mod programs;
#[path = "common/writes.rs"]
mod writes;

use config::{CORES, cache_beside, config};

/// a plan of shell units over a world's store. each runs `script` with busybox, where `$out` is
/// its output, `{bb}` busybox, `{input}` the output of its first input and `{store}` the store's
/// directory. each action is named after its unit unless [`Shells::named`] says otherwise.
struct Shells {
    units: Vec<Unit>,
    scripts: Vec<String>,
    names: Vec<String>,
    store: common::Store,
    pairs: Vec<Pair>,
    /// the units that are nodes, naming each input that's a node as one, and every other input
    /// by its unit's name.
    nodes: BTreeSet<usize>,
    /// a fault planted in a node's first input, by the node's unit.
    planted: Vec<(usize, Plant)>,
    /// what the plan reads that no unit makes. its first unit reads the source among them, which a
    /// script names as `{source}`.
    inputs: Vec<Input>,
    /// a fetch of the plan's, whose output its last unit reads and a script names as `{fetched}`.
    fetch: Option<StoreDerivation>,
    /// the units whose actions write a file as their output, as written.
    files: BTreeSet<usize>,
    /// each unit's inputs whose outputs it runs when it's run, as a test runs its binaries.
    runs: Vec<(usize, usize)>,
    /// whether the units that read the source may list it, so they're shown its sorted copy.
    lists: bool,
    /// the units whose outputs the build places for a person.
    placed: Vec<usize>,
    /// busybox, which every unit runs, and what it refers to, which is nothing.
    tools: (Vec<StorePath>, BTreeMap<StorePath, BTreeSet<StorePath>>),
}

/// a fault a backend could make in a node, about the node's first input.
#[derive(Debug, Clone, Copy)]
enum Plant {
    /// the node names it as a node, though it's none of the build's.
    NotANode,
    /// the node's file names it, and the node doesn't refer to it.
    Unreferenced,
    /// the node names it under this name rather than its unit's.
    Named(&'static str),
}

impl Shells {
    fn new(world: &World, units: &[(&str, &[usize], &str)]) -> Self {
        Self {
            units: units
                .iter()
                .map(|(name, inputs, _)| Unit {
                    name: (*name).to_owned(),
                    inputs: inputs.to_vec(),
                })
                .collect(),
            scripts: units
                .iter()
                .map(|(_, _, script)| (*script).to_owned())
                .collect(),
            names: units
                .iter()
                .map(|(name, _, _)| (*name).to_owned())
                .collect(),
            store: world.store.clone(),
            pairs: Vec::new(),
            nodes: BTreeSet::new(),
            planted: Vec::new(),
            inputs: Vec::new(),
            fetch: None,
            files: BTreeSet::new(),
            runs: Vec::new(),
            lists: false,
            placed: Vec::new(),
            tools: (
                vec![world.store.busybox.clone()],
                BTreeMap::from([(world.store.busybox.clone(), BTreeSet::new())]),
            ),
        }
    }

    /// the same units, with `unit` running `input`'s output when it's run.
    fn running(mut self, unit: usize, input: usize) -> Self {
        self.runs.push((unit, input));
        self
    }

    /// the same units, the last reading a fetch that gives `text` and declares the hash of
    /// `declared`.
    fn fetching(self, text: &str, declared: &str) -> Self {
        self.fetching_by(&format!("printf %s '{text}'"), declared)
    }

    /// the same units, the last reading a fetch that gives what `script` prints and declares the
    /// hash of `declared`.
    fn fetching_by(self, script: &str, declared: &str) -> Self {
        let output = shikumi_action::output().placeholder();
        self.fetched_as(
            format!("{{ {script}; }} > {output}"),
            FixedHash {
                ingestion: Ingestion::Flat,
                sha256: Sha256::digest(declared.as_bytes()),
            },
        )
    }

    /// the same units, the last reading a fetch that gives a directory of `files`, each with its
    /// text.
    fn fetching_a_directory(self, files: &[(&str, &str)]) -> Self {
        let output = shikumi_action::output().placeholder();
        let bb = self.store.busybox_program();
        let mut script = format!("{bb} mkdir {output}");
        for (name, text) in files {
            script.push_str(&format!("; printf %s '{text}' > {output}/{name}"));
        }
        let nar = shikumi_derivation::NarNode::directory_of(
            files
                .iter()
                .map(|(name, text)| (*name, text.as_bytes().to_vec())),
        )
        .to_nar()
        .unwrap();
        let declared = FixedHash {
            ingestion: Ingestion::Recursive,
            sha256: nar.hash,
        };
        self.fetched_as(script, declared)
    }

    /// the same units, the last reading a fetch that runs `script` and declares `declared`.
    fn fetched_as(mut self, script: String, declared: FixedHash) -> Self {
        let mut fetch = Derivation::new(
            StoreName::new("fetched").unwrap(),
            Outputs::Fixed(declared),
            "x86_64-linux",
            self.store.busybox_program(),
        );
        fetch
            .arg("sh")
            .arg("-c")
            .arg(script)
            // a shell's name for itself, which it does nothing with.
            .arg(SERVED_AT)
            .input_source(self.store.busybox.clone());
        let fetch = self.store.dir().synthesize(fetch).unwrap();
        self.inputs.push(Input::Fetched(Box::new(fetch.clone())));
        self.fetch = Some(fetch);
        self
    }

    /// the same units, with `unit`'s output placed for a person, as an executable's is.
    fn placing(mut self, unit: usize) -> Self {
        self.placed.push(unit);
        self
    }

    /// the same units, with those that read the source declaring they may list it.
    fn listing(mut self) -> Self {
        self.lists = true;
        self
    }

    /// the same units, with `unit`'s action writing a file as its output, its script as it is.
    fn writing_a_file(mut self, unit: usize) -> Self {
        self.files.insert(unit);
        self
    }

    /// the same units, with a source of `files` the plan adds, kept on disk as a tree in `dir`.
    fn sourced(mut self, dir: &Path, files: &[(&str, &str)]) -> Self {
        let nar = shikumi_derivation::NarNode::directory_of(
            files
                .iter()
                .map(|(path, text)| (*path, text.as_bytes().to_vec())),
        )
        .to_nar()
        .unwrap();
        let address = self
            .store
            .dir()
            .source_address(
                &StoreName::new("source").unwrap(),
                nar.hash,
                shikumi_derivation::References::default(),
            )
            .unwrap();
        for (path, text) in files {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), text).unwrap();
        }
        let bytes: Arc<[u8]> = nar.bytes.into();
        self.inputs.push(Input::Added {
            address,
            nar_size: bytes.len() as u64,
            nar: Arc::new(move || Box::new(std::io::Cursor::new(bytes.clone()))),
            tree: Some(shikumi_engine::Tree::new(
                dir.to_owned(),
                Arc::new(()),
                dir.with_extension("lock"),
            )),
        });
        self
    }

    fn source(&self) -> Option<&StorePath> {
        self.inputs.iter().find_map(|input| match input {
            Input::Added { address, .. } => Some(address.path()),
            Input::Fetched(_) => None,
        })
    }

    /// the same units, with `plant` in the node `unit`.
    fn planted(mut self, unit: usize, plant: Plant) -> Self {
        self.planted.push((unit, plant));
        self
    }

    /// the same units, with `unit` a node naming each of its inputs by its unit's name.
    fn node(mut self, unit: usize) -> Self {
        self.nodes.insert(unit);
        self
    }

    /// the same units, with `unit`'s action, and so its output, named `name`.
    fn named(mut self, unit: usize, name: &str) -> Self {
        self.names[unit] = name.to_owned();
        self
    }

    /// the same units, with `metadata` and `codegen` paired. the codegen script writes
    /// [`RELEASED`] once `$out/lib.rmeta` is written.
    fn paired(mut self, metadata: usize, codegen: usize) -> Self {
        self.pairs.push(Pair {
            metadata,
            codegen,
            line: RELEASED.to_owned(),
            files: vec!["lib.rmeta".to_owned()],
        });
        self
    }
}

/// the URL a test's fetch has among its arguments.
const SERVED_AT: &str = "https://example.invalid/served";

const RELEASED: &str = "metadata written";

/// the line a test's program prints to say its tool ran and finished. the plan reads it as having
/// run for the last millisecond, which is after the build's trace began.
const TOOL_RAN: &str = "tool ran";

impl Plan for Shells {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn tool_ran(&self, line: &str) -> Option<shikumi_engine::ToolRun> {
        let now = shikumi_trace::monotonic_ns();
        (line == TOOL_RAN).then(|| shikumi_engine::ToolRun {
            start_ns: now - 1_000_000,
            end_ns: now,
            steps: Vec::new(),
            release: None,
            finished: true,
        })
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn runs(&self, unit: usize) -> Vec<usize> {
        self.runs
            .iter()
            .filter(|(of, _)| *of == unit)
            .map(|(_, input)| *input)
            .collect()
    }

    fn inputs(&self) -> &[Input] {
        &self.inputs
    }

    fn placed(&self) -> &[usize] {
        &self.placed
    }

    fn tools(&self) -> shikumi_engine::Tools<'_> {
        shikumi_engine::Tools {
            paths: &self.tools.0,
            references: &self.tools.1,
        }
    }

    fn node(&self, unit: usize, inputs: &[StorePath]) -> Result<Option<Node>, String> {
        if !self.nodes.contains(&unit) {
            return Ok(None);
        }
        let dir = self.store.dir();
        let mut node = Node::default();
        let plant = self
            .planted
            .iter()
            .find_map(|&(planted, plant)| (planted == unit).then_some(plant));
        for (at, (&input, path)) in self.units[unit].inputs.iter().zip(inputs).enumerate() {
            let shown = dir.display(path);
            match (at, plant) {
                (0, Some(Plant::NotANode)) => node.nodes.push(path.clone()),
                (0, Some(Plant::Unreferenced)) => {}
                (0, Some(Plant::Named(name))) => node.named.push((name.to_owned(), path.clone())),
                _ if self.nodes.contains(&input) => node.nodes.push(path.clone()),
                _ => node.named.push((self.names[input].clone(), path.clone())),
            }
            node.text
                .push_str(&format!("{} {shown}\n", self.names[input]));
        }
        Ok(Some(node))
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let dir = self.store.dir();
        let bb = self.store.busybox_program();
        // the owned sandbox makes a program's output as a directory, so a unit whose script
        // writes a file writes it as `out` inside, and its dependents read it there.
        let writes_file =
            |unit: usize| !self.scripts[unit].contains("$out/") && !self.files.contains(&unit);
        let mut script = self.scripts[unit]
            .replace("{bb}", &bb)
            .replace("{store}", dir.as_str());
        if let Some(input) = inputs.first() {
            let mut shown = dir.display(input);
            if self.units[unit]
                .inputs
                .first()
                .is_some_and(|&first| writes_file(first))
            {
                shown.push_str("/out");
            }
            script = script.replace("{input}", &shown);
        }
        if !self.files.contains(&unit) {
            script = self.store.in_directory(&script);
        }
        let source = self
            .source()
            .filter(|_| unit == 0 || self.scripts[unit].contains("{source}"));
        if let Some(source) = source {
            script = script.replace("{source}", &dir.display(source));
        }
        let fetched = self.fetch.as_ref().and_then(|fetch| fetch.output("out"));
        if let Some(fetched) = fetched {
            script = script.replace("{fetched}", &dir.display(fetched));
        }
        let mut action = Action::new(
            StoreName::new(self.names[unit].clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            if self.files.contains(&unit) {
                Writes::File
            } else {
                Writes::Directory
            },
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
            self.store.busybox.clone(),
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script));
        let fetched = fetched.filter(|_| unit + 1 == self.units.len());
        if self.lists
            && let Some(source) = source
        {
            action = action.sorted(source.clone());
        }
        for input in source.into_iter().chain(fetched).chain(inputs) {
            action = action.input(input.clone());
        }
        Ok(action)
    }
}

struct World {
    directory: tempfile::TempDir,
    store: common::Store,
    database: Database,
}

impl World {
    fn new() -> Self {
        Self::over(common::Store::new())
    }

    /// a world over `store`, with a database and a work directory of its own.
    fn over(store: common::Store) -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self {
            database: Database::open(&directory.path().join("state.sqlite")).unwrap(),
            directory,
            store,
        }
    }

    fn shells(&self, units: &[(&str, &[usize], &str)]) -> Shells {
        Shells::new(self, units)
    }

    fn work(&self) -> PathBuf {
        self.directory.path().join("work")
    }

    /// where `output` of `built` is. for one the cache is home to, that's its stable name in the
    /// cache, which stays whatever the owner lands meanwhile. otherwise it's the store's path.
    fn copy_of(
        &self,
        built: &shikumi_engine::Built<shikumi_transport::MemoryHold>,
        output: &StorePath,
    ) -> String {
        match built.cached.get(output) {
            Some(row) => shikumi_cache::name(&cache_beside(self.directory.path()).dir, row)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            None => self.store.dir().display(output),
        }
    }

    /// `output`'s NAR, dumped from the cache's copy under a lease, so the owner can't land it
    /// from under the dump, or else from the store's path.
    fn nar_of(&self, output: &StorePath) -> Vec<u8> {
        let cache = cache_beside(self.directory.path()).dir;
        let reading =
            shikumi_cache::Leasing::new(shikumi_cache::Cache::new(cache, self.database.clone()));
        let at = reading
            .located(self.store.dir(), std::slice::from_ref(output))
            .unwrap();
        shikumi_derivation::dump(&at[0]).unwrap()
    }

    async fn engine(&self) -> Engine<MemoryStore> {
        self.engine_with(NonZeroUsize::new(4).unwrap()).await
    }

    /// an engine working in `work`, a memory filesystem, with the world's work directory on disk
    /// to go on in once it's full.
    async fn engine_in_memory(&self, work: &Path) -> Engine<MemoryStore> {
        self.engine_reading(work, None).await
    }

    /// [`World::engine_in_memory`], its runs in memory reading the machine's memory from
    /// `machine`, a file of the test's own written as `/proc/meminfo`, where there's one.
    async fn engine_reading(&self, work: &Path, machine: Option<&Path>) -> Engine<MemoryStore> {
        memory::engine_in_memory(
            (&self.store, &self.database),
            (work, &self.work(), self.directory.path()),
            (None, machine),
        )
        .await
    }

    async fn engine_with(&self, slots: NonZeroUsize) -> Engine<MemoryStore> {
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            config(
                self.store.dir().clone(),
                self.directory.path(),
                slots,
                Choice::Edit,
            ),
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        assert_eq!(engine.executor(), Executor::OwnedSandbox);
        engine
    }
}

/// what's in the `below` directory, [`STAGING`] for run directories, of
/// every engine's own directory in the work directory `work`, which each engine names for itself.
fn engine_entries(work: &Path, below: &str) -> Vec<PathBuf> {
    let Ok(engines) = std::fs::read_dir(work.join(ENGINES)) else {
        return Vec::new();
    };
    engines
        .flatten()
        .filter_map(|engine| std::fs::read_dir(engine.path().join(below)).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .collect()
}

/// every run directory of every engine in the work directory `work`. each build's directory under
/// [`STAGING`] holds its runs'.
fn run_dirs(work: &Path) -> Vec<PathBuf> {
    engine_entries(work, STAGING)
        .into_iter()
        .filter_map(|build| std::fs::read_dir(build).ok())
        .flat_map(|entries| entries.flatten().map(|entry| entry.path()))
        .collect()
}

/// a finished trace, written and read back through the contract.
fn lines(trace: Arc<Trace>) -> Vec<Line> {
    let finished = Arc::try_unwrap(trace).unwrap().finish().unwrap();
    let mut bytes = Vec::new();
    finished.write(&mut bytes).unwrap();
    shikumi_trace::read(std::str::from_utf8(&bytes).unwrap())
        .expect("a real build's trace validates against its contract")
}

fn spans<'a>(lines: &'a [Line], step: Step, unit: &str) -> Vec<&'a shikumi_trace::Span> {
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span)
                if span.step() == step && span.unit().map(|u| u.as_str()) == Some(unit) =>
            {
                Some(span)
            }
            _ => None,
        })
        .collect()
}

// an owned build homes a fresh output in the cache, never at its store path, so a unit that runs
// another's output at that path, as a test runs its binary, finds nothing there until it's made
// ready. that publishes the binary from its copy, once, and leaves one the store already holds as
// it is.
#[test]
fn readying_a_run_publishes_its_binary_once() {
    use shikumi_transport::StoreTransport;
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("app-bin", &[], "echo binary > $out"),
                ("app-test", &[0], "echo test > $out"),
            ])
            .running(1, 0),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
        let binary = outputs[0].clone();
        let store = world.store.shared();
        assert!(
            store
                .query_valid(std::slice::from_ref(&binary))
                .await
                .unwrap()
                .is_empty(),
            "the owned build put its binary in the store, so there's nothing to ready"
        );
        let hold = Default::default();
        let first = shikumi_engine::ready_to_run(&engine, &*plan, 1, &outputs, &hold)
            .await
            .unwrap();
        assert_eq!(first, std::slice::from_ref(&binary));
        assert_eq!(
            store
                .query_valid(std::slice::from_ref(&binary))
                .await
                .unwrap(),
            BTreeSet::from([binary.clone()])
        );
        let again = shikumi_engine::ready_to_run(&engine, &*plan, 1, &outputs, &hold)
            .await
            .unwrap();
        assert_eq!(
            again,
            Vec::<StorePath>::new(),
            "a binary the store has was added again"
        );
        let none = shikumi_engine::ready_to_run(&engine, &*plan, 0, &outputs, &hold)
            .await
            .unwrap();
        assert_eq!(
            none,
            Vec::<StorePath>::new(),
            "a unit that runs nothing readied something"
        );
    });
}

// the line a program prints to say when its tool ran is the engine's. it goes into the unit's line
// in the trace, and never into what the program printed for the user, which keeps the rest.
#[test]
fn a_program_s_tool_line_goes_to_the_trace_not_to_what_it_printed() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[(
        "a",
        &[],
        "echo for the user >&2; echo tool ran >&2; echo a > $out",
    )]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let printed: String = built
            .printed
            .iter()
            .map(|(_, text)| text.as_str())
            .collect();
        assert!(printed.contains("for the user"), "{printed:?}");
        assert!(
            !printed.contains(TOOL_RAN),
            "the tool's line was shown: {printed:?}"
        );
        let unit = lines(trace)
            .into_iter()
            .find_map(|line| match line {
                Line::Unit(unit) if unit.unit.as_str() == "a" => Some(unit),
                _ => None,
            })
            .expect("the unit has its line");
        let tool = unit.tool.expect("the unit's line says when its tool ran");
        assert_eq!(tool.end_ns - tool.start_ns, 1_000_000);
    });
}

// the gatherer records each input it takes as a wake line. a unit's output arriving shows as a
// gatherer-arrival after the unit started and before the hand-over's record of it. the trace is
// read back through its contract's reader, as any reader of the file would read it.
#[test]
fn the_gatherer_records_the_output_it_takes_as_a_wake() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let lines = lines(trace);
        let spans = || {
            lines.iter().filter_map(|line| match line {
                Line::Span(span) => Some(span),
                _ => None,
            })
        };
        let first_of_a = spans()
            .filter(|span| span.unit().is_some_and(|unit| unit.as_str() == "a"))
            .map(shikumi_trace::Span::start_ns)
            .min()
            .expect("unit a ran");
        // the unit's output is held until the units are done, so the record of it is the
        // build-level state span that queued for the build's quiet.
        let batch = spans()
            .filter(|span| {
                span.step() == Step::State
                    && span.unit().is_none()
                    && span.released().iter().any(|release| {
                        matches!(
                            release,
                            shikumi_trace::Release::Queued {
                                resource: shikumi_trace::Resource::Quiet,
                                ..
                            }
                        )
                    })
            })
            .map(shikumi_trace::Span::start_ns)
            .min()
            .expect("the hand-over recorded a's output once the build was quiet");
        let arrivals: Vec<u64> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Wake(wake) if wake.source == shikumi_trace::WakeSource::GathererArrival => {
                    Some(wake.at_ns)
                }
                _ => None,
            })
            .collect();
        assert!(
            arrivals.iter().any(|&at| first_of_a <= at && at <= batch),
            "no gatherer-arrival wake between a's start at {first_of_a} ns and its record at \
             {batch} ns: {arrivals:?}"
        );
    });
}

/// a plan of shell units whose programs take their tools' tokens from the jobserver themselves.
struct TakesTokens(Shells);

impl Plan for TakesTokens {
    fn units(&self) -> &[Unit] {
        self.0.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.0.action(unit, inputs)
    }

    fn takes_tokens(&self) -> bool {
        true
    }
}

// a program whose plan says it takes its tool's token itself starts holding none, so every token
// of the engine's pool is in the pool while it runs. any other program starts on one the engine
// took for it. the script drains the pool for a second, counts what it got and puts it back.
#[test]
fn a_program_that_takes_its_own_token_starts_without_one() {
    let world = World::new();
    let script = "{bb} timeout 1 {bb} cat /.shikumi-jobserver > tokens; \
                  {bb} cat tokens > /.shikumi-jobserver; {bb} wc -c < tokens > $out";
    let pool = CORES.get();
    let counted = |built: &shikumi_engine::Built<_>| -> usize {
        std::fs::read_to_string(world.copy_of(built, &built.units[0].output) + "/out")
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let taken_for_it = Arc::new(world.shells(&[("a", &[], script)]));
        let built = engine
            .build(taken_for_it, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(counted(&built), pool - 1, "the engine took no token for a");
        let its_own = Arc::new(TakesTokens(world.shells(&[("b", &[], script)])));
        let built = engine
            .build(its_own, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(
            counted(&built),
            pool,
            "b takes its own token, and the engine took one for it anyway"
        );
    });
}

// a unit run in the owned sandbox has every part of its setup the engine and the sandbox time on
// its line in the trace, each a stretch that doesn't run backwards. the parts only a program's
// tool line gives, the Rust builder's, aren't asked of a shell's.
#[test]
fn a_ran_unit_s_line_carries_every_part_of_its_setup() {
    use shikumi_trace::SetupPart;
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let unit = lines(trace)
            .into_iter()
            .find_map(|line| match line {
                Line::Unit(unit) if unit.unit.as_str() == "a" => Some(unit),
                _ => None,
            })
            .expect("the unit has its line");
        let program = [
            SetupPart::ProgramStart,
            SetupPart::WorkDirs,
            SetupPart::SourceLink,
            SetupPart::Reach,
            SetupPart::LibraryLinks,
            SetupPart::Command,
            SetupPart::Token,
            SetupPart::Release,
            SetupPart::MoveOutputs,
            SetupPart::Reads,
            SetupPart::WorkRemoval,
            SetupPart::EnvReads,
            SetupPart::NamedLink,
            SetupPart::ProgramExit,
        ];
        let had: BTreeSet<SetupPart> = unit.parts.iter().map(|part| part.part()).collect();
        for part in SetupPart::ALL.iter().filter(|part| !program.contains(part)) {
            assert!(had.contains(part), "the unit's line has no {part} part");
        }
        for part in &unit.parts {
            assert!(part.start_ns() <= part.end_ns(), "{part:?} runs backwards");
        }
        // the unmounts part took nothing down, since the unit's slot is fresh, and its CPU is
        // within its wall time.
        let unmounts = unit
            .parts
            .iter()
            .find(|part| part.part() == SetupPart::Unmounts)
            .expect("the unit's line has its unmounts part");
        let unmounted = unmounts
            .unmounted()
            .expect("an unmounts part says what it took down");
        assert_eq!(unmounted.entries, 0, "{unmounts:?}");
        assert!(
            unmounted.cpu_ns <= unmounts.end_ns() - unmounts.start_ns(),
            "{unmounts:?}"
        );
    });
}

// a build's run directories go to the cache once its units are done, and the step that hands them
// over names that. what released it ends no earlier than the last unit's compile, so the step
// doesn't read as starting as late as the whole run was long.
#[test]
fn handing_the_run_directories_over_names_the_units_it_waits_for() {
    use shikumi_trace::Step;
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out; echo b >> $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let spans = build_spans(trace);
        let compiled = spans
            .iter()
            .filter(|span| span.step() == Step::Compile)
            .map(shikumi_trace::Span::end_ns)
            .max()
            .expect("the build compiled its units");
        // what the build made goes to the cache, the build's own records step once its units
        // are done.
        let aside = spans
            .iter()
            .find(|span| {
                span.step() == Step::State && span.unit().is_none() && span.start_ns() >= compiled
            })
            .expect("the build handed its run directories over");
        let named = aside
            .after()
            .map(|span| spans[span.index()].end_ns())
            .max()
            .unwrap_or(0);
        assert!(
            named >= compiled,
            "setting aside names data ending at {named} ns, before the last compile's end at \
             {compiled} ns"
        );
        // once its run directories are aside the build takes itself apart, a span of the build's
        // own, which starts no earlier than they're aside.
        let ending: Vec<&shikumi_trace::Span> = spans
            .iter()
            .filter(|span| span.step() == Step::Results)
            .collect();
        assert_eq!(ending.len(), 1, "{ending:?}");
        assert_eq!(ending[0].unit(), None);
        assert!(
            ending[0].start_ns() >= aside.end_ns(),
            "{ending:?} {aside:?}"
        );
    });
}

/// a build's spans, read back through the contract.
fn build_spans(trace: Arc<Trace>) -> Vec<shikumi_trace::Span> {
    lines(trace)
        .into_iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span),
            _ => None,
        })
        .collect()
}

// a build's caller waits for the build's tidy as well as its rooting, so what follows the build
// names the tidy as what released it.
#[test]
fn what_follows_a_build_waits_on_its_tidy() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let mut built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let now = shikumi_trace::monotonic_ns();
        trace.step(&mut built.chain, Step::Results, None, now, now);
        let spans = build_spans(trace);
        let after = spans
            .last()
            .expect("the trace has the span recorded after the build");
        assert_eq!(after.step(), Step::Results);
        assert!(
            after
                .after()
                .any(|span| spans[span.index()].step() == Step::IncrementalState),
            "{after:?}"
        );
    });
}

// a ran unit's line says each bounded resource it held and when:
//
// - its build slot over its process's run;
// - the token the engine took for its program inside that;
// - the pool's threads its action was made on before, by the build's walk or its own task;
// - its place for the work around the process twice, once before the slot and once after it;
// - its admission from before the first place until its slot was granted, so not over its run;
// - the build's quiet for as long as its task ran.
//
// a step queued for any of them waited behind these, so a critical path can say what that wait
// was.
#[test]
fn a_ran_unit_s_line_carries_what_it_held_and_when() {
    use shikumi_trace::{Hold, Resource};
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let lines = lines(trace);
        let unit = lines
            .iter()
            .find_map(|line| match line {
                Line::Unit(unit) if unit.unit.as_str() == "a" => Some(unit),
                _ => None,
            })
            .expect("the unit has its line");
        let all = |resource: Resource| -> Vec<Hold> {
            unit.holds
                .iter()
                .filter(|hold| hold.resource == resource)
                .copied()
                .collect()
        };
        let held = |resource: Resource| -> Hold {
            let holds = all(resource);
            assert_eq!(holds.len(), 1, "a held {resource:?} {holds:?}");
            holds[0]
        };
        let within = |inner: Hold, outer: Hold| {
            assert!(
                outer.start_ns <= inner.start_ns && inner.end_ns <= outer.end_ns,
                "{inner:?} isn't within {outer:?}"
            );
        };
        let (slot, admitted, quiet) = (
            held(Resource::BuildSlot),
            held(Resource::Admission),
            held(Resource::Quiet),
        );
        let places = all(Resource::UnitWork);
        let [before, after] = places[..] else {
            panic!("a held its place for unit work other than twice: {places:?}");
        };
        let (before, after) = if before.start_ns <= after.start_ns {
            (before, after)
        } else {
            (after, before)
        };
        assert!(
            before.end_ns <= slot.start_ns && slot.end_ns <= after.start_ns,
            "a held its place for unit work across its slot {slot:?}: {places:?}"
        );
        within(before, admitted);
        assert!(
            admitted.start_ns <= slot.start_ns && slot.start_ns <= admitted.end_ns,
            "a's admission {admitted:?} didn't last until its slot {slot:?} was granted"
        );
        assert!(
            admitted.end_ns <= slot.end_ns,
            "a kept its admission {admitted:?} past its process's run in its slot {slot:?}"
        );
        for room in [before, after] {
            within(room, quiet);
        }
        let room = before;
        let cores = all(Resource::Core);
        let (token, pool): (Vec<Hold>, Vec<Hold>) = cores
            .iter()
            .partition(|core| slot.start_ns <= core.start_ns && core.end_ns <= slot.end_ns);
        assert_eq!(token.len(), 1, "the engine's token for a: {cores:?}");
        assert!(
            !pool.is_empty(),
            "a made its action on no thread: {cores:?}"
        );
        for core in pool {
            assert!(
                core.end_ns <= room.start_ns,
                "{core:?} after the room {room:?}"
            );
        }
        let compile = lines
            .iter()
            .find_map(|line| match line {
                Line::Span(span) if span.step() == shikumi_trace::Step::Compile => Some(span),
                _ => None,
            })
            .expect("the unit's compile has its span");
        assert!(
            slot.start_ns <= compile.start_ns() && compile.end_ns() <= slot.end_ns,
            "the slot {slot:?} doesn't cover the compile {compile:?}"
        );
    });
}

// a chain builds in order, each unit reading its input's output, and every output is asserted,
// recorded in its family and the cache's alone. the trace the build wrote validates against its
// published contract, and names a compile for every unit.
#[test]
fn a_chain_builds_with_asserted_outputs_and_a_valid_trace() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out; echo b >> $out"),
        ("c", &[1], "{bb} cat {input} > $out; echo c >> $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let outputs: Vec<&StorePath> = built.units.iter().map(|u| &u.output).collect();
        for (unit, produced) in built.units.iter().enumerate() {
            assert_eq!(
                produced.outcome,
                Outcome::Ran {
                    run: Run::OwnedSandbox {
                        fused: false,
                        seeded: false
                    },
                    provenance: Provenance::Asserted,
                },
                "unit {unit}"
            );
            assert!(
                built.cached.contains_key(&produced.output) && !world.store.holds(&produced.output),
                "unit {unit}'s output isn't in the cache alone"
            );
        }
        // c's output reads its whole chain, so it holds every unit's line.
        assert!(
            built.cached[outputs[2]].references.is_empty(),
            "c's output refers to what it read"
        );
        let records = world
            .database
            .read(|read| read.outputs(outputs.iter().copied()))
            .unwrap();
        for output in &outputs {
            let facts = &records[*output].facts;
            assert_eq!(facts.provenance, Provenance::Asserted);
            assert_eq!(facts.family, Some(Family::new("test").unwrap()));
        }
        let lines = lines(trace);
        for unit in ["a", "b", "c"] {
            assert_eq!(spans(&lines, Step::Compile, unit).len(), 1, "unit {unit}");
        }
    });
}

// a build with nothing changed runs nothing. the index names every output and the cache still holds
// each.
#[test]
fn a_no_op_build_runs_nothing() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let first = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let trace = Arc::new(Trace::start());
        let second = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert!(
            second
                .units
                .iter()
                .all(|unit| unit.outcome == Outcome::Reused)
        );
        assert_eq!(first.outputs(), second.outputs());
        let lines = lines(trace);
        assert!(
            !lines
                .iter()
                .any(|line| matches!(line, Line::Span(s) if s.step() == Step::Compile))
        );
    });
}

// early cutoff through the cache. an input whose action changed runs again and gives the bytes it
// gave before, so its dependent's action is the one the last build ran, and the dependent, looking
// itself up once the input is done, finds its output in the cache and runs nothing.
#[test]
fn a_dependent_of_an_input_that_gave_the_same_bytes_reuses_its_cached_output() {
    let world = World::new();
    let first = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out"),
    ]));
    let second = Arc::new(world.shells(&[
        ("a", &[], "echo a  > $out"),
        ("b", &[0], "{bb} cat {input} > $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build(
                first,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let b = built.units[1].output.clone();
        drop(built);
        let again = engine
            .build(
                second,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert!(
            matches!(again.units[0].outcome, Outcome::Ran { .. }),
            "the changed input didn't run: {:?}",
            again.units[0].outcome
        );
        assert_eq!(again.units[1].output, b);
        assert_eq!(
            again.units[1].outcome,
            Outcome::Reused,
            "the dependent ran though its cached output holds"
        );
        assert!(
            again.cached.contains_key(&b),
            "the build's result doesn't name the cached output it reused"
        );
    });
}

// an output found in the cache once its input is done is one a unit that runs can read. its
// references come from its row, so the reader's closure holds what it refers to and never asks
// the store about a path the store doesn't have.
#[test]
fn a_unit_that_runs_can_read_an_output_found_in_the_cache_as_it_ran() {
    let world = World::new();
    // `b` names `a`'s file, so it refers to `a`, and `c` reads `a` through that name. `c`'s
    // closure has `a` only through `b`'s references.
    let first = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "echo {input} > $out"),
        ("c", &[1], "{bb} cat $({bb} cat {input}) > $out"),
    ]));
    let second = Arc::new(world.shells(&[
        ("a", &[], "echo a  > $out"),
        ("b", &[0], "echo {input} > $out"),
        ("c", &[1], "{bb} cat $({bb} cat {input}) > $out; true"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        drop(
            engine
                .build(
                    first,
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                )
                .await
                .unwrap(),
        );
        // a new engine, whose closures know nothing the first build learned.
        drop(engine);
        let engine = world.engine().await;
        let again = engine
            .build(
                second,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("a unit reading an output found in the cache failed");
        assert_eq!(again.units[1].outcome, Outcome::Reused);
        assert!(
            matches!(again.units[2].outcome, Outcome::Ran { .. }),
            "{:?}",
            again.units[2].outcome
        );
        let read = std::fs::read_to_string(world.copy_of(&again, &again.units[2].output) + "/out")
            .unwrap();
        assert_eq!(read, "a\n");
    });
}

// a copy in the cache's front tier written after the build that made it handed it over is never
// bound by the next build. its recorded stats no longer hold, so its unit runs again and its
// dependent reads the new bytes, never the changed ones.
#[test]
fn a_cached_copy_changed_between_two_builds_is_never_bound() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let first = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let copy = world.copy_of(&first, &first.units[0].output);
        let file = std::path::Path::new(&copy).join("out");
        shikumi_testing::after(&file, std::path::Path::new(&copy));
        // the same size, so only the stats say it changed.
        std::fs::write(&file, "z\n").unwrap();
        drop(first);
        let second = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert!(
            matches!(second.units[0].outcome, Outcome::Ran { .. }),
            "a changed copy was bound: {:?}",
            second.units[0].outcome
        );
        let read =
            std::fs::read_to_string(world.copy_of(&second, &second.units[1].output) + "/out")
                .unwrap();
        assert_eq!(read, "a\n", "a dependent read the changed copy");
    });
}

// an owner that died once it had moved a copy to its stable name, before its row said so, costs the
// next build nothing: the row's bytes are found where they are.
#[test]
fn a_copy_an_owner_moved_and_never_recorded_is_reused() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let build = || async {
            let (plan, trace) = (plan.clone(), Arc::new(Trace::start()));
            let start = shikumi_trace::Chain::start();
            engine.build(plan, &trace, start).await.unwrap()
        };
        let first = build().await;
        let row = first.cached[&first.units[0].output].clone();
        drop(first);
        let cache = cache_beside(world.directory.path()).dir;
        std::fs::create_dir_all(cache.names()).unwrap();
        std::fs::rename(row.front.as_ref().unwrap(), cache.named(&row.path)).unwrap();
        let again = build().await;
        assert_eq!(again.units[0].outcome, Outcome::Reused);
        let read = std::fs::read_to_string(world.copy_of(&again, &row.path) + "/out").unwrap();
        assert_eq!(read, "a\n");
    });
}

// an output whose home is the store, as an earlier build of derivations leaves it, is reused from
// there with nothing asked, and a unit reading it binds what it refers to from its record. one the
// store has lost runs again.
#[test]
fn an_output_the_store_is_home_to_is_reused_while_it_s_there() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let (derivations, _) = Engine::new(
            world.store.shared(),
            world.database.clone(),
            config(
                world.store.dir().clone(),
                world.directory.path(),
                CORES,
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let build = |engine: Engine<MemoryStore>| {
            let plan = plan.clone();
            async move {
                engine
                    .build(
                        plan,
                        &Arc::new(Trace::start()),
                        shikumi_trace::Chain::start(),
                    )
                    .await
                    .unwrap()
            }
        };
        let output = build(derivations).await.units[0].output.clone();
        world.store.unreachable(true);
        let reused = build(world.engine().await).await;
        assert_eq!(reused.units[0].outcome, Outcome::Reused);
        drop(reused);
        world.store.remove(&output);
        let ran = build(world.engine().await).await;
        assert!(matches!(ran.units[0].outcome, Outcome::Ran { .. }));
    });
}

/// builds `plan` in the owned sandbox, or as derivations, with an engine of its own, and gives what
/// each unit came to.
async fn built_with(world: &World, choice: Choice, plan: Shells) -> Vec<shikumi_engine::Produced> {
    let (engine, _) = Engine::new(
        world.store.shared(),
        world.database.clone(),
        config(
            world.store.dir().clone(),
            world.directory.path(),
            CORES,
            choice,
        ),
    )
    .await
    .unwrap();
    let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
    let built = engine.build(Arc::new(plan), &trace, start).await;
    built.expect("the build failed").units.clone()
}

// a build of derivations reuses what a build in the owned sandbox left in the cache. the daemon
// reads a unit's inputs from the store, so each such output one of its units reads goes there
// first, a node with what it names, and one no unit reads stays the cache's alone.
#[test]
fn a_derivation_reads_what_an_owned_build_left_in_the_cache() {
    let world = World::new();
    let plan = |reader: &str, direct: &str| {
        world
            .shells(&[
                ("lib", &[], "echo lib > $out"),
                ("lib-node", &[0], ""),
                ("alone", &[], "echo alone > $out"),
                ("reader", &[1], reader),
                ("direct", &[0], direct),
            ])
            .node(1)
    };
    runtime().block_on(async {
        let first = plan("echo one > $out", "echo one > $out");
        let second = plan("echo two > $out", "echo two > $out");
        built_with(&world, Choice::Edit, first).await;
        let units = built_with(&world, Choice::Derivations, second).await;
        for reused in &units[..3] {
            assert_eq!(reused.outcome, Outcome::Reused);
        }
        assert!(world.store.holds(&units[0].output));
        assert!(world.store.holds(&units[1].output));
        assert!(!world.store.holds(&units[2].output), "nothing reads it");
        let recorded = world.database.read(shikumi_cache::store_paths).unwrap();
        assert!(recorded.contains(&units[0].output) && recorded.contains(&units[1].output));
    });
}

// the store lost an output between two builds, so it's built again and gives the bytes it had, and
// what reads it is then found in the cache, once units are already running. it goes to the store
// before the derivation that reads it.
#[test]
fn a_derivation_reads_what_was_found_in_the_cache_as_units_ran() {
    let world = World::new();
    let plan = |units: usize| {
        let all: [(&str, &[usize], &str); 3] = [
            ("a", &[], "echo a > $out"),
            ("b", &[0], "echo {input} > $out"),
            ("c", &[1], "echo c > $out"),
        ];
        world.shells(&all[..units])
    };
    runtime().block_on(async {
        let a = built_with(&world, Choice::Derivations, plan(1)).await;
        let b = built_with(&world, Choice::Edit, plan(2)).await;
        assert_eq!(b[0].outcome, Outcome::Reused);
        world.store.remove(&a[0].output);
        let units = built_with(&world, Choice::Derivations, plan(3)).await;
        assert!(matches!(units[0].outcome, Outcome::Ran { .. }));
        assert_eq!(units[1].outcome, Outcome::Reused);
        assert_eq!(units[1].output, b[1].output);
        assert!(world.store.holds(&units[1].output));
    });
}

// the dataflow rule. c needs only b, so it runs once b is done while a, unrelated, still runs. a
// never ends here, so a schedule by graph level would never start c. c's run directory appearing
// while a's process lives is the proof, with no timing in it.
#[test]
fn a_unit_starts_when_its_own_inputs_are_done_not_its_level() {
    let world = World::new();
    let marker = format!("shikumi-engine-dataflow-{}", std::process::id());
    let plan = Arc::new(world.shells(&[
        (
            "a",
            &[],
            &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
        ),
        ("b", &[], "echo b > $out"),
        ("c", &[1], "{bb} cat {input} > $out"),
    ]));
    let work = world.work();
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        // a's, b's and c's run directories, each made as its unit starts.
        let all_started = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if run_dirs(&work).len() >= 3 {
                    break;
                }
            }
        })
        .await;
        assert!(all_started.is_ok(), "c never ran while a did");
        assert!(!running(&marker).is_empty(), "a ended before c ran");
    });
    assert_all_gone(&marker);
}

/// a plan of two quick units and a third that runs `third`.
fn finished_two(world: &World, third: &str) -> Shells {
    world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[], "echo b > $out"),
        ("c", &[], third),
    ])
}

/// starts a rooted build of `plan`, traced to `trace`, waits until its three units have started,
/// the third still running as `marker`, and gives what the build returned within ten seconds of
/// `stop` being called on it, or none if it hadn't by then, when it's dropped.
async fn stopped_part_way(
    world: &World,
    engine: &Engine<MemoryStore>,
    plan: Arc<Shells>,
    rooting: &shikumi_engine::Rooting,
    (trace, marker): (&Arc<Trace>, &str),
    stop: impl FnOnce(),
) -> Option<Result<shikumi_engine::Built<shikumi_transport::MemoryHold>, EngineError>> {
    let work = world.work();
    let build = engine.build_rooted(plan, trace, shikumi_trace::Chain::start(), rooting);
    tokio::pin!(build);
    let started = async {
        while run_dirs(&work).len() < 3 || running(marker).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // a and b end in milliseconds. this is their whole run many times over.
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    tokio::select! {
        ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
        () = started => {}
    }
    stop();
    tokio::time::timeout(Duration::from_secs(10), build)
        .await
        .ok()
}

// a build asked to stop, as a first Ctrl-C asks, stops its compilers at once and then, with
// nothing compiling, saves what it had finished. the next build reuses both units that finished,
// and runs the one that was stopped.
#[test]
fn a_build_asked_to_stop_saves_what_it_finished() {
    let world = World::new();
    let marker = format!("shikumi-engine-saved-{}", std::process::id());
    let held = format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER);
    let (ask, asked) = tokio::sync::watch::channel(false);
    let rooting = shikumi_engine::Rooting {
        registered: shikumi_engine::Registered::done(),
        interrupt: Some(asked),
        ..worktree_rooting(&world)
    };
    runtime().block_on(async {
        let engine = world.engine().await;
        let plan = Arc::new(finished_two(&world, &held));
        let trace = Arc::new(Trace::start());
        let stopped = stopped_part_way(&world, &engine, plan, &rooting, (&trace, &marker), || {
            ask.send_replace(true);
        })
        .await;
        assert!(
            matches!(stopped, Some(Err(EngineError::Interrupted))),
            "the build didn't stop and say so: {stopped:?}"
        );
        assert_all_gone(&marker);
        // what it saved waited for its compilers to stop, which its trace says. the saving, the
        // build's last state step, names a wait for the build's quiet, granted once the stopped
        // unit's compile had started and no later than the saving began.
        let finished = trace.finish().unwrap();
        let compiling = finished
            .spans
            .iter()
            .find(|span| {
                span.step() == Step::Compile && span.unit().is_some_and(|unit| unit.as_str() == "c")
            })
            .map(|span| span.start_ns())
            .expect("the stopped unit recorded its compile");
        let saving = finished
            .spans
            .iter()
            .rfind(|span| span.step() == Step::State && span.unit().is_none())
            .expect("the stopped build saved nothing");
        let quiet = saving.released().iter().any(|release| {
            matches!(
                *release,
                shikumi_trace::Release::Queued {
                    resource: shikumi_trace::Resource::Quiet,
                    granted_ns,
                    ..
                } if compiling <= granted_ns && granted_ns <= saving.start_ns()
            )
        });
        assert!(
            quiet,
            "the saving names no wait for the compilers to stop: {saving:?}, the compile started \
             at {compiling} ns"
        );
        let next = Arc::new(finished_two(&world, "echo c > $out"));
        let built = engine
            .build_rooted(
                next,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &worktree_rooting(&world),
            )
            .await
            .unwrap();
        for unit in &built.units[..2] {
            assert_eq!(
                unit.outcome,
                Outcome::Reused,
                "a unit the stopped build had finished ran again"
            );
        }
        assert!(matches!(built.units[2].outcome, Outcome::Ran { .. }));
    });
}

// a build dropped without being asked to stop, as a second Ctrl-C drops one, saves nothing. no
// record of an output the store doesn't have is left, and the next build runs every unit again.
#[test]
fn a_build_dropped_without_asking_saves_nothing_and_leaves_no_record_without_its_output() {
    let world = World::new();
    let marker = format!("shikumi-engine-unsaved-{}", std::process::id());
    let held = format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER);
    let rooting = worktree_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let plan = Arc::new(finished_two(&world, &held));
        let trace = Arc::new(Trace::start());
        let stopped =
            stopped_part_way(&world, &engine, plan, &rooting, (&trace, &marker), || {}).await;
        assert!(stopped.is_none(), "the build ended unasked: {stopped:?}");
        // a dropped build's processes end as the runtime runs what the drop left, so this waits
        // on the runtime rather than blocking it.
        let gone = tokio::time::timeout(Duration::from_secs(10), async {
            while !running(&marker).is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(gone.is_ok(), "the dropped build's process outlived it");
        // a's and b's outputs, as the next build makes them again.
        let finished: Vec<StorePath> = [("a", b"a\n"), ("b", b"b\n")]
            .into_iter()
            .map(|(name, bytes)| {
                let nar = shikumi_derivation::NarNode::directory_of([("out", bytes.to_vec())])
                    .to_nar()
                    .unwrap();
                world
                    .store
                    .dir()
                    .source_address(
                        &StoreName::new(name.to_owned()).unwrap(),
                        nar.hash,
                        shikumi_derivation::References::default(),
                    )
                    .unwrap()
                    .path()
                    .clone()
            })
            .collect();
        let asked = finished.clone();
        let recorded = world
            .database
            .read(move |read| read.outputs(&asked))
            .unwrap();
        for path in recorded.keys() {
            assert!(
                world.store.holds(path),
                "{path} has a record and isn't in the store"
            );
        }
        let next = Arc::new(finished_two(&world, "echo c > $out"));
        let built = engine
            .build_rooted(
                next,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        for unit in &built.units[..2] {
            assert!(
                matches!(unit.outcome, Outcome::Ran { .. }),
                "a unit the dropped build finished was reused"
            );
        }
        let made: Vec<StorePath> = built.units[..2]
            .iter()
            .map(|unit| unit.output.clone())
            .collect();
        assert_eq!(made, finished, "the outputs checked weren't the units' own");
    });
}

/// a plan's units' costs, by unit, none of them zero.
struct Costs(Vec<u32>);

impl Costs {
    fn of(&self, unit: usize) -> std::num::NonZeroU32 {
        std::num::NonZeroU32::new(self.0[unit]).expect("no cost is zero")
    }
}

/// a plan whose unit 0's warm state, which the engine asks for before its process runs, waits
/// until a process carrying `marker` runs, and says whether one did.
struct SeedsWhile {
    shells: Shells,
    costs: Costs,
    marker: String,
    seen: std::sync::Mutex<Option<bool>>,
}

impl Plan for SeedsWhile {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.shells.action(unit, inputs)
    }

    fn cost(&self, unit: usize) -> std::num::NonZeroU32 {
        self.costs.of(unit)
    }

    fn warm(
        &self,
        unit: usize,
        _: &[StorePath],
        _: &Action,
        _: &std::collections::BTreeMap<String, String>,
        _: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<shikumi_engine::Warm> {
        if unit == 0 {
            let seen = shikumi_testing::within(Duration::from_secs(10), || {
                !running(&self.marker).is_empty()
            });
            *self.seen.lock().unwrap() = Some(seen);
        }
        None
    }
}

// a build slot is the process's alone. a unit working out its warm state, before its process,
// holds none. with one slot, x waits in its warm hook until y's process runs, which it can only
// while x holds no slot. q, the tallest, runs first. y, taller than x, is ready once q ends, while
// x holds the open admission, and sets up on a lead place.
#[test]
fn a_unit_preparing_its_run_holds_no_build_slot() {
    let world = World::new();
    let marker = format!("shikumi-engine-preparing-{}", std::process::id());
    let plan = Arc::new(SeedsWhile {
        shells: world.shells(&[
            ("x", &[], "echo x > $out"),
            ("q", &[], "echo q > $out"),
            (
                "y",
                &[1],
                &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
            ),
        ]),
        costs: Costs(vec![1, 10, 5]),
        marker: marker.clone(),
        seen: std::sync::Mutex::new(None),
    });
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        // y never ends, so the build doesn't either. it's dropped once x has had its answer.
        let _ = tokio::time::timeout(Duration::from_secs(15), build).await;
    });
    assert_all_gone(&marker);
    assert_eq!(
        *plan.seen.lock().unwrap(),
        Some(true),
        "x kept the only build slot while it worked out its warm state, so y never ran"
    );
}

/// a plan that records each unit that reached its warm state, which the engine asks for once the
/// unit holds its place for unit work, before its sandbox's setup. each `held` unit then waits
/// there, holding its place, until the test lets it go.
struct Warmed {
    shells: Shells,
    costs: Costs,
    held: Vec<bool>,
    go: std::sync::atomic::AtomicBool,
    warmed: std::sync::Mutex<BTreeSet<usize>>,
}

impl Plan for Warmed {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.shells.action(unit, inputs)
    }

    fn cost(&self, unit: usize) -> std::num::NonZeroU32 {
        self.costs.of(unit)
    }

    fn warm(
        &self,
        unit: usize,
        _: &[StorePath],
        _: &Action,
        _: &std::collections::BTreeMap<String, String>,
        _: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<shikumi_engine::Warm> {
        self.warmed.lock().unwrap().insert(unit);
        if self.held[unit] {
            shikumi_testing::within(Duration::from_secs(10), || {
                self.go.load(std::sync::atomic::Ordering::SeqCst)
            });
        }
        None
    }
}

/// a plan whose units after the first each wait in their synthesis until `open` when `gated`
/// says so, and that records every time a unit reached its warm state, which the engine asks for
/// once the unit holds its place, before its sandbox's setup. a unit set up twice shows twice.
struct Arriving {
    shells: Shells,
    costs: Costs,
    gated: Vec<bool>,
    open: std::sync::atomic::AtomicBool,
    synthesized: std::sync::Mutex<BTreeSet<usize>>,
    warmed: std::sync::Mutex<Vec<usize>>,
}

/// fails unless every unit `warmed` names reached its warm state once.
fn assert_set_up_once(warmed: &[usize]) {
    let mut once = warmed.to_vec();
    once.sort_unstable();
    once.dedup();
    assert_eq!(once.len(), warmed.len(), "a unit set up twice: {warmed:?}");
}

impl Arriving {
    /// units of `shells` costing `costs`, those `gated` waiting in their synthesis until the test
    /// opens the gate, which starts open where none is.
    fn new(shells: Shells, costs: &[u32], gated: Vec<bool>) -> Self {
        Self {
            shells,
            costs: Costs(costs.to_vec()),
            open: std::sync::atomic::AtomicBool::new(!gated.contains(&true)),
            gated,
            synthesized: std::sync::Mutex::new(BTreeSet::new()),
            warmed: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl Plan for Arriving {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        if self.gated[unit] {
            shikumi_testing::within(Duration::from_secs(10), || {
                self.open.load(std::sync::atomic::Ordering::SeqCst)
            });
            self.synthesized.lock().unwrap().insert(unit);
        }
        self.shells.action(unit, inputs)
    }

    fn cost(&self, unit: usize) -> std::num::NonZeroU32 {
        self.costs.of(unit)
    }

    fn warm(
        &self,
        unit: usize,
        _: &[StorePath],
        _: &Action,
        _: &std::collections::BTreeMap<String, String>,
        _: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<shikumi_engine::Warm> {
        self.warmed.lock().unwrap().push(unit);
        None
    }
}

// a unit set up and waiting for its slot keeps its admission, however tall the units that arrive,
// and a taller one sets up beside it on a lead place. there's one slot, so one open place and one
// lead. after a first unit, three short units that never end are ready. one takes the slot, one
// sets up on the open place, and the third waits, no taller than the line. a tall unit made ready
// then takes the lead place and sets up while they wait, and no unit sets up twice.
#[test]
fn a_unit_set_up_and_waiting_keeps_its_admission_when_a_taller_one_arrives() {
    let world = World::new();
    let marker = format!("shikumi-engine-kept-{}", std::process::id());
    let forever = format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER);
    let plan = Arc::new(Arriving::new(
        world.shells(&[
            ("g", &[], "echo g > $out"),
            ("s1", &[0], &forever),
            ("s2", &[0], &forever),
            ("s3", &[0], &forever),
            ("t", &[0], "echo t > $out"),
        ]),
        &[1, 1, 1, 1, 50],
        vec![false, false, false, false, true],
    ));
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        // how many of `units` have set up, whichever short unit takes the slot first.
        let set_up = |plan: &Arriving, units: &[usize]| {
            let warmed = plan.warmed.lock().unwrap();
            units.iter().filter(|unit| warmed.contains(unit)).count()
        };
        // the build never ends by itself. it's dropped once the check is done.
        let checked = tokio::time::timeout(Duration::from_secs(10), async {
            while !(set_up(&plan, &[1, 2, 3]) >= 2 && !running(&marker).is_empty()) {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
            plan.open.store(true, std::sync::atomic::Ordering::SeqCst);
            while set_up(&plan, &[4]) == 0 {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await;
        assert!(
            checked.is_ok(),
            "the tall unit didn't set up while the short ones waited: {:?}",
            plan.warmed.lock().unwrap()
        );
    });
    assert_all_gone(&marker);
    assert_set_up_once(&plan.warmed.lock().unwrap());
}

// each unit's line names the height its claims were ordered by, the plan's costs summed along the
// costliest chain from it to the build's end. what a reading of the build's admission waits sets
// each holder's urgency against the waiter's by.
#[test]
fn a_unit_s_line_names_the_height_its_claims_were_ordered_by() {
    let world = World::new();
    let plan = Arc::new(Arriving::new(
        world.shells(&[
            ("g", &[], "echo g > $out"),
            ("m", &[0], "echo m > $out"),
            ("t", &[1], "echo t > $out"),
            ("s", &[0], "echo s > $out"),
        ]),
        &[2, 3, 5, 1],
        vec![false; 4],
    ));
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("the build failed");
        let lines = lines(trace);
        let heights: Vec<Option<u32>> = ["g", "m", "t", "s"]
            .iter()
            .map(|name| unit_line(&lines, name).height)
            .collect();
        assert_eq!(heights, [Some(10), Some(8), Some(5), Some(1)]);
    });
}

// a unit's line says how the build's run started its task, the build watched as a command's is.
// g, with no inputs, starts alone in the run's first poll. m and s, g's dependents, start together
// in the poll that took g's end, m before s. each start's parts follow one another.
#[test]
fn a_unit_s_line_says_how_its_task_was_started() {
    let world = World::new();
    let plan = Arc::new(Arriving::new(
        world.shells(&[
            ("g", &[], "echo g > $out"),
            ("m", &[0], "echo m > $out"),
            ("t", &[1], "echo t > $out"),
            ("s", &[0], "echo s > $out"),
        ]),
        &[2, 3, 5, 1],
        vec![false; 4],
    ));
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        trace
            .watched(engine.build(plan, &trace, shikumi_trace::Chain::start()))
            .await
            .expect("the build failed");
        let lines = lines(trace);
        let started = |name: &str| {
            unit_line(&lines, name)
                .started
                .unwrap_or_else(|| panic!("{name}'s line doesn't say how it started"))
        };
        let (g, m, s) = (started("g"), started("m"), started("s"));
        assert!(g.poll.is_some() && m.poll.is_some(), "{g:?} {m:?}");
        assert_eq!(g.before, 0);
        assert_ne!(g.poll, m.poll, "g's dependents started in g's own poll");
        assert_eq!((m.poll, m.before, s.before), (s.poll, 0, 1));
        for start in [g, m, s] {
            assert!(
                start.gathering.end_ns <= start.wrapping.start_ns
                    && start.wrapping.end_ns <= start.spawning.start_ns
                    && start.gathering.start_ns <= start.polled_ns,
                "{start:?}"
            );
        }
    });
}

// a cold build's unit lines say each lookup it made of them. each was by the derivation the unit
// was made into, missed, and read before the build's own records could exist. its build line says
// when the records of what it handed over committed, after every lookup.
#[test]
fn a_build_s_lines_say_each_unit_s_lookup_and_when_its_records_committed() {
    let world = World::new();
    let plan = Arc::new(Arriving::new(
        world.shells(&[("g", &[], "echo g > $out"), ("m", &[0], "echo m > $out")]),
        &[1, 1],
        vec![false; 2],
    ));
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        trace
            .watched(engine.build(plan, &trace, shikumi_trace::Chain::start()))
            .await
            .expect("the build failed");
        // the engine leaves the build line to its backend, which the trace gives the commit to.
        trace.build(shikumi_trace::BuildLine::default());
        let lines = lines(trace);
        let records = shikumi_trace::build_line(&lines)
            .map(|build| build.records.as_deref().copied())
            .expect("the build ended with its build line")
            .expect("the build line doesn't say when its records committed");
        assert!(
            records.queued_ns <= records.commit.start_ns
                && records.commit.start_ns <= records.commit.end_ns,
            "{records:?}"
        );
        for name in ["g", "m"] {
            let lookups = &unit_line(&lines, name).lookups;
            let last = lookups
                .last()
                .unwrap_or_else(|| panic!("{name}'s line says no lookup"));
            assert_eq!(last.found, shikumi_trace::LookupFound::Missed, "{last:?}");
            assert!(
                last.derivation
                    .as_ref()
                    .is_some_and(|drv| drv.as_str().ends_with(".drv")),
                "{last:?}"
            );
            let read = last
                .by_derivation
                .unwrap_or_else(|| panic!("{name}'s lookup says no read of the index"));
            assert!(
                read.end_ns <= records.commit.start_ns,
                "{read:?} {records:?}"
            );
        }
    });
}

// a build never checkpoints the state database before it returns. the WAL is left
// to the worktree's owner, whose checkpoint is the only one.
#[test]
fn a_build_runs_no_checkpoint_before_it_returns() {
    let world = World::new();
    let plan = Arc::new(Arriving::new(
        world.shells(&[("g", &[], "echo g > $out")]),
        &[1],
        vec![false],
    ));
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        trace
            .watched(engine.build(plan, &trace, shikumi_trace::Chain::start()))
            .await
            .expect("the build failed");
        let lines = lines(trace);
        let checkpoints: Vec<&shikumi_trace::Span> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Span(span) if span.step() == Step::Checkpoint => Some(span),
                _ => None,
            })
            .collect();
        assert_eq!(checkpoints, Vec::<&shikumi_trace::Span>::new());
    });
}

// a taller unit made ready while the open place is a set-up unit's takes the lead place, sets up
// beside it, and gets the next slot that comes free. there's one slot, one open place and one
// lead. three short units of a second each are ready, one running and one set up and waiting, then
// a tall unit is made ready. the processes start short, tall, short, short, and every unit sets up
// once.
#[test]
fn a_taller_unit_made_ready_while_every_admission_is_set_up_gets_the_slot_after_the_next() {
    let world = World::new();
    let plan = Arc::new(Arriving::new(
        world.shells(&[
            ("g", &[], "echo g > $out"),
            ("s1", &[0], "{bb} sleep 1; echo s1 > $out"),
            ("s2", &[0], "{bb} sleep 1; echo s2 > $out"),
            ("s3", &[0], "{bb} sleep 1; echo s3 > $out"),
            ("t", &[0], "echo t > $out"),
        ]),
        &[1, 1, 1, 1, 50],
        vec![false, false, false, false, true],
    ));
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        let built = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                // two short units set up, whichever took the slot first.
                let set_up = {
                    let warmed = plan.warmed.lock().unwrap();
                    [1, 2, 3]
                        .iter()
                        .filter(|unit| warmed.contains(unit))
                        .count()
                        >= 2
                };
                if set_up {
                    plan.open.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                tokio::select! {
                    built = &mut build => return built,
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await;
        built.expect("the build ended").unwrap();
    });
    let lines = lines(trace);
    let mut started: Vec<(u64, String)> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) if span.step() == Step::ProcessStart => {
                Some((span.start_ns(), span.unit()?.as_str().to_owned()))
            }
            _ => None,
        })
        .collect();
    started.sort();
    let order: Vec<&str> = started
        .iter()
        .map(|(_, unit)| unit.as_str())
        .filter(|unit| !unit.starts_with('g'))
        .map(|unit| {
            if unit.starts_with('s') {
                "short"
            } else {
                "tall"
            }
        })
        .collect();
    assert_eq!(order, ["short", "tall", "short", "short"], "{started:?}");
    assert_set_up_once(&plan.warmed.lock().unwrap());
}

// a unit's place for unit work covers its setup and its output, not its process. with two slots,
// and so places for four units' work, a takes a slot and never ends, q runs and ends, and b1 and
// b2, on the open places, hold theirs in their warm state. c1 and c2, taller and ready once q
// ends, take the lead places and both set up while a runs, which they could only if a, in its
// slot, held no place.
#[test]
fn a_unit_waiting_for_a_slot_or_running_holds_no_place_for_unit_work() {
    let world = World::new();
    let marker = format!("shikumi-engine-places-{}", std::process::id());
    let plan = Arc::new(Warmed {
        shells: world.shells(&[
            (
                "a",
                &[],
                &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
            ),
            ("q", &[], "echo q > $out"),
            ("b1", &[], "echo b1 > $out"),
            ("b2", &[], "echo b2 > $out"),
            ("c1", &[1], "echo c1 > $out"),
            ("c2", &[1], "echo c2 > $out"),
        ]),
        costs: Costs(vec![100, 50, 1, 1, 10, 10]),
        held: vec![false, false, true, true, false, false],
        go: std::sync::atomic::AtomicBool::new(false),
        warmed: std::sync::Mutex::new(BTreeSet::new()),
    });
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::new(2).expect("two isn't zero"))
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        // a never ends, so the build doesn't either. it's dropped once the four have set up.
        let all_set_up = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                let set_up = {
                    let warmed = plan.warmed.lock().unwrap();
                    [2, 3, 4, 5].iter().all(|unit| warmed.contains(unit))
                };
                if !running(&marker).is_empty() && set_up {
                    break;
                }
            }
        })
        .await;
        plan.go.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!running(&marker).is_empty(), "a ended before the check");
        assert!(
            all_set_up.is_ok(),
            "only {:?} set up while a ran: a unit in its slot kept its place for unit work",
            plan.warmed.lock().unwrap()
        );
    });
    assert_all_gone(&marker);
}

/// a plan whose unit `late` takes its action a while after the rest, so it asks for a build slot
/// after them.
struct AsksLate {
    shells: Shells,
    late: usize,
}

impl Plan for AsksLate {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        if unit == self.late {
            std::thread::sleep(Duration::from_millis(300));
        }
        self.shells.action(unit, inputs)
    }
}

// a free build slot goes to the unit with the most work still depending on it, not to the one that
// asked first. with one slot, three ready leaves ask at once and the head of a chain three units
// long asks last, while the first leaf runs, and the head runs before the third leaf, which asked
// first.
#[test]
fn a_free_slot_goes_to_the_head_of_the_longest_chain_however_late_it_asks() {
    let world = World::new();
    let plan = Arc::new(AsksLate {
        shells: world.shells(&[
            ("leaf0", &[], "{bb} sleep 0.5; echo 0 > $out"),
            ("leaf1", &[], "{bb} sleep 0.5; echo 1 > $out"),
            ("leaf2", &[], "{bb} sleep 0.5; echo 2 > $out"),
            ("head", &[], "echo head > $out"),
            ("chain0", &[3], "{bb} cat {input} > $out"),
            ("chain1", &[4], "{bb} cat {input} > $out"),
        ]),
        late: 3,
    });
    let order = runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN).await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let lines = lines(trace);
        let mut started: Vec<(u64, &str)> = ["leaf0", "leaf1", "leaf2", "head"]
            .into_iter()
            .map(|unit| {
                let start = spans(&lines, Step::ProcessStart, unit)
                    .first()
                    .unwrap_or_else(|| panic!("{unit} never started a process"))
                    .start_ns();
                (start, unit)
            })
            .collect();
        started.sort();
        started
            .into_iter()
            .map(|(_, unit)| unit.to_owned())
            .collect::<Vec<_>>()
    });
    let at = |unit: &str| order.iter().position(|ran| ran == unit).unwrap();
    assert!(
        at("head") < at("leaf2"),
        "a leaf that asked first went ahead of the chain's head: {order:?}"
    );
}

// no run directory that staged an output goes while its build runs, so no removal is beside a
// unit's compile. with a and b done and c running, all three run directories are still there. here
// c never ends, so the build can't have reached the end that sets them aside.
#[test]
fn no_run_directory_goes_while_its_build_runs() {
    let world = World::new();
    let marker = format!("shikumi-engine-staging-{}", std::process::id());
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out"),
        (
            "c",
            &[1],
            &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
        ),
    ]));
    let work = world.work();
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        let running = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if run_dirs(&work).len() >= 3 && !running(&marker).is_empty() {
                    break;
                }
            }
        })
        .await;
        assert!(running.is_ok(), "c never ran after a and b");
        // a and b ended long before this, many times over.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let runs = run_dirs(&work).len();
        assert_eq!(runs, 3, "{runs} run directories were left while c ran");
    });
    assert_all_gone(&marker);
}

// two units of one build whose actions differ but whose outputs have the same name and bytes
// share one address. a run that stages it while the first's directory is kept binds the first
// run's, so the cache holds one copy of it, and c reads it from there. nothing goes to the store.
#[test]
fn two_units_with_the_same_output_hand_the_cache_one_copy() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("a", &[], "echo same > $out"),
                ("b", &[], "printf 'same\\n' > $out"),
                ("c", &[0, 1], "{bb} cat {input} > $out; echo c >> $out"),
            ])
            .named(0, "same")
            .named(1, "same"),
    );
    let work = world.work();
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("a build whose units share an output failed");
        let [a, b, c] = &built.units[..] else {
            panic!("three units were planned");
        };
        assert_eq!(a.output, b.output, "the two outputs have one address");
        let nar = |contents: &[u8]| {
            shikumi_derivation::NarNode::directory_of([("out", contents.to_vec())])
                .to_nar()
                .unwrap()
                .bytes
        };
        let (same, read) = (nar(b"same\n"), nar(b"same\nc\n"));
        assert_eq!(
            [a.sent, b.sent, c.sent],
            [0, 0, 0],
            "an output was sent to the store"
        );
        assert_eq!(world.store.received(), 0, "the store was sent bytes");
        assert_eq!(
            built.cached.len(),
            2,
            "the shared output has more than one copy"
        );
        for (output, expected) in [(&a.output, &same), (&c.output, &read)] {
            assert_eq!(&world.nar_of(output), expected);
        }
    });
    let left = engine_entries(&work, STAGING).len();
    assert_eq!(left, 0, "{left} run directories outlived the build");
}

/// a metadata unit writing its file, its codegen unit writing the same file, saying so, then
/// running `tail` before its own file, and a unit reading the metadata.
fn pair_plan(world: &World, tail: &str) -> Shells {
    world.shells(&[
        ("meta", &[], "{bb} mkdir $out; echo interface > $out/lib.rmeta"),
        (
            "code",
            &[],
            &format!(
                "{{bb}} mkdir $out; echo interface > $out/lib.rmeta; echo '{RELEASED}'; {tail}; echo code > $out/lib.rlib"
            ),
        ),
        ("reader", &[0], "{bb} cat {input}/lib.rmeta > $out"),
    ])
    .paired(0, 1)
}

fn compile_window(lines: &[Line], unit: &str) -> (u64, u64) {
    let found = spans(lines, Step::Compile, unit);
    assert_eq!(found.len(), 1, "unit {unit} compiled {} times", found.len());
    (found[0].start_ns(), found[0].end_ns())
}

// what a fused pair's one process gave both its units is handed to the cache as each unit's own
// copy, which holds the stats its row records, so the next build of the same plan finds both there
// and runs nothing.
#[test]
fn a_fused_pair_s_handed_copies_hold_and_the_next_build_reuses_them() {
    let world = World::new();
    let plan = Arc::new(pair_plan(&world, "true"));
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        drop(built);
        let again = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        for (unit, produced) in again.units.iter().enumerate() {
            assert_eq!(
                produced.outcome,
                Outcome::Reused,
                "unit {unit} ran again over its cached output"
            );
        }
    });
}

// a pair both of whose units have to run is one process. the metadata unit's output is the file
// the codegen unit's program wrote, released when it said so, and a unit reading the metadata
// runs beside the rest of that process. the released output has the bytes the metadata unit's
// own program would have given.
#[test]
fn a_fused_pair_runs_one_process_and_releases_its_metadata_early() {
    let world = World::new();
    let plan = Arc::new(pair_plan(&world, "{bb} sleep 2"));
    let (built, lines) = runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        drop(engine);
        (built, lines(trace))
    });
    for unit in [0, 1] {
        assert_eq!(
            built.units[unit].outcome,
            Outcome::Ran {
                run: Run::OwnedSandbox {
                    fused: true,
                    seeded: false
                },
                provenance: Provenance::Asserted,
            },
            "unit {unit} didn't run fused"
        );
    }
    assert!(
        spans(&lines, Step::Compile, "meta").is_empty(),
        "the metadata unit's own program ran beside the fused process"
    );
    let (_, code_end) = compile_window(&lines, "code");
    let (reader_start, _) = compile_window(&lines, "reader");
    assert!(
        reader_start < code_end,
        "the metadata's reader waited for the whole codegen process"
    );

    // the same store, so the output's address can only match, under a database of its own, so the
    // metadata unit's action isn't found and runs.
    let alone = World::over(world.store.clone());
    let unpaired = Arc::new(alone.shells(&[(
        "meta",
        &[],
        "{bb} mkdir $out; echo interface > $out/lib.rmeta",
    )]));
    let ran_alone = runtime().block_on(async {
        alone
            .engine()
            .await
            .build(
                unpaired,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap()
    });
    assert_eq!(
        built.units[0].output, ran_alone.units[0].output,
        "the released metadata isn't what the metadata unit's own program gives"
    );
}

// a pair's line is the run's. the release it carries is when the slot read it, which is before
// the slot saw the program end, so it falls inside the compile it names. the hard case is the
// line, the end of the output and the exit all there by the time the engine looks. holding the
// runtime's one thread from before the program says its line until it's gone makes that case.
#[test]
fn a_line_read_with_its_programs_exit_falls_inside_its_compile() {
    let world = World::new();
    let token = format!("shikumi-line-at-exit-{}", std::process::id());
    let plan = Arc::new(
        world
            .shells(&[
                (
                    "meta",
                    &[],
                    "{bb} mkdir $out; echo interface > $out/lib.rmeta",
                ),
                (
                    "code",
                    &[],
                    &format!(
                        "{}{{bb}} mkdir $out; echo interface > $out/lib.rmeta; \
                         echo code > $out/lib.rlib; echo '{RELEASED}'",
                        programs::waiting(&token)
                    ),
                ),
                ("reader", &[0], "{bb} cat {input}/lib.rmeta > $out"),
            ])
            .paired(0, 1),
    );
    let lines = runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let holding = tokio::spawn(async move {
            while programs::program(&token).is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // from here the runtime's thread is this task's until the program has gone.
            programs::let_go(&token);
            let gone = shikumi_testing::within(Duration::from_secs(30), || {
                programs::program(&token).is_none()
            });
            assert!(gone, "the program never said its line and exited");
        });
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        holding.await.unwrap();
        assert!(matches!(
            built.units[0].outcome,
            Outcome::Ran {
                run: Run::OwnedSandbox { fused: true, .. },
                ..
            }
        ));
        drop(engine);
        lines(trace)
    });
    compile_window(&lines, "code");
}

// a build that fails while a pair's process runs past its line stops that process, whose output
// was already released part way through it. its compile is still in the trace, ended where it was
// stopped and marked so, so the release into it has a span to name, the trace validates, and its
// failed line names every path the build added.
#[test]
fn a_failed_build_s_trace_keeps_a_pair_stopped_after_its_line() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                (
                    "meta",
                    &[],
                    "{bb} mkdir $out; echo interface > $out/lib.rmeta",
                ),
                (
                    "code",
                    &[],
                    &format!(
                        "{{bb}} mkdir $out; echo interface > $out/lib.rmeta; echo '{RELEASED}'; \
                         {{bb}} sleep 60; echo code > $out/lib.rlib"
                    ),
                ),
                ("reader", &[0], "{bb} cat {input}/lib.rmeta > $out; exit 1"),
            ])
            .paired(0, 1),
    );
    let store = world.store.shared();
    let before = store.len();
    let lines = runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let failed = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await;
        assert!(
            failed.is_err(),
            "the reader's failure didn't fail the build"
        );
        trace.failed();
        drop(engine);
        lines(trace)
    });
    let code = spans(&lines, Step::Compile, "code");
    assert!(
        code.len() == 1 && code[0].stopped(),
        "the stopped process isn't one stopped compile: {code:?}"
    );
    let added = lines
        .iter()
        .find_map(|line| match line {
            Line::Failed(failed) => Some(failed.added.clone()),
            _ => None,
        })
        .expect("a failed build's trace ends with its failed line");
    for path in &added {
        let path = store.dir().parse(path).unwrap();
        assert!(store.holds(&path), "{path} is named added but isn't held");
    }
    assert_eq!(
        store.len() - before,
        added.len(),
        "the store gained paths its trace doesn't name: {added:?}"
    );
}

// the pair's process takes one slot, its codegen unit's, from the process's start until it
// exits. with one slot, the pair still runs, and the reader of its metadata waits for
// the slot until the process has ended.
#[test]
fn a_fused_pair_holds_one_slot_from_its_start_to_its_process_s_exit() {
    let world = World::new();
    let plan = Arc::new(pair_plan(&world, "{bb} sleep 1"));
    let lines = runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::new(1).unwrap()).await;
        let trace = Arc::new(Trace::start());
        let built = tokio::time::timeout(
            Duration::from_secs(60),
            engine.build(plan, &trace, shikumi_trace::Chain::start()),
        )
        .await
        .expect("a fused pair with one slot never finished: it waited for a second slot")
        .unwrap();
        assert!(matches!(
            built.units[0].outcome,
            Outcome::Ran {
                run: Run::OwnedSandbox { fused: true, .. },
                ..
            }
        ));
        drop(engine);
        lines(trace)
    });
    let (_, code_end) = compile_window(&lines, "code");
    let (reader_start, _) = compile_window(&lines, "reader");
    assert!(
        reader_start >= code_end,
        "the metadata's reader ran while the fused process held the only slot"
    );
}

// the process belongs to the codegen unit's task, not the metadata unit's, which is done once the
// metadata is released. a build dropped after that still stops the process, and its slot comes
// back. the same one-slot engine builds again.
#[test]
fn dropping_a_build_after_its_metadata_is_released_stops_the_fused_process() {
    let world = World::new();
    let marker = format!("shikumi-engine-fused-drop-{}", std::process::id());
    let plan = Arc::new(pair_plan(
        &world,
        &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
    ));
    let work = world.work();
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::new(1).unwrap())
            .await;
        {
            let trace = Arc::new(Trace::start());
            let build = engine.build(plan, &trace, shikumi_trace::Chain::start());
            tokio::pin!(build);
            let released = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    tokio::select! {
                        ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                        () = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                    // the metadata unit's output is copied into a run directory of its own once the
                    // process says it's written.
                    if run_dirs(&work).len() > 1 && !running(&marker).is_empty() {
                        break;
                    }
                }
            })
            .await;
            assert!(released.is_ok(), "the metadata was never released");
        }
        // the dropped build's tasks end when the runtime next runs them, which this build lets
        // it do. it needs the one slot, which the fused process held.
        let again = Arc::new(world.shells(&[("after", &[], "echo after > $out")]));
        tokio::time::timeout(
            Duration::from_secs(60),
            engine.build(again, &Arc::new(Trace::start()), shikumi_trace::Chain::start()),
        )
        .await
        .expect("the dropped build's fused process kept its slot")
        .unwrap();
        assert_all_gone(&marker);
    });
}

// an index entry naming a built output the store has since collected says nothing about what the
// unit gives now. the unit runs, and its new output, asserted, takes the entry's place, where
// otherwise the entry would stay on the lost output and the unit would run on every build.
#[test]
fn an_entry_whose_built_output_was_collected_gives_way_to_the_next_run() {
    let world = World::new();
    // a unit whose bytes differ on every run, as one that isn't reproducible gives.
    let plan = Arc::new(world.shells(&[("unit", &[], "echo $$ $RANDOM > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let first = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let lost = first.units[0].output.clone();
        drop(first);
        // a derivation built the same bytes, so the record moved to built and to the store. then
        // they're collected.
        let found = lost.clone();
        let mut record = world
            .database
            .read_blocking(move |read| read.outputs(std::slice::from_ref(&found)))
            .await
            .unwrap()
            .remove(&lost)
            .unwrap();
        record.facts.provenance = Provenance::Built;
        record.facts.home = shikumi_state::Home::Store;
        world
            .database
            .write_blocking(move |write| write.record_outputs(&[record]))
            .await
            .unwrap();
        world.store.remove(&lost);
        let second = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let now = second.units[0].output.clone();
        assert_ne!(now, lost);
        drop(second);
        let drv = plan
            .action(0, &[])
            .unwrap()
            .derivation(world.store.dir())
            .unwrap()
            .path()
            .clone();
        let looked_up = drv.clone();
        let indexed = world
            .database
            .read_blocking(move |read| read.actions(std::slice::from_ref(&looked_up)))
            .await
            .unwrap();
        assert_eq!(
            indexed.get(&drv),
            Some(&now),
            "the index stayed on a collected output, so the unit would run on every build"
        );
    });
}

/// the descriptors this process holds of a filesystem no mount in its own namespace shows. a
/// slot's view is a tmpfs mounted only in the slot's namespace, which Shikumi holds through a
/// descriptor of a detached copy of it, and only such a descriptor is one.
fn views_held() -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let mounted: std::collections::HashSet<u64> = std::fs::read_to_string("/proc/self/mountinfo")
        .unwrap()
        .lines()
        .filter_map(|line| {
            let (major, minor) = line.split(' ').nth(2)?.split_once(':')?;
            Some(libc::makedev(major.parse().ok()?, minor.parse().ok()?))
        })
        .collect();
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|fd| {
            std::fs::metadata(fd).is_ok_and(|held| held.is_dir() && !mounted.contains(&held.dev()))
        })
        .collect()
}

// a slot's view goes with its build whatever the last program to run in it left there, a directory
// it made unwritable included. it's memory, and an engine that runs for weeks would otherwise keep
// a view per slot for every build.
#[test]
fn a_slot_s_view_goes_with_its_build_whatever_its_program_left() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[(
        "locker",
        &[],
        "{bb} mkdir -p {store}/left/inside && {bb} touch {store}/left/inside/f \
         && {bb} chmod 500 {store}/left/inside && echo out > $out",
    )]));
    let runtime = runtime();
    let held_before = views_held();
    runtime.block_on(async {
        let engine = world.engine().await;
        engine
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
    });
    // the slots go off the runtime's workers, so the runtime stays up while they do.
    let gone = shikumi_testing::within(Duration::from_secs(5), || views_held() == held_before);
    assert!(gone, "a slot's view outlived its build: {:?}", views_held());
    drop(runtime);
}

// the owned sandbox makes a program's output as a directory, so an action that writes a file is
// built as its own derivation, once what it reads is in the store, and the build says which unit
// went that way and why. the units around it still run in the sandbox.
#[test]
fn an_action_that_writes_a_file_is_built_as_a_derivation_and_says_so() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("a", &[], "echo a > $out"),
                ("file", &[0], "{bb} cat {input} > $out; echo file >> $out"),
                ("c", &[1], "{bb} cat {input} > $out; echo c >> $out"),
            ])
            .writing_a_file(1),
    );
    runtime().block_on(async {
        let built = world
            .engine()
            .await
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("a build with a file output failed");
        let ran = |unit: usize| match &built.units[unit].outcome {
            Outcome::Ran { run, .. } => *run,
            other => panic!("unit {unit} didn't run: {other:?}"),
        };
        assert!(matches!(ran(0), Run::OwnedSandbox { .. }));
        assert_eq!(ran(1), Run::Derivation);
        assert!(matches!(ran(2), Run::OwnedSandbox { .. }));
        let said: Vec<&String> = built
            .warnings
            .iter()
            .filter(|w| w.starts_with("file:"))
            .collect();
        assert_eq!(said.len(), 1, "{:?}", built.warnings);
        assert!(said[0].contains("writes a file"), "{}", said[0]);
        // the derivation's output, whatever the store built it as, is what the next unit read.
        let file = std::fs::read_to_string(world.copy_of(&built, &built.units[1].output)).unwrap();
        let read = std::fs::read_to_string(world.copy_of(&built, &built.units[2].output) + "/out")
            .unwrap();
        assert_eq!(read, format!("{file}c\n"));
    });
}

/// what [`unmountable_view`] does when the test below runs it in a process of its own.
const UNMOUNTABLE: &str = "SHIKUMI_ENGINE_UNMOUNTABLE_VIEW";

// a view that can't mount makes the owned sandbox unavailable, as any step of its setup does. the
// engine says, once, that every unit is built as its own derivation and is slower for it, naming
// the view's mount and its error, and the build goes on that way. a seccomp filter refuses the
// view's mount, which its flags alone pick out, in a process of its own.
#[test]
fn a_view_that_can_t_mount_turns_the_owned_sandbox_off_and_says_why() {
    let output = shikumi_testing::rerun("unmountable_view")
        .env(UNMOUNTABLE, "1")
        .output()
        .unwrap();
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && printed.contains("built as derivations"),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// an engine made once the view's mount is refused, and a build on it. it prints the fallback's
/// notice and how the build went. it filters this process's system calls for good, so it runs
/// only in a process of its own.
#[test]
#[ignore = "run by a_view_that_can_t_mount_turns_the_owned_sandbox_off_and_says_why alone"]
fn unmountable_view() {
    if std::env::var_os(UNMOUNTABLE).is_none() {
        return;
    }
    refuse_view_mounts();
    let world = World::new();
    runtime().block_on(async {
        let (engine, fallback) = Engine::new(
            world.store.shared(),
            world.database.clone(),
            config(
                world.store.dir().clone(),
                world.directory.path(),
                NonZeroUsize::new(2).unwrap(),
                Choice::Edit,
            ),
        )
        .await
        .unwrap();
        let notice = fallback
            .expect("the owned sandbox started with its view refused")
            .to_string();
        assert!(
            notice.contains("slower") && notice.contains("mounting its view in memory failed"),
            "{notice}"
        );
        assert!(notice.contains(&std::io::Error::from_raw_os_error(libc::EPERM).to_string()));
        assert_eq!(engine.executor(), Executor::Derivation);
        let plan = Arc::new(world.shells(&[("unit", &[], "echo built > $out")]));
        let built = engine
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("the build failed with the owned sandbox off");
        assert_eq!(built.units.len(), 1);
        println!("built as derivations: {notice}");
    });
}

/// makes every `mount` this process makes with the view's flags fail with EPERM, through a
/// seccomp filter on the call's number and the low half of its fourth argument, the flags (`struct
/// seccomp_data` in Linux 5.12 include/uapi/linux/seccomp.h).
fn refuse_view_mounts() {
    let load = |at: u32| libc::sock_filter {
        code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
        jt: 0,
        jf: 0,
        k: at,
    };
    let unless = |value: u32, skip: u8| libc::sock_filter {
        code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
        jt: 0,
        jf: skip,
        k: value,
    };
    let give = |value: u32| libc::sock_filter {
        code: (libc::BPF_RET | libc::BPF_K) as u16,
        jt: 0,
        jf: 0,
        k: value,
    };
    let flags = (libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOATIME) as u32;
    let mut filter = [
        load(0),
        unless(libc::SYS_mount as u32, 3),
        load(16 + 3 * 8),
        unless(flags, 1),
        give(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
        give(libc::SECCOMP_RET_ALLOW),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: prctl with these options takes plain values.
    let set_no_new_privs = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    assert_eq!(set_no_new_privs, 0);
    // SAFETY: the program points at the live filter, of the length it gives.
    let set = unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            libc::SECCOMP_FILTER_FLAG_TSYNC,
            &program as *const libc::sock_fprog,
        )
    };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
}

// a build killed outright leaves its engine's directory behind, with its run directories and its
// jobserver. the next engine on the work directory removes those of every engine that has ended,
// read-only directories a program made among them included. that covers an engine whose pid the
// kernel has since given this one. it leaves alone a running engine's, whose lock it can't take,
// and one whose lock something else removed.
#[test]
fn an_ended_engine_s_leftovers_go_with_the_next_engine() {
    use std::os::unix::fs::PermissionsExt;
    let world = World::new();
    let engines = world.work().join(ENGINES);
    let ended_name = format!("{}-0123456789abcdef", std::process::id());
    let lock = |name: &str| engines.join(format!("{name}{LOCK}"));
    let (ended, unlocked, live) = (
        engines.join(&ended_name),
        engines.join("2-lock-gone"),
        engines.join("3-live"),
    );
    let made = |engine: &Path| {
        [
            engine.join(STAGING).join("0"),
            engine.join(STAGING).join("1"),
        ]
    };
    for engine in [&ended, &unlocked, &live] {
        for dir in made(engine) {
            std::fs::create_dir_all(dir.join("made/below")).unwrap();
            std::fs::write(dir.join("made/below/out"), "x").unwrap();
            std::fs::set_permissions(dir.join("made"), std::fs::Permissions::from_mode(0o500))
                .unwrap();
        }
        std::fs::write(engine.join(format!("{JOBSERVER}2")), "").unwrap();
    }
    std::fs::File::create(lock(&ended_name)).unwrap();
    let holder = std::fs::File::create(lock("3-live")).unwrap();
    holder.lock_shared().unwrap();
    let plan = Arc::new(world.shells(&[("unit", &[], "echo built > $out")]));
    runtime().block_on(async {
        world
            .engine()
            .await
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("an ended engine's leftovers failed the build");
    });
    assert!(!ended.exists(), "an ended engine's directory stayed");
    assert!(!lock(&ended_name).exists(), "an ended engine's lock stayed");
    assert!(
        !lock("2-lock-gone").exists(),
        "the sweep made a lock for a directory without one"
    );
    for dir in made(&live).into_iter().chain(made(&unlocked)) {
        assert!(
            dir.join("made/below/out").exists(),
            "a running engine's {} went",
            dir.display()
        );
        std::fs::set_permissions(dir.join("made"), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
}

// a program may leave its output, and its store directory, without the owner's permissions, as
// `chmod -R a-w $out` does, which a daemon's builder may. the output is read where it was
// written, once its permissions are given back, and a unit that reads it sees it as a daemon's
// would.
#[test]
fn an_output_its_program_locked_is_taken_and_read() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        (
            "locked",
            &[],
            "{bb} mkdir -p $out/d && echo inside > $out/d/f && {bb} chmod 0 $out/d/f && \
             {bb} chmod 0 $out/d && {bb} chmod a-w $out && {bb} chmod 0 {store}",
        ),
        ("reader", &[0], "{bb} cat {input}/d/f > $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        engine
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("an output its program locked failed the build");
    });
}

// a fused pair's codegen program can make the file it releases a link to a host file. what the
// metadata unit gets is never the host file's bytes, which no declared input holds.
#[test]
fn a_released_link_doesnt_copy_a_host_file() {
    let world = World::new();
    let secret = world.directory.path().join("secret");
    std::fs::write(&secret, "host secret\n").unwrap();
    let plan = Arc::new(
        world
            .shells(&[
                (
                    "meta",
                    &[],
                    "{bb} mkdir $out; echo interface > $out/lib.rmeta",
                ),
                (
                    "code",
                    &[],
                    &format!(
                        "{{bb}} mkdir $out; {{bb}} ln -s {} $out/lib.rmeta; echo '{RELEASED}'; \
                     echo code > $out/lib.rlib",
                        secret.display()
                    ),
                ),
            ])
            .paired(0, 1),
    );
    let built = runtime().block_on(async {
        world
            .engine()
            .await
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
    });
    let error = built.expect_err("a release through a link was handed over");
    assert!(
        error.to_string().contains("lib.rmeta: is a link"),
        "the build failed, but not for the link: {error}"
    );
}

// a program can make its output a link to a host directory, which is what the output is, and a
// unit reading the output sees that link, as under a daemon, never the host directory it names.
#[test]
fn an_output_that_s_a_link_shows_its_readers_no_host_file() {
    let world = World::new();
    let host = world.directory.path().join("host");
    std::fs::create_dir(&host).unwrap();
    std::fs::write(host.join("secret"), "host secret\n").unwrap();
    let plan = Arc::new(world.shells(&[
        (
            "linker",
            &[],
            &format!("{{bb}} ln -s {} $out", host.display()),
        ),
        (
            "reader",
            &[0],
            "{bb} cat {input}/secret > $out 2>/dev/null || echo unread > $out",
        ),
    ]));
    let read = runtime().block_on(async {
        let built = world
            .engine()
            .await
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("a build whose output is a link failed");
        world.nar_of(&built.units[1].output)
    });
    let unread = shikumi_derivation::NarNode::directory_of([("out", b"unread\n".to_vec())])
        .to_nar()
        .unwrap()
        .bytes;
    assert_eq!(
        read,
        unread,
        "the reader read the host file its input's link names: {}",
        String::from_utf8_lossy(&read)
    );
}

// an engine that ends cleanly leaves nothing of its own in the work directory, its lock included,
// beside what its build set aside for a remover. an engine runs once per command, and the work
// directory outlives thousands of them.
#[test]
fn an_engine_that_ends_cleanly_leaves_nothing_behind() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("unit", &[], "echo built > $out")]));
    let runtime = runtime();
    runtime.block_on(async {
        let engine = world.engine().await;
        engine
            .build(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
    });
    let work = world.work();
    let left = || -> Vec<PathBuf> {
        let mut left = Vec::new();
        let mut walking = vec![work.clone()];
        while let Some(dir) = walking.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path == work.join("root")
                    || path == work.join("warm")
                    || path == work.join(shikumi_engine::layout::SET_ASIDE_LOCK)
                {
                    continue;
                }
                if entry.file_type().unwrap().is_dir() {
                    walking.push(path);
                } else {
                    left.push(path);
                }
            }
        }
        left
    };
    // the build set its run directories aside for a remover. the rest goes with the engine, off
    // the runtime's workers.
    assert!(shikumi_engine::has_set_aside(&work));
    shikumi_engine::remove_set_aside(&work).unwrap();
    let gone = shikumi_testing::within(Duration::from_secs(5), || left().is_empty());
    assert!(gone, "an engine that ended cleanly left {:?}", left());
    drop(runtime);
}

// two engines can share a work directory with the same pid, from two PID namespaces or as two
// engines in one process. each builds with entries of its own.
#[test]
fn two_engines_with_one_pid_build_side_by_side() {
    let world = World::new();
    let plan = || {
        Arc::new(world.shells(&[
            ("first", &[], "{bb} sleep 1; echo first > $out"),
            ("second", &[0], "echo second > $out"),
        ]))
    };
    runtime().block_on(async {
        let (one, two) = tokio::join!(world.engine(), world.engine());
        let (first, second) = (Arc::new(Trace::start()), Arc::new(Trace::start()));
        let (one, two) = tokio::join!(
            one.build(plan(), &first, shikumi_trace::Chain::start()),
            two.build(plan(), &second, shikumi_trace::Chain::start())
        );
        one.expect("the first engine's build failed beside the second's");
        two.expect("the second engine's build failed beside the first's");
    });
}

// a unit that reads a node is shown, at its named path, each input the node names, though its
// action names only the node. the node stands for them. it's written, not run, and it's the cache's
// as an output is, its row naming what it refers to.
#[test]
fn a_node_shows_what_it_names_and_is_the_cache_s() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("lib", &[], "echo lib > $out"),
                ("lib-node", &[0], ""),
                ("reader", &[1], "{bb} cat {store}/.shikumi-lib/out > $out"),
            ])
            .node(1),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await;
        let built = built.expect("a reader through a node builds");
        assert_eq!(built.units[1].outcome, Outcome::Written);
        let read = std::fs::read_to_string(world.copy_of(&built, &built.units[2].output) + "/out");
        assert_eq!(
            read.unwrap(),
            "lib\n",
            "the reader didn't see the library the node names"
        );
        for produced in &built.units {
            assert!(
                built.cached.contains_key(&produced.output),
                "{:?} isn't in the cache",
                produced
            );
        }
        assert!(
            built.cached[&built.units[1].output]
                .references
                .contains(&built.units[0].output),
            "the node doesn't refer to what it names"
        );
    });
}

// a node may name another node, and a unit reading the first is shown what both name, two
// levels down, though its action names only the first.
#[test]
fn a_node_naming_a_node_shows_what_both_name() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("deep", &[], "echo deep > $out"),
                ("deep-node", &[0], ""),
                ("mid", &[], "echo mid > $out"),
                ("mid-node", &[2, 1], ""),
                (
                    "reader",
                    &[3],
                    "{bb} cat {store}/.shikumi-mid/out {store}/.shikumi-deep/out > $out",
                ),
            ])
            .node(1)
            .node(3),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("a reader through two nodes builds");
        let read = std::fs::read_to_string(world.copy_of(&built, &built.units[4].output) + "/out");
        assert_eq!(read.unwrap(), "mid\ndeep\n");
        lines(trace);
    });
}

// a node that names a path as a node the build has no node at is refused before anything reads
// it, naming the path, rather than leaving the reader without what that node would have named.
#[test]
fn a_node_naming_what_isn_t_a_node_is_refused() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("lib", &[], "echo lib > $out"),
                ("lib-node", &[0], ""),
                ("reader", &[1], "echo read > $out"),
            ])
            .node(1)
            .planted(1, Plant::NotANode),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let refused = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect_err("a node naming a library as a node built");
        assert!(
            matches!(&refused, EngineError::Plan(message) if message.contains("-lib ")),
            "{refused}"
        );
    });
}

// a node whose file names a path the node doesn't refer to is refused before it's addressed.
// that path would be outside the node's closure, so a reader could find it collected.
#[test]
fn a_node_whose_file_names_what_it_doesn_t_refer_to_is_refused() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("lib", &[], "echo lib > $out"),
                ("lib-node", &[0], ""),
                ("reader", &[1], "echo read > $out"),
            ])
            .node(1)
            .planted(1, Plant::Unreferenced),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let refused = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect_err("a node naming what it doesn't refer to built");
        assert!(
            matches!(&refused, EngineError::Plan(message) if message.contains("doesn't refer to")),
            "{refused}"
        );
    });
}

// a node's named input is shown at a path of its name's, so a name that isn't a store name,
// such as a path, an empty or an overlong one, is refused as the plan's fault when the node is
// written, by the rule an action's named input takes, never reaching the sandbox as something
// to bind.
#[test]
fn a_node_naming_an_input_by_what_isn_t_a_store_name_is_refused() {
    let long: &'static str = Box::leak("n".repeat(300).into_boxed_str());
    for bad in ["", "a/b", "../../x", "a\nb", "a b", long] {
        let world = World::new();
        let plan = Arc::new(
            world
                .shells(&[
                    ("lib", &[], "echo lib > $out"),
                    ("lib-node", &[0], ""),
                    ("reader", &[1], "echo read > $out"),
                ])
                .node(1)
                .planted(1, Plant::Named(bad)),
        );
        runtime().block_on(async {
            let engine = world.engine().await;
            let trace = Arc::new(Trace::start());
            let refused = engine
                .build(plan, &trace, shikumi_trace::Chain::start())
                .await
                .expect_err("a node naming an input by a bad name built");
            // the refusal says why the name isn't one, in the store name's own words.
            let why = shikumi_derivation::StoreName::new(bad)
                .unwrap_err()
                .to_string();
            assert!(
                matches!(&refused, EngineError::Plan(message)
                    if message.contains("store name") && message.contains(&why)),
                "{bad:?} was refused as {refused}, without {why:?}"
            );
        });
    }
}

// a build names the outputs it handed the cache. one an earlier build handed over and no owner has
// landed yet is still in the front tier, as what this build made is, and isn't among them.
#[test]
fn a_build_names_only_the_outputs_it_handed_the_cache_itself() {
    let world = World::new();
    let first = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    let second =
        Arc::new(world.shells(&[("a", &[], "echo a > $out"), ("b", &[], "echo b > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let mut handed = Vec::new();
        for plan in [first, Arc::clone(&second), second] {
            let built = engine
                .build(
                    plan,
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                )
                .await
                .unwrap();
            let in_front = built.cached.values().filter(|row| row.front.is_some());
            let names: Vec<_> = built
                .handed
                .iter()
                .map(|path| path.name().to_owned())
                .collect();
            handed.push((names.join(" "), in_front.count()));
        }
        assert_eq!(
            handed,
            [("a".to_owned(), 1), ("b".to_owned(), 2), (String::new(), 2)],
            "what each build handed over, beside the outputs its result has in the front tier"
        );
    });
}

// a build that reuses an output of Shikumi's cache records the use, so eviction, least recently
// used first, weighs it by when it was last read and not when it was made. an output reused
// later is used later than one made beside it and never read since. the uses the first build
// recorded are forgotten, as a grain's age would leave them due.
#[test]
fn a_reused_cached_output_is_used_later_than_one_never_read() {
    let world = World::new();
    let first = Arc::new(world.shells(&[("a", &[], "echo a > $out"), ("b", &[], "echo b > $out")]));
    let second =
        Arc::new(world.shells(&[("a", &[], "echo a > $out"), ("c", &[], "echo c > $out")]));
    let (a, b) = runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build(
                first,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let (a, b) = (built.units[0].output.clone(), built.units[1].output.clone());
        assert!(
            built.cached.contains_key(&a) && built.cached.contains_key(&b),
            "the outputs aren't the cache's, so the test can't fail"
        );
        drop(built);
        let made = vec![a.clone(), b.clone()];
        world
            .database
            .write_blocking(move |write| write.forget_warm(&made))
            .await
            .unwrap();
        let again = engine
            .build(
                second,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert_eq!(again.units[0].output, a);
        assert!(
            matches!(again.units[0].outcome, Outcome::Reused),
            "a wasn't reused, so the test can't fail"
        );
        (a, b)
    });
    let used: HashMap<StorePath, i64> = world
        .database
        .read(|read| read.warm())
        .unwrap()
        .into_iter()
        .collect();
    assert!(
        used.get(&a) > used.get(&b),
        "a reused output reads as used no later than one never read since: {used:?}"
    );
}

// a source kept on disk as a tree is shown to the units that read it from there.
#[test]
fn a_source_kept_on_disk_is_read_from_its_tree() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(
        world
            .shells(&[("reader", &[], "{bb} cat {source}/src/lib.rs > $out")])
            .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("a unit reads its source from the tree");
        let read = std::fs::read_to_string(world.copy_of(&built, &built.units[0].output) + "/out");
        assert_eq!(read.unwrap(), "fn f() {}\n");
        lines(trace);
    });
}

// a tree is shown read-only. a unit writing under its source's path fails, and the tree keeps
// the bytes its address says, so the next unit shown it reads what the source holds.
#[test]
fn a_unit_writing_into_its_source_fails_and_leaves_the_tree_as_it_was() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(
        world
            .shells(&[(
                "writer",
                &[],
                "echo changed > {source}/src/lib.rs && echo wrote > $out",
            )])
            .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let refused = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect_err("a unit wrote into its source");
        assert!(matches!(refused, EngineError::Unit { .. }), "{refused}");
    });
    let kept = std::fs::read_to_string(tree.path().join("src/lib.rs")).unwrap();
    assert_eq!(kept, "fn f() {}\n", "the tree was written");
}

/// a plan of one unit whose output names its source, laid out in `tree`, as a program that keeps
/// `CARGO_MANIFEST_DIR` does.
fn naming_its_source(world: &World, tree: &Path) -> Shells {
    world
        .shells(&[("named", &[], "echo {source} > $out")])
        .sourced(tree, &[("src/lib.rs", "fn f() {}\n")])
}

// a person may run a placed program the moment its build returns, so the source it names is in the
// store by then, with its row, added once no unit runs. that holds of a source its unit was shown
// as a sorted copy too. an output nobody places is Shikumi's own, and asks nothing of the store.
#[test]
fn a_placed_program_s_source_is_in_the_store_once_its_build_returns() {
    for (placed, lists) in [(true, false), (true, true), (false, false), (false, true)] {
        let world = World::new();
        let tree = tempfile::tempdir().unwrap();
        let mut plan = naming_its_source(&world, tree.path());
        if placed {
            plan = plan.placing(0);
        }
        if lists {
            plan = plan.listing();
        }
        let source = plan.source().unwrap().clone();
        runtime().block_on(async {
            let engine = world.engine().await;
            let trace = Arc::new(Trace::start());
            let built = engine
                .build_rooted(
                    Arc::new(plan),
                    &trace,
                    shikumi_trace::Chain::start(),
                    &worktree_rooting(&world),
                )
                .await
                .unwrap();
            assert_eq!(built.warnings, Vec::<String>::new());
            drop(built);
            assert_eq!(world.store.holds(&source), placed);
            let recorded = world.database.read(shikumi_cache::store_paths).unwrap();
            assert_eq!(recorded.contains(&source), placed);
            if !placed {
                assert_eq!(world.store.opens(), 0);
                return;
            }
            let lines = lines(trace);
            let ran = spans(&lines, Step::Compile, "named")
                .iter()
                .map(|span| span.end_ns())
                .max()
                .expect("the unit ran");
            let added = lines
                .iter()
                .find_map(|line| match line {
                    Line::Span(span) if span.step() == Step::SourceAdd => Some(span.start_ns()),
                    _ => None,
                })
                .expect("the source's add is a step");
            assert!(ran <= added, "the source was added beside a unit");
        });
    }
}

// a store that can't be reached fails nothing the owned sandbox made. the build says which source a
// placed program will miss, and leaves the generation owed in a file, so a crash loses none of it.
// an owner that can't reach the store either leaves it owed, and the first that can makes it.
#[test]
fn a_push_the_store_can_t_take_stays_owed_until_an_owner_makes_it() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(naming_its_source(&world, tree.path()).placing(0));
    let source = plan.source().unwrap().clone();
    let rooting = worktree_rooting(&world);
    runtime().block_on(async {
        world.store.unreachable(true);
        let build = || async {
            world
                .engine()
                .await
                .build_rooted(
                    plan.clone(),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                    &rooting,
                )
                .await
                .unwrap()
        };
        let built = build().await;
        assert!(built.owed);
        let shown = world.store.dir().display(&source);
        assert!(
            built.warnings.iter().any(|said| said.contains(&shown)),
            "{:?}",
            built.warnings
        );
        drop(built);
        // a later build finds everything made and the push still owed.
        let again = build().await;
        assert_eq!(again.units[0].outcome, Outcome::Reused);
        assert!(again.owed);
        drop(again);
        let own = || async {
            let owner = shikumi_engine::Owner::hold(
                world.store.shared(),
                world.database.clone(),
                world.store.dir().clone(),
                rooting.generations.dir(),
                shikumi_transport::MemoryHold::default(),
            )
            .await
            .unwrap();
            let mut chain = shikumi_trace::Chain::start();
            owner.run(&Trace::start(), &mut chain).await.unwrap()
        };
        let kept = own().await;
        assert!(kept.owed.is_some() && rooting.generations.has_pending());
        drop(kept);
        world.store.unreachable(false);
        let made = own().await;
        assert!(made.owed.is_none() && made.generation.is_some());
        drop(made);
        assert!(!rooting.generations.has_pending());
        world.store.collect_garbage();
        assert!(world.store.holds(&source), "the source isn't rooted");
    });
}

// a unit whose action writes a file is a derivation's to build, so what it reads goes to the store
// first. that's a write of the build's own, which waits until none of its compilers runs. the one
// here runs until the build has nothing left to do but wait for it.
#[test]
fn what_a_derivation_reads_in_the_owned_sandbox_waits_for_a_gap_to_be_added() {
    let world = World::new();
    let plan = world
        .shells(&[
            ("lib", &[], "echo lib > $out"),
            ("held", &[], HELD),
            ("file", &[0], "{bb} cat {input} > $out"),
        ])
        .writing_a_file(2);
    runtime().block_on(async {
        let engine = world.engine().await;
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let had = world.store.paths();
        let acting = tokio::spawn({
            let (work, store) = (world.work(), world.store.shared());
            async move {
                let started = || files_named(&work, "started");
                let lib = || files_named(&work, "out");
                let ready = || !started().is_empty() && !lib().is_empty();
                assert!(yielding_until(ready).await, "the units never ran");
                settled().await;
                assert_eq!(store.paths(), had, "added beside a compiler");
                std::fs::write(started()[0].with_file_name("go"), "").unwrap();
            }
        });
        let built = beside(engine.build(Arc::new(plan), &trace, start), acting)
            .await
            .unwrap();
        let lib = built.units[0].output.clone();
        drop(built);
        assert!(
            world.store.holds(&lib),
            "the derivation's input was never added"
        );
        let recorded = world.database.read(shikumi_cache::store_paths).unwrap();
        assert!(recorded.contains(&lib));
    });
}

// an input a build found in the cache is one its derivation waits for too. the add waits for the
// compiler here, so a derivation that didn't wait for the add would go first and be refused.
#[test]
fn a_derivation_in_the_owned_sandbox_waits_for_an_input_found_in_the_cache() {
    let world = World::new();
    let first = world.shells(&[("lib", &[], "echo lib > $out")]);
    let second = world
        .shells(&[
            ("lib", &[], "echo lib > $out"),
            ("held", &[], HELD),
            ("before", &[], "echo before > $out"),
            ("file", &[0, 2], "{bb} cat {input} > $out"),
        ])
        .writing_a_file(2)
        .writing_a_file(3);
    runtime().block_on(async {
        let engine = world.engine().await;
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let lib = {
            let built = engine.build(Arc::new(first), &trace, start).await.unwrap();
            built.units[0].output.clone()
        };
        // `before` ends only once the compiler runs, so the add `file` asks for comes beside it.
        let before = world.store.pause(shikumi_transport::Operation::Build);
        let acting = tokio::spawn({
            let (work, store) = (world.work(), world.store.shared());
            async move {
                before.entered.notified().await;
                let started = || files_named(&work, "started");
                assert!(yielding_until(|| !started().is_empty()).await);
                before.release.notify_one();
                settled().await;
                // a build that has failed took its compiler with it, and says why itself.
                let Some(running) = started().pop() else {
                    return;
                };
                assert!(!store.holds(&lib), "added beside a compiler");
                std::fs::write(running.with_file_name("go"), "").unwrap();
            }
        });
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let built = beside(engine.build(Arc::new(second), &trace, start), acting)
            .await
            .expect("the derivation went before its input");
        assert_eq!(built.units[0].outcome, Outcome::Reused);
        assert!(world.store.holds(&built.units[0].output));
    });
}

// what a unit built as a derivation reads may be a source the plan keeps on disk or a download, and
// neither is in the store in an owned build. each goes there first, with its row.
#[test]
fn a_derivation_in_the_owned_sandbox_reads_a_source_and_a_download() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = world
        .shells(&[("file", &[], "{bb} cat {source}/a {fetched} > $out")])
        .writing_a_file(0)
        .sourced(tree.path(), &[("a", "a source\n")])
        .fetching("served", "served");
    let source = plan.source().unwrap().clone();
    let fetched = plan.fetch.as_ref().unwrap().output("out").unwrap().clone();
    runtime().block_on(async {
        let engine = world.engine().await;
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let built = engine.build(Arc::new(plan), &trace, start).await;
        drop(built.expect("the store lacked what the derivation reads"));
        let recorded = world.database.read(shikumi_cache::store_paths).unwrap();
        for path in [&source, &fetched] {
            assert!(world.store.holds(path) && recorded.contains(path), "{path}");
        }
    });
}

/// waits until a build has nothing left to do but wait: every thread but the test's own, which runs
/// its tasks between looks, is asleep over many looks in a row.
async fn settled() {
    let looks = std::sync::Mutex::new((0, Vec::new()));
    let asleep = || {
        let (quiet, seen) = &mut *looks.lock().unwrap();
        // a slot's thread waits for the program it started without being interruptible, so it reads
        // as awake for as long as the program runs.
        let mut awake = shikumi_testing::awake();
        awake.retain(|thread| thread != "shikumi-slot (D)");
        *quiet = if awake.is_empty() { *quiet + 1 } else { 0 };
        if !awake.is_empty() {
            *seen = awake;
        }
        *quiet == 40
    };
    let settled = yielding_until(asleep).await;
    assert!(settled, "still awake last: {:?}", looks.lock().unwrap().1);
}

/// a program that runs until `go` is put beside its output's `started`.
const HELD: &str = "{bb} touch $out/started; until [ -e $out/go ]; do {bb} sleep 0.01; done; \
                    {bb} rm $out/started $out/go; echo held > $out/out";

/// each file named `name` under `dir`.
fn files_named(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, kind) = (entry.path(), entry.file_type());
        if kind.is_ok_and(|kind| kind.is_dir()) {
            found.extend(files_named(&path, name));
        } else if entry.file_name() == name {
            found.push(path);
        }
    }
    found
}

// a build in the owned sandbox writes nothing of its own to the cache, the state or the store while
// one of its compilers runs. the compiler here runs until the test lets it go, by which time the
// build has something of each kind to write: a download with no memory to go to, an input of a
// unit built as a derivation, a use of an output it found, a row whose copy is gone, and what two
// units made.
#[test]
fn an_owned_build_writes_nothing_beside_its_compiler() {
    let world = World::new();
    let first = world.shells(&[
        ("found", &[], "echo found > $out"),
        ("lost", &[], "echo lost > $out"),
    ]);
    let second = world
        .shells(&[
            ("found", &[], "echo found > $out"),
            ("lost", &[], "echo lost > $out"),
            ("held", &[], HELD),
            ("lib", &[], "echo lib > $out"),
            ("file", &[3], "{bb} cat {input} > $out"),
            ("reads", &[0], "{bb} cat {fetched} > $out"),
        ])
        .writing_a_file(4)
        .fetching("served", "served");
    runtime().block_on(async {
        let engine = world.engine().await;
        let rooting = worktree_rooting(&world);
        let build = |plan: Shells| {
            let (engine, rooting) = (&engine, &rooting);
            async move {
                let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
                engine
                    .build_rooted(Arc::new(plan), &trace, start, rooting)
                    .await
                    .unwrap()
            }
        };
        let built = build(first).await;
        let lost = built.cached[&built.units[1].output].front.clone().unwrap();
        drop(built);
        shikumi_tree::remove_tree(&lost).unwrap();

        let work = world.work();
        let store = PathBuf::from(world.store.dir().as_str());
        let mut writes = writes::Writes::under(&[world.directory.path(), &store], &[&work]);
        let beside_it = Arc::new(std::sync::Mutex::new(None));
        let acting = tokio::spawn({
            let beside_it = beside_it.clone();
            async move {
                let started = || files_named(&work, "started");
                assert!(
                    yielding_until(|| !started().is_empty()).await,
                    "it never ran"
                );
                writes.taken();
                let made = |text: &str| {
                    files_named(&work, "out")
                        .iter()
                        .any(|out| std::fs::read_to_string(out).is_ok_and(|is| is == text))
                };
                let others = || made("lib\n") && made("lost\n");
                assert!(yielding_until(others).await, "the others never ran");
                settled().await;
                *beside_it.lock().unwrap() = Some(writes.taken());
                std::fs::write(started()[0].with_file_name("go"), "").unwrap();
            }
        });
        let built = beside(build(second), acting).await;
        assert_eq!(built.units[0].outcome, Outcome::Reused);
        assert!(
            matches!(built.units[1].outcome, Outcome::Ran { .. }),
            "no row was forgotten"
        );
        drop(built);
        let written = beside_it.lock().unwrap().take().unwrap();
        assert!(written.is_empty(), "written beside a compiler: {written:?}");
    });
}

/// each of the state database's tables, with its rows as text.
fn tables(database: &Database) -> BTreeMap<String, Vec<String>> {
    let text = |row: &rusqlite::Row<'_>, columns: usize| {
        (0..columns)
            .map(|at| row.get_ref(at).map(|value| format!("{value:?}")))
            .collect::<Result<Vec<_>, _>>()
            .map(|columns| columns.join(" "))
    };
    database
        .read(|read| {
            let listed: Vec<String> = read
                .reading(
                    "list tables",
                    "SELECT name FROM sqlite_master WHERE type = 'table'",
                )?
                .query_map([], |row| row.get(0))
                .and_then(Iterator::collect)
                .map_err(read.fail("list tables"))?;
            listed
                .into_iter()
                .map(|name| {
                    let mut all = read.reading("read a table", &format!("SELECT * FROM {name}"))?;
                    let columns = all.column_count();
                    let rows = all
                        .query_map([], |row| text(row, columns))
                        .and_then(Iterator::collect)
                        .map_err(read.fail("read a table"))?;
                    Ok((name, rows))
                })
                .collect()
        })
        .unwrap()
}

// a build of derivations has the daemon read what a unit needs from the store, so some of its
// writes can't wait. while one unit builds, the others' go on, and what they write is what the list
// of exceptions names, and nothing in the cache.
#[test]
fn a_build_of_derivations_writes_only_what_s_excepted_beside_a_compiler() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("a", &[], "echo a > $out"),
                ("b", &[], "echo b > $out"),
                ("a-node", &[0], ""),
                ("b-node", &[1], ""),
                ("reads-a", &[2], "echo a > $out"),
                ("reads-b", &[3], "echo b > $out"),
            ])
            .node(2)
            .node(3),
    );
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            world.store.shared(),
            world.database.clone(),
            config(
                world.store.dir().clone(),
                world.directory.path(),
                CORES,
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let work = world.work();
        let database = world.directory.path().join("state.sqlite");
        let journals = ["-wal", "-shm"].map(|end| shikumi_state::beside(&database, end));
        let mut writes = writes::Writes::under(
            &[world.directory.path()],
            &[&work, &database, &journals[0], &journals[1]],
        );
        // the first unit to build is held, and the other chain goes on to its end.
        let held = world.store.pause(shikumi_transport::Operation::Build);
        let builds = {
            let store = world.store.shared();
            move || store.calls(shikumi_transport::Operation::Build)
        };
        let seen = Arc::new(std::sync::Mutex::new(None));
        let acting = tokio::spawn({
            let (seen, database) = (seen.clone(), world.database.clone());
            async move {
                held.entered.notified().await;
                writes.taken();
                let before = tables(&database);
                assert!(
                    yielding_until(|| builds() == 3).await,
                    "the others never built"
                );
                settled().await;
                *seen.lock().unwrap() = Some((writes.taken(), before, tables(&database)));
                held.release.notify_one();
            }
        });
        let start = shikumi_trace::Chain::start();
        let trace = Arc::new(Trace::start());
        beside(engine.build(plan, &trace, start), acting)
            .await
            .unwrap();
        let (written, before, after) = seen.lock().unwrap().take().unwrap();
        assert!(written.is_empty(), "written beside a compiler: {written:?}");
        let changed: BTreeSet<&str> = after
            .iter()
            .filter(|(name, rows)| before.get(*name) != Some(rows))
            .map(|(name, _)| name.as_str())
            .collect();
        let excepted: BTreeSet<&str> = shikumi_engine::Excepted::ALL
            .iter()
            .flat_map(|one| one.tables().iter().copied())
            .collect();
        assert!(
            changed.contains("store_paths"),
            "nothing was written: {changed:?}"
        );
        assert!(
            changed.is_subset(&excepted),
            "{changed:?} isn't all of {excepted:?}"
        );
    });
}

// confirming an output whose action reads a source that neither the store, the cache nor the plan
// has is refused before anything is built, naming the source, rather than left to the daemon's
// refusal of the derivation, which doesn't say why.
#[test]
fn confirming_what_reads_an_unadded_source_names_the_source() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = world
        .shells(&[("reader", &[], "{bb} cat {source}/src/lib.rs > $out")])
        .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]);
    let source = plan.source().unwrap().clone();
    let action = plan.action(0, &[]).unwrap();
    let plan = Arc::new(plan);
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let asserted = built.units[0].output.clone();
        drop(built);
        world.store.remove(&source);
        let refused = engine
            .confirm(
                &asserted,
                &action,
                &[],
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .expect_err("a confirmation built a derivation whose source the store lacks");
        match &refused {
            EngineError::Unadded { missing, .. } => {
                assert_eq!(missing, std::slice::from_ref(&source));
            }
            other => panic!("refused as {other}, not by naming the source"),
        }
        assert!(
            refused.to_string().contains(&source.to_string()),
            "{refused}"
        );
        assert!(!world.store.holds(&source), "the refusal added the source");
    });
}

use shikumi_testing::MEMORY;
use shikumi_testing::passes_with_memory as in_memory;

/// the unit line of `name` in `lines`.
fn unit_line<'a>(lines: &'a [Line], name: &str) -> &'a shikumi_trace::UnitLine {
    lines
        .iter()
        .find_map(|line| match line {
            Line::Unit(unit) if unit.unit.as_str() == name => Some(unit),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{name} has no unit line"))
}

// a unit whose output doesn't fit in the memory filesystem fails there with its own words for it,
// runs again on disk, and the build goes on, its dependent reading the output from disk. the next
// build decides afresh, and starts in memory again.
#[test]
fn a_run_that_fills_memory_runs_again_on_disk_and_the_next_build_starts_in_memory() {
    in_memory("a_run_that_fills_memory_runs_again_on_disk_inside", 8 << 20);
}

#[test]
#[ignore = "run in a namespace of its own by a_run_that_fills_memory_runs_again_on_disk_and_the_next_build_starts_in_memory"]
fn a_run_that_fills_memory_runs_again_on_disk_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let plan = Arc::new(world.shells(&[
        ("a", &[], "{bb} dd if=/dev/zero of=$out bs=1M count=16"),
        ("b", &[0], "{bb} wc -c < {input} > $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine_in_memory(&work).await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("a build whose memory filled failed");
        assert!(built.filled, "the build doesn't say its memory filled");
        let lines = lines(trace);
        assert_eq!(
            unit_line(&lines, "a").ran_out,
            Some(shikumi_trace::RanOut::NoSpace)
        );
        assert_eq!(unit_line(&lines, "b").ran_out, None);
        let b = world.copy_of(&built, &built.units[1].output);
        assert_eq!(
            std::fs::read_to_string(Path::new(&b).join("out"))
                .unwrap()
                .trim(),
            "16777216"
        );
        drop(built);
        for dir in [&work, &world.work()] {
            shikumi_engine::remove_set_aside(dir).unwrap();
        }
        let next = Arc::new(world.shells(&[("c", &[], "echo c > $out")]));
        let built = engine
            .build(
                next,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert!(!built.filled, "the next build began with its memory full");
    });
}

// a unit that fails the same way on disk as in memory runs twice, never more, and the build fails
// with what its run on disk said.
#[test]
fn a_unit_runs_again_on_disk_at_most_once() {
    in_memory("a_unit_runs_again_on_disk_at_most_once_inside", 8 << 20);
}

#[test]
#[ignore = "run in a namespace of its own by a_unit_runs_again_on_disk_at_most_once"]
fn a_unit_runs_again_on_disk_at_most_once_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let fails = format!("echo 'write: {}' >&2; exit 1", shikumi_engine::NO_SPACE);
    let plan = Arc::new(world.shells(&[("a", &[], &fails)]));
    runtime().block_on(async {
        let engine = world.engine_in_memory(&work).await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await;
        assert!(built.is_err(), "a unit that always fails built");
        let lines = lines(trace);
        assert_eq!(
            spans(&lines, Step::Compile, "a").len(),
            2,
            "the unit didn't run once in memory and once on disk"
        );
        assert_eq!(
            unit_line(&lines, "a").ran_out,
            Some(shikumi_trace::RanOut::NoSpace)
        );
    });
}

/// what `build` gives, with `acting`, the test's own part, run beside it. a part that fails ends
/// the test there with its own message, and dropping the build ends its programs. awaited only
/// after the build, a failed part would leave a program waiting to be let go, and the build waiting
/// on that.
async fn beside<B>(build: impl Future<Output = B>, acting: tokio::task::JoinHandle<()>) -> B {
    let (mut build, mut acting) = (std::pin::pin!(build), acting);
    tokio::select! {
        built = &mut build => {
            acting.await.unwrap();
            built
        }
        ended = &mut acting => {
            ended.unwrap();
            build.await
        }
    }
}

/// waits until `done` holds, for 30 s at most, and says whether it did. it yields to the runtime
/// between looks, for a test whose build runs on the same thread.
async fn yielding_until(done: impl Fn() -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !done() {
        if std::time::Instant::now() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    true
}

/// writes `meminfo` as `/proc/meminfo` gives a machine with `available` bytes of `MemAvailable`.
fn plant_meminfo(meminfo: &Path, available: u64) {
    std::fs::write(
        meminfo,
        format!(
            "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
            (64u64 << 30) >> 10,
            available >> 10
        ),
    )
    .unwrap();
}

// a machine held at the line a load near the reserve leaves, `near_reserve` for the build's
// slots, still places a run in memory, and once the run's growth takes the reading under the
// drain line the build drains it to disk. the path the bench's row near the reserve is for.
#[test]
fn a_build_started_at_the_near_reserve_line_places_in_memory_then_drains() {
    in_memory(
        "a_build_started_at_the_near_reserve_line_places_in_memory_then_drains_inside",
        512 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_build_started_at_the_near_reserve_line_places_in_memory_then_drains"]
fn a_build_started_at_the_near_reserve_line_places_in_memory_then_drains_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let meminfo = world.directory.path().join("meminfo");
    // the engine here runs 2 slots, as `engine_reading` makes it.
    plant_meminfo(&meminfo, shikumi_engine::near_reserve(2));
    let token = "a-run-near-the-reserve";
    let plan = Arc::new(world.shells(&[(
        "writer",
        &[],
        &format!(
            "{{bb}} dd if=/dev/zero of=$out bs=1M count=8 2>/dev/null; {}{{bb}} true",
            programs::waiting(token)
        ),
    )]));
    let used = || {
        let space = shikumi_state::memory::space_at(Path::new(MEMORY)).unwrap();
        space.size - space.free
    };
    runtime().block_on(async {
        let engine = world.engine_reading(&work, Some(&meminfo)).await;
        let trace = Arc::new(Trace::start());
        let planting = meminfo.clone();
        let reacting = tokio::spawn(async move {
            let first = loop {
                if let Some(pid) = programs::program(token) {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            let placed = used() > 4 << 20;
            // what the run's growth leaves is under the drain line, still over the reserve.
            plant_meminfo(&planting, shikumi_state::memory::RESERVE + (256 << 20));
            let stopped = yielding_until(|| programs::program(token) != Some(first)).await;
            if !stopped {
                programs::let_go(token);
            }
            assert!(
                placed,
                "the run wasn't placed in memory at the near-reserve line"
            );
            assert!(stopped, "the run in memory went on under the drain line");
            assert!(
                yielding_until(|| programs::program(token).is_some()).await,
                "the stopped run didn't run again"
            );
            programs::let_go(token);
        });
        let building = engine.build(plan, &trace, shikumi_trace::Chain::start());
        let built = beside(building, reacting)
            .await
            .expect("a build drained near the reserve failed");
        assert_eq!(
            built.drained,
            Some(shikumi_engine::Drained::Reserve),
            "the build doesn't say the reserve drained it"
        );
        let lines = lines(trace);
        assert_eq!(
            unit_line(&lines, "writer").ran_out,
            Some(shikumi_trace::RanOut::Memory)
        );
    });
}

// a run counts against the reserve while its process runs, not while it waits for a build slot.
// admission lets twice the slots' runs wait, four here, and the machine has room for both slots'
// runs and one more being placed, so a build that counted the waiting ones would drain at its
// fourth placement. one that counts what can write keeps every run in memory.
#[test]
fn runs_waiting_for_a_slot_take_nothing_of_the_reserve() {
    in_memory(
        "runs_waiting_for_a_slot_take_nothing_of_the_reserve_inside",
        512 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by runs_waiting_for_a_slot_take_nothing_of_the_reserve"]
fn runs_waiting_for_a_slot_take_nothing_of_the_reserve_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let meminfo = world.directory.path().join("meminfo");
    // the engine here runs 2 slots, as `engine_reading` makes it. a placement sees at most both
    // slots' runs counted, and asks room for one more.
    plant_meminfo(&meminfo, shikumi_engine::near_reserve(3));
    let names = ["a", "b", "c", "d", "e", "f"];
    let scripts: Vec<String> = names
        .iter()
        .map(|name| format!("{{bb}} sleep 0.3; echo {name} > $out"))
        .collect();
    let units: Vec<(&str, &[usize], &str)> = names
        .iter()
        .zip(&scripts)
        .map(|(name, script)| (*name, &[][..], script.as_str()))
        .collect();
    let plan = Arc::new(world.shells(&units));
    runtime().block_on(async {
        let engine = world.engine_reading(&work, Some(&meminfo)).await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("a build with runs waiting for a slot failed");
        assert_eq!(
            built.drained, None,
            "the build drained with room for every run that could write, so it counted runs \
             waiting for a slot"
        );
        assert!(!built.filled, "the build went to disk");
        let lines = lines(trace);
        for name in names {
            assert_eq!(unit_line(&lines, name).ran_out, None, "{name} ran out");
        }
    });
}

// nothing bounds what a run writes in memory once it's placed. a run that has written past a
// run's room is stopped once the machine's available memory nears its reserve, while it's still
// over it, its memory given back, and it runs again on disk. the build goes on there.
#[test]
fn a_run_writing_in_memory_is_stopped_before_the_reserve_and_runs_again_on_disk() {
    in_memory(
        "a_run_writing_in_memory_is_stopped_before_the_reserve_inside",
        512 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_run_writing_in_memory_is_stopped_before_the_reserve_and_runs_again_on_disk"]
fn a_run_writing_in_memory_is_stopped_before_the_reserve_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let meminfo = world.directory.path().join("meminfo");
    plant_meminfo(&meminfo, 16 << 30);
    let token = "a-run-writing-past-its-room";
    let plan = Arc::new(world.shells(&[(
        "writer",
        &[],
        &format!(
            "{{bb}} dd if=/dev/zero of=$out bs=1M count=300 2>/dev/null; {}{{bb}} true",
            programs::waiting(token)
        ),
    )]));
    let used = || {
        let space = shikumi_state::memory::space_at(Path::new(MEMORY)).unwrap();
        space.size - space.free
    };
    runtime().block_on(async {
        let engine = world.engine_reading(&work, Some(&meminfo)).await;
        let trace = Arc::new(Trace::start());
        let planting = meminfo.clone();
        let reacting = tokio::spawn(async move {
            let first = loop {
                if let Some(pid) = programs::program(token) {
                    break pid;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            };
            assert!(
                used() > 256 << 20,
                "the run in memory didn't write past its room"
            );
            // still over the reserve, since the stop has to come before it's reached.
            let near = shikumi_state::memory::RESERVE + (256 << 20);
            plant_meminfo(&planting, near);
            let stopped = yielding_until(|| programs::program(token) != Some(first)).await;
            if !stopped {
                // the build can't end while its program waits.
                programs::let_go(token);
            }
            assert!(
                stopped,
                "the run in memory went on with the machine near its reserve"
            );
            assert!(
                yielding_until(|| used() < 64 << 20).await,
                "the stopped run's memory wasn't given back"
            );
            let again = yielding_until(|| programs::program(token).is_some()).await;
            assert!(again, "the stopped run didn't run again");
            assert!(used() < 64 << 20, "the run again wrote in memory");
            programs::let_go(token);
        });
        let building = engine.build(plan, &trace, shikumi_trace::Chain::start());
        let built = beside(building, reacting)
            .await
            .expect("a build whose run was stopped in memory failed");
        assert_eq!(
            built.drained,
            Some(shikumi_engine::Drained::Reserve),
            "the build doesn't say the reserve drained it"
        );
        assert!(built.filled, "the drained build didn't go to disk");
        let lines = lines(trace);
        assert_eq!(
            unit_line(&lines, "writer").ran_out,
            Some(shikumi_trace::RanOut::Memory)
        );
    });
}

// a compile error while the memory filesystem is low costs one run on disk that fails the same
// way. the build fails once, with what that run said, and leaves no run directory of either.
#[test]
fn a_genuine_error_while_memory_is_low_fails_once_with_its_own_words() {
    in_memory(
        "a_genuine_error_while_memory_is_low_fails_once_with_its_own_words_inside",
        8 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_genuine_error_while_memory_is_low_fails_once_with_its_own_words"]
fn a_genuine_error_while_memory_is_low_fails_once_with_its_own_words_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    // 3 MiB taken leaves 5 MiB, above the room of 4 MiB as the unit starts. the 2 MiB it
    // writes before its error leave 3 MiB, below it as it fails.
    std::fs::write(Path::new(MEMORY).join("taken"), vec![1u8; 3 << 20]).unwrap();
    let plan = Arc::new(world.shells(&[(
        "a",
        &[],
        "{bb} dd if=/dev/zero of=$out bs=1M count=2; echo 'error[E0308]: mismatched types' >&2; exit 1",
    )]));
    runtime().block_on(async {
        let engine = world.engine_in_memory(&work).await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await;
        let error = built
            .expect_err("a unit with a compile error built")
            .to_string();
        assert_eq!(
            error.matches("mismatched types").count(),
            1,
            "the build's error isn't its run on disk's own: {error}"
        );
        let lines = lines(trace);
        assert_eq!(
            unit_line(&lines, "a").ran_out,
            Some(shikumi_trace::RanOut::FreeSpace)
        );
        assert_eq!(spans(&lines, Step::Compile, "a").len(), 2);
    });
    // a failed build's run directories go once it has ended, wherever they were.
    assert!(
        shikumi_testing::within(Duration::from_secs(10), || {
            run_dirs(&work).is_empty() && run_dirs(&world.work()).is_empty()
        }),
        "a failed build left run directories: {:?} {:?}",
        run_dirs(&work),
        run_dirs(&world.work())
    );
}

/// a rooting in the world's worktree, which may leave an owner its runs' keeps.
fn worktree_rooting(world: &World) -> shikumi_engine::Rooting {
    shikumi_engine::Rooting {
        registered: shikumi_engine::Registered::done(),
        generations: shikumi_outputs::Generations::for_worktree(
            world.directory.path(),
            NonZeroUsize::new(2).unwrap(),
        ),
        cached: false,
        interrupt: None,
        owner: true,
    }
}

/// how many fetches a build's trace says it ran.
fn fetches(lines: &[Line]) -> usize {
    lines
        .iter()
        .filter(|line| {
            matches!(line, Line::Span(span) if span.step() == Step::Build && span.unit().is_none())
        })
        .count()
}

// what a build fetches is the cache's, so a later build of another unit reads it from there, and
// neither asks the store. with no memory to download to, it waits for a gap in the build's
// compilers, which the build says.
#[test]
fn a_fetched_input_is_the_cache_s_and_fetched_once() {
    let world = World::new();
    let plan = |name: &str| {
        Arc::new(
            world
                .shells(&[
                    ("slow", &[], "{bb} sleep 1; echo slow > $out"),
                    (name, &[], "{bb} cat {fetched} > $out"),
                ])
                .fetching("served", "served"),
        )
    };
    runtime().block_on(async {
        world.store.unreachable(true);
        let engine = world.engine().await;
        let rooting = worktree_rooting(&world);
        let build = |plan: Arc<Shells>| {
            let (engine, rooting) = (&engine, &rooting);
            async move {
                let trace = Arc::new(Trace::start());
                let start = shikumi_trace::Chain::start();
                let built = engine.build_rooted(plan, &trace, start, rooting).await;
                (built.unwrap(), trace)
            }
        };
        let first = plan("first");
        let fetched = first.fetch.as_ref().unwrap().output("out").unwrap().clone();
        let (built, trace) = build(first).await;
        let copy = PathBuf::from(world.copy_of(&built, &built.units[1].output)).join("out");
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "served");
        assert!(
            built.warnings.iter().any(|said| said.starts_with("1 of")),
            "{:?}",
            built.warnings
        );
        drop(built);
        let traced = lines(trace);
        assert_eq!(fetches(&traced), 1);
        let slow = spans(&traced, Step::Compile, "slow")[0].end_ns();
        let read = spans(&traced, Step::Compile, "first")[0].start_ns();
        assert!(slow <= read, "the download didn't wait for the compiler");
        // eviction reads this list, so a collection of the cache leaves the next build its input.
        assert!(rooting.generations.kept_local().contains(&fetched));

        let (built, trace) = build(plan("second")).await;
        assert!(matches!(built.units[1].outcome, Outcome::Ran { .. }));
        drop(built);
        assert_eq!(fetches(&lines(trace)), 0, "it was fetched again");
        let (built, trace) = build(plan("second")).await;
        assert!(
            built
                .units
                .iter()
                .all(|unit| unit.outcome == Outcome::Reused)
        );
        drop(built);
        assert_eq!(fetches(&lines(trace)), 0);
    });
}

// what a kept generation was built from isn't the store's to lose, so once a collection has run, a
// build with nothing to do fetches nothing and asks the store nothing.
#[test]
fn a_no_op_after_a_collection_fetches_nothing_and_asks_nothing() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[("reads", &[], "{bb} cat {fetched} > $out")])
            .fetching("served", "served"),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let rooting = worktree_rooting(&world);
        let build = || async {
            let (plan, trace) = (plan.clone(), Arc::new(Trace::start()));
            let start = shikumi_trace::Chain::start();
            let built = engine.build_rooted(plan, &trace, start, &rooting).await;
            (built.unwrap(), trace)
        };
        drop(build().await);
        // whoever provides a toolchain keeps it.
        let kept = shikumi_transport::MemoryHold::default();
        let tools = [world.store.busybox.clone()];
        world.store.hold(&kept, &tools).await.unwrap();
        world.store.collect_garbage();
        world.store.unreachable(true);
        let (built, trace) = build().await;
        assert_eq!(built.units[0].outcome, Outcome::Reused);
        drop(built);
        assert_eq!(fetches(&lines(trace)), 0, "it was fetched again");
    });
}

// a tool a collection took is named, whether or not the build has anything to run with it, since
// what it would call done couldn't be built again.
#[test]
fn a_build_whose_tool_is_gone_names_it() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("a", &[], "echo a > $out")]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let build = || async {
            let (plan, trace) = (plan.clone(), Arc::new(Trace::start()));
            engine
                .build(plan, &trace, shikumi_trace::Chain::start())
                .await
        };
        drop(build().await.unwrap());
        world.store.remove(&world.store.busybox);
        let refused = build().await.expect_err("a build with no tool went on");
        let tool = world.store.dir().display(&world.store.busybox);
        assert!(refused.to_string().contains(&tool), "{refused}");
    });
}

// a power cut can leave a download on disk under its own name with bytes that never reached it, and
// no row. the next build checks what it finds against the declared hash and downloads it again.
#[test]
fn a_download_a_power_cut_tore_is_downloaded_again() {
    let world = World::new();
    let plan = world
        .shells(&[("reads", &[], "{bb} cat {fetched} > $out")])
        .fetching("served", "served");
    let fetched = plan.fetch.as_ref().unwrap().output("out").unwrap().clone();
    let downloads = world.directory.path().join("fetches");
    std::fs::create_dir_all(&downloads).unwrap();
    std::fs::write(downloads.join(fetched.base_name()), "").unwrap();
    runtime().block_on(async {
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let engine = world.engine().await;
        let built = engine.build(Arc::new(plan), &trace, start).await.unwrap();
        let copy = world.copy_of(&built, &built.units[0].output) + "/out";
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "served");
    });
}

// with memory to go to, a download doesn't wait for the build's compilers. it's fetched, checked
// and read beside the one here, which runs until its reader is done, and nothing of it is on disk.
#[test]
fn a_download_with_room_in_memory_goes_there_beside_a_compiler() {
    in_memory("a_download_with_room_in_memory_goes_there_inside", 8 << 20);
}

#[test]
#[ignore = "run in a namespace of its own by a_download_with_room_in_memory_goes_there_beside_a_compiler"]
fn a_download_with_room_in_memory_goes_there_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let plan = world
        .shells(&[
            ("held", &[], HELD),
            ("reads", &[], "{bb} cat {fetched} > $out"),
        ])
        .fetching("served", "served");
    let fetched = plan.fetch.as_ref().unwrap().output("out").unwrap().clone();
    runtime().block_on(async {
        let engine = world.engine_in_memory(&work).await;
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let (on_disk, disk) = (world.directory.path().to_owned(), world.work());
        let acting = tokio::spawn(async move {
            let started = || files_named(&work, "started");
            assert!(
                yielding_until(|| !started().is_empty()).await,
                "it never ran"
            );
            let mut writes = writes::Writes::under(&[&on_disk], &[&disk]);
            let read = || {
                files_named(&work, "out")
                    .iter()
                    .any(|out| std::fs::read_to_string(out).is_ok_and(|is| is == "served"))
            };
            assert!(
                yielding_until(read).await,
                "the download waited for the compiler"
            );
            settled().await;
            assert_eq!(writes.taken(), Vec::<PathBuf>::new(), "written to disk");
            std::fs::write(started()[0].with_file_name("go"), "").unwrap();
        });
        let built = beside(engine.build(Arc::new(plan), &trace, start), acting)
            .await
            .unwrap();
        assert_eq!(built.warnings, Vec::<String>::new());
    });
    let rows = shikumi_cache::testing::rows(&world.database);
    let row = rows.iter().find(|row| row.path == fetched).unwrap();
    assert!(row.front.as_ref().unwrap().starts_with(MEMORY));
}

// a fetch's program is held to its share of memory one file at a time, so one that gives a
// directory could pass it however small each file is. it goes to disk with memory to spare.
#[test]
fn a_fetched_directory_never_goes_to_memory() {
    in_memory("a_fetched_directory_never_goes_to_memory_inside", 8 << 20);
}

#[test]
#[ignore = "run in a namespace of its own by a_fetched_directory_never_goes_to_memory"]
fn a_fetched_directory_never_goes_to_memory_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let plan = world
        .shells(&[("reads", &[], "{bb} cat {fetched}/a {fetched}/b > $out")])
        .fetching_a_directory(&[("a", "one"), ("b", "two")]);
    let fetched = plan.fetch.as_ref().unwrap().output("out").unwrap().clone();
    runtime().block_on(async {
        let engine = world
            .engine_in_memory(&Path::new(MEMORY).join("work"))
            .await;
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        let built = engine.build(Arc::new(plan), &trace, start).await.unwrap();
        assert!(
            built.warnings.iter().any(|said| said.starts_with("1 of")),
            "{:?}",
            built.warnings
        );
    });
    let rows = shikumi_cache::testing::rows(&world.database);
    let row = rows.iter().find(|row| row.path == fetched).unwrap();
    let front = row.front.as_ref().unwrap();
    assert!(
        !front.starts_with(MEMORY),
        "{} is in memory",
        front.display()
    );
}

// what a build downloaded goes into its hand-over's one commit, so it costs no commit of its own. a
// build that fails has no hand-over, and still leaves the next one its downloads.
#[test]
fn a_build_records_its_downloads_in_its_hand_over() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine().await;
        let build = async |plan: Shells| {
            let before = world.database.writes();
            let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
            let built = engine.build(Arc::new(plan), &trace, start).await.map(drop);
            (built, world.database.writes() - before)
        };
        let unit = |name: &str, script: &str| world.shells(&[(name, &[], script)]);
        build(unit("first", "echo first > $out")).await.0.unwrap();
        let (built, without) = build(unit("plain", "echo plain > $out")).await;
        built.unwrap();
        let reads = unit("reads", "{bb} cat {fetched} > $out").fetching("served", "served");
        let (built, with) = build(reads).await;
        built.unwrap();
        assert_eq!(with, without, "a build's downloads were written apart");

        let fails =
            unit("fails", "{bb} cat {fetched} > $out; exit 1").fetching("another", "another");
        let fetched = fails.fetch.as_ref().unwrap().output("out").unwrap().clone();
        assert!(build(fails).await.0.is_err());
        let rows = shikumi_cache::testing::rows(&world.database);
        assert!(
            rows.iter().any(|row| row.path == fetched),
            "a failed build lost what it downloaded"
        );
    });
}

// a fetch's program is shown none of the user's files, such as a `.curlrc` that would change what a
// download gives or where it comes from.
#[test]
fn a_fetch_sees_none_of_the_user_s_files() {
    let world = World::new();
    let settings = world.directory.path().join(".curlrc");
    std::fs::write(&settings, "insecure\n").unwrap();
    let script = format!(
        "if [ -e {} ] || [ -e ~/.curlrc ]; then printf seen; else printf unseen; fi",
        settings.display()
    );
    let plan = world
        .shells(&[("reads", &[], "{bb} cat {fetched} > $out")])
        .fetching_by(&script, "unseen");
    runtime().block_on(async {
        let engine = world.engine().await;
        let (trace, start) = (Arc::new(Trace::start()), shikumi_trace::Chain::start());
        drop(engine.build(Arc::new(plan), &trace, start).await.unwrap());
    });
}

// a fetch that gives other bytes than its hash declares fails the build with its URL and both
// hashes, and leaves nothing for a later build to find.
#[test]
fn a_fetch_with_other_bytes_fails_naming_its_url_and_both_hashes_and_lands_nothing() {
    let world = World::new();
    let plan = world
        .shells(&[("reads", &[], "{bb} cat {fetched} > $out")])
        .fetching("served", "declared");
    let fetched = plan.fetch.as_ref().unwrap().output("out").unwrap().clone();
    runtime().block_on(async {
        let refused = world
            .engine()
            .await
            .build(
                Arc::new(plan),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .expect_err("a fetch with another hash was taken")
            .to_string();
        assert!(refused.contains(SERVED_AT), "{refused}");
        for text in ["served", "declared"] {
            let hash = Sha256::digest(text.as_bytes()).to_sri();
            assert!(refused.contains(&hash), "{refused} doesn't name {hash}");
        }
    });
    assert!(
        !world
            .directory
            .path()
            .join("fetches")
            .join(fetched.base_name())
            .exists()
    );
    assert!(
        !shikumi_cache::testing::rows(&world.database)
            .iter()
            .any(|row| row.path == fetched)
    );
}
