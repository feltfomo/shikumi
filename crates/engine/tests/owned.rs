//! the engine driving the owned sandbox, against a store held in memory that keeps its paths on
//! disk, where a unit binds them as it would a daemon's: the schedule, reuse, early cutoff,
//! cancellation, what the build keeps on disk, and the fallback's report. what a daemon's sandbox
//! gives a derivation, and confirmation, are checked in the conformance VMs.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{StoreName, StorePath};
use shikumi_engine::layout::{ENGINES, JOBSERVER, LOCK, STAGING};
use shikumi_engine::{
    Choice, Config, Engine, EngineError, Executor, Input, Node, Pair, Plan, Unit,
};
use shikumi_state::{Database, Provenance};
use shikumi_testing::{assert_all_gone, running, runtime};
use shikumi_trace::{Line, Outcome, Run, Step, Trace};
use shikumi_transport::{MemoryStore, StoreTransport};

mod common;
#[path = "common/late.rs"]
mod late;
#[path = "common/programs.rs"]
mod programs;
#[path = "common/waited.rs"]
mod waited;

/// a plan of shell units over a world's store: each runs `script` with busybox, where `$out` is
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
    /// the plan's one input, if it has one, which its first unit reads and a script names as
    /// `{source}`.
    inputs: Vec<Input>,
    /// the units whose actions write a file as their output, as written.
    files: BTreeSet<usize>,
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
            files: BTreeSet::new(),
        }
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
                dir.join("lock"),
            )),
        });
        self
    }

    fn source(&self) -> Option<&StorePath> {
        self.inputs.first().map(|input| match input {
            Input::Added { address, .. } => address.path(),
            Input::Fetched(_) => unreachable!("the plan only adds"),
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

    /// the same units, with `metadata` and `codegen` paired: the codegen script writes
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

const RELEASED: &str = "metadata written";

/// the line a test's program prints to say its tool ran; the plan reads it as having run for the
/// last millisecond, which is after the build's trace began.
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
        })
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn inputs(&self) -> &[Input] {
        &self.inputs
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
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script));
        for input in source.into_iter().chain(inputs) {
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

    async fn engine(&self) -> Engine<MemoryStore> {
        self.engine_with(NonZeroUsize::new(4).unwrap(), shikumi_engine::QUEUED)
            .await
    }

    /// an engine working in `work`, a memory filesystem, with the world's work directory on disk
    /// to go on in once it's full, and a room of `queued` bytes.
    async fn engine_in_memory(&self, work: &Path, queued: NonZeroUsize) -> Engine<MemoryStore> {
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace {
                    dir: work.to_owned(),
                    disk: Some(self.work()),
                },
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                queued,
                sessions: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        engine
    }

    async fn engine_with(&self, slots: NonZeroUsize, queued: NonZeroUsize) -> Engine<MemoryStore> {
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(self.work()),
                slots,
                choice: Choice::Edit,
                queued,
                sessions: None,
            },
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

/// every run directory of every engine in the work directory `work`: each build's directory under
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

// the line a program prints to say when its tool ran is the engine's: it goes into the unit's line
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

// the adder records each input it takes as a wake line: a unit's output arriving shows as an
// adder-arrival after the unit started and before the record of the batch it formed. the trace is
// read back through its contract's reader, as any reader of the file would read it.
#[test]
fn the_adder_records_the_output_it_takes_as_a_wake() {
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
        // the unit's output is held until the units are done, so the batch that records it is the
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
            .expect("the adder recorded a's output in a batch held for the build's quiet");
        let arrivals: Vec<u64> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Wake(wake) if wake.source == shikumi_trace::WakeSource::AdderArrival => {
                    Some(wake.at_ns)
                }
                _ => None,
            })
            .collect();
        assert!(
            arrivals.iter().any(|&at| first_of_a <= at && at <= batch),
            "no adder-arrival wake between a's start at {first_of_a} ns and its batch's record at \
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
// of the engine's pool is in the pool while it runs; any other program starts on one the engine
// took for it. the script drains the pool for a second, counts what it got and puts it back.
#[test]
fn a_program_that_takes_its_own_token_starts_without_one() {
    let world = World::new();
    let script = "{bb} timeout 1 {bb} cat /.shikumi-jobserver > tokens; \
                  {bb} cat tokens > /.shikumi-jobserver; {bb} wc -c < tokens > $out";
    let pool = std::thread::available_parallelism().unwrap().get();
    let counted = |built: &shikumi_engine::Built<_>| -> usize {
        std::fs::read_to_string(world.store.dir().display(&built.units[0].output) + "/out")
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

// a build's run directories go aside once its units are done and their outputs are added, and the
// step that sets them aside names that: what released it ends no earlier than the last unit's
// compile, so the step doesn't read as starting as late as the whole run was long.
#[test]
fn setting_the_run_directories_aside_names_the_units_it_waits_for() {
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
        let aside = spans
            .iter()
            .find(|span| span.step() == Step::SetAside)
            .expect("the build set its run directories aside");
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

// an output added to make room while a running unit binds it keeps its run directory until that
// unit lets it go, and the unit's removal of it is a span of the unit's, before its output's add.
// the order is the build's own, not the machine's: the binder holds its lease from before its
// process runs, the large output that makes the room waits on a starter the test lets go only
// once the binder runs, and the binder ends only once that output's add has landed and its run
// directory is gone, which happens only after the adder marked the held output evicted.
#[test]
fn removing_an_evicted_output_its_unit_held_is_a_span_of_that_unit() {
    const MIB: u64 = 1 << 20;
    let world = World::new();
    let id = std::process::id();
    let (binder, starter) = (
        format!("shikumi-evicted-binder-{id}"),
        format!("shikumi-evicted-starter-{id}"),
    );
    let binding = format!(
        "{}{{bb}} cat {{input}} > /dev/null; echo b > $out",
        programs::waiting(&binder)
    );
    let starting = format!("{}echo s > $out", programs::waiting(&starter));
    let big = format!("{{bb}} dd if=/dev/urandom of=$out bs={MIB} count=1 2>/dev/null");
    let plan = Arc::new(world.shells(&[
        ("held", &[], "echo h > $out"),
        ("binder", &[0], &binding),
        ("starter", &[], &starting),
        ("big", &[2], &big),
    ]));
    let work = world.work();
    let store = world.store.shared();
    runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new(2 * MIB as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        let ordering = shikumi_parallel::start_blocking(move || {
            let wait = Duration::from_secs(30);
            assert!(
                shikumi_testing::within(wait, || programs::program(&binder).is_some()
                    && programs::program(&starter).is_some()),
                "the binder and the starter never both ran"
            );
            let received = store.received();
            programs::let_go(&starter);
            // the large output's add has landed, and no run directory holds it: the adder took
            // it away once it marked the outputs it added, the held one among them, evicted.
            let evicted = shikumi_testing::within(wait, || {
                store.received() >= received + MIB && run_bytes(&work) < MIB
            });
            assert!(evicted, "the large output never made room");
            programs::let_go(&binder);
        });
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        ordering.await.unwrap();
        let spans = build_spans(trace);
        let of_binder = |step: Step| {
            spans
                .iter()
                .filter(|span| span.step() == step)
                .filter(|span| span.unit().is_some_and(|unit| unit.as_str() == "binder"))
                .collect::<Vec<_>>()
        };
        let removed = of_binder(Step::Eviction);
        assert_eq!(
            removed.len(),
            1,
            "the binder removed no evicted output: {spans:?}"
        );
        let added = of_binder(Step::OutputAdd);
        assert!(
            added
                .iter()
                .all(|add| add.start_ns() >= removed[0].end_ns()),
            "{removed:?} {added:?}"
        );
    });
}

/// a plan whose `stalled` units each hold their unit-work place until the test lets them go: the
/// engine asks for a run's warm state once it has its place, and the plan answers for theirs only
/// then.
struct Stalling {
    shells: Shells,
    stalled: BTreeSet<usize>,
    /// how many stalled units are holding, and whether they've been let go.
    held: std::sync::Mutex<(usize, bool)>,
    changed: std::sync::Condvar,
}

impl Stalling {
    fn new(shells: Shells, stalled: impl IntoIterator<Item = usize>) -> Self {
        Self {
            shells,
            stalled: stalled.into_iter().collect(),
            held: std::sync::Mutex::default(),
            changed: std::sync::Condvar::new(),
        }
    }

    /// whether every stalled unit is holding its place.
    fn all_holding(&self) -> bool {
        self.held.lock().unwrap().0 == self.stalled.len()
    }

    fn let_go(&self) {
        self.held
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1 = true;
        self.changed.notify_all();
    }
}

impl Plan for Stalling {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.shells.action(unit, inputs)
    }

    fn warm(
        &self,
        unit: usize,
        _: &[StorePath],
        _: &Action,
        _: &std::collections::BTreeMap<String, String>,
        _: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<shikumi_engine::Warm> {
        if self.stalled.contains(&unit) {
            let mut held = self.held.lock().unwrap();
            held.0 += 1;
            let (held, _) = self
                .changed
                .wait_timeout_while(held, Duration::from_secs(90), |held| !held.1)
                .unwrap();
            assert!(held.1, "the test never let its stalled units go");
        }
        None
    }
}

// a unit whose process has exited lets go of its lease on the run directories of its inputs before
// it waits for a unit-work place, so an input added to make room while it ran leaves the disk
// then, not once a place comes free. with two slots, so four places, each held by a unit stalled
// in its setup, the binder's run waits for a place after its process, while the held output it
// leased was added and evicted under it.
#[test]
fn a_unit_waiting_for_its_place_after_its_process_holds_no_evicted_input() {
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;
    let world = World::new();
    let id = std::process::id();
    let (binder, starter) = (
        format!("shikumi-place-binder-{id}"),
        format!("shikumi-place-starter-{id}"),
    );
    let held = format!("{{bb}} dd if=/dev/urandom of=$out bs={KIB} count=512 2>/dev/null");
    let binding = format!(
        "{}{{bb}} cat {{input}} > /dev/null; echo b > $out",
        programs::waiting(&binder)
    );
    let starting = format!("{}echo s > $out", programs::waiting(&starter));
    let big = format!("{{bb}} dd if=/dev/urandom of=$out bs={MIB} count=1 2>/dev/null");
    let stall = "echo t > $out";
    let plan = Arc::new(Stalling::new(
        world.shells(&[
            ("held", &[], &held),
            ("binder", &[0], &binding),
            ("starter", &[], &starting),
            ("big", &[2], &big),
            ("stall0", &[3], stall),
            ("stall1", &[3], stall),
            ("stall2", &[3], stall),
            ("stall3", &[3], stall),
        ]),
        4..8,
    ));
    let work = world.work();
    let store = world.store.shared();
    runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new(2 * MIB as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        let ordering = shikumi_parallel::start_blocking({
            let plan = plan.clone();
            move || {
                let wait = Duration::from_secs(30);
                assert!(
                    shikumi_testing::within(wait, || programs::program(&binder).is_some()
                        && programs::program(&starter).is_some()),
                    "the binder and the starter never both ran"
                );
                let received = store.received();
                programs::let_go(&starter);
                // the large output's add has landed beside the held output's, and only the held
                // output's run directory, which the binder leases, stays.
                let evicted = shikumi_testing::within(wait, || {
                    store.received() >= received + MIB + 512 * KIB && run_bytes(&work) < MIB
                });
                assert!(evicted, "the large output never made room");
                let holding = shikumi_testing::within(wait, || plan.all_holding());
                assert!(holding, "the stalled units never held every place");
                programs::let_go(&binder);
                let gone = shikumi_testing::within(wait, || run_bytes(&work) < 256 * KIB);
                plan.let_go();
                assert!(
                    gone,
                    "the binder kept the evicted input it leased while it waited for a place"
                );
            }
        });
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        ordering.await.unwrap();
    });
}

// an output added to make room that no running unit binds has its run directory removed by the
// adder, a span of the adder's own after the add that made the room. a unit waiting inside its run
// keeps the build's units going until that add has landed and the directory is gone, so the room
// is made while units run, not by the build's last batch.
#[test]
fn the_adder_s_removal_of_an_evicted_output_is_a_span_of_its_own() {
    const MIB: u64 = 1 << 20;
    let world = World::new();
    let waiter = format!("shikumi-evicted-waiter-{}", std::process::id());
    let waiting = format!("{}echo w > $out", programs::waiting(&waiter));
    let big = format!("{{bb}} dd if=/dev/urandom of=$out bs={MIB} count=1 2>/dev/null");
    let plan = Arc::new(world.shells(&[
        ("held", &[], "echo h > $out"),
        ("waiter", &[], &waiting),
        ("big", &[0], &big),
    ]));
    let work = world.work();
    let store = world.store.shared();
    runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new(2 * MIB as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        let ordering = shikumi_parallel::start_blocking(move || {
            let wait = Duration::from_secs(30);
            assert!(
                shikumi_testing::within(wait, || programs::program(&waiter).is_some()),
                "the waiter never ran"
            );
            // the large output's add has landed, and no run directory holds it.
            let evicted =
                shikumi_testing::within(wait, || store.received() >= MIB && run_bytes(&work) < MIB);
            assert!(evicted, "the large output never made room");
            programs::let_go(&waiter);
        });
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        ordering.await.unwrap();
        let spans = build_spans(trace);
        let removed: Vec<&shikumi_trace::Span> = spans
            .iter()
            .filter(|span| span.step() == Step::Eviction)
            .collect();
        assert_eq!(removed.len(), 1, "{spans:?}");
        assert_eq!(removed[0].unit(), None);
        let after_its_add = removed[0].after().any(|span| {
            let add = &spans[span.index()];
            add.step() == Step::OutputAdd && add.unit().is_none()
        });
        assert!(after_its_add, "{removed:?}");
    });
}

// a batch the adder forms to make room is ready when the output that pushed what it holds past
// the mark arrived, and names that output, whichever older outputs it carries. in KiB against a
// mark of 1024, drained to 512: `big`'s arrival takes `held` (700 of 1100) alone, `mid` stays under
// the mark, and `last`'s arrival takes `big` and `mid` (800 of 1100). that batch was ready no
// earlier than `mid` arrived, `big` having arrived and been held before: `mid` and `last` may come
// in one receive while the adder still writes the first batch, and then the batch waits for the
// writer from `mid`'s arrival.
#[test]
fn a_batch_made_to_make_room_names_the_output_that_formed_it() {
    const KIB: u64 = 1 << 10;
    let world = World::new();
    let output =
        |kib: u32| format!("{{bb}} dd if=/dev/urandom of=$out bs={KIB} count={kib} 2>/dev/null");
    let plan = Arc::new(world.shells(&[
        ("held", &[], &output(700)),
        ("big", &[0], &output(400)),
        ("mid", &[1], &output(400)),
        ("last", &[2], &output(300)),
    ]));
    runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new((2 * 1024 * KIB) as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let spans = build_spans(trace);
        // an output reaches the adder after its unit's output-add and the state its reads write.
        let reached = |span: shikumi_trace::SpanId, unit: &str| {
            let span = &spans[span.index()];
            span.unit().is_some_and(|named| named.as_str() == unit)
                && matches!(span.step(), Step::OutputAdd | Step::State)
        };
        let made_room = spans
            .iter()
            .find(|span| {
                span.step() == Step::State
                    && span.unit().is_none()
                    && span.after().any(|after| reached(after, "held"))
            })
            .expect("the adder recorded `held`");
        assert!(
            made_room.after().any(|after| reached(after, "big")),
            "the batch that made room names only what it carries: {made_room:?}"
        );
        let second = spans
            .iter()
            .find(|span| {
                span.step() == Step::State
                    && span.unit().is_none()
                    && span.after().any(|after| reached(after, "big"))
                    && span.after().any(|after| reached(after, "mid"))
                    && span.after().any(|after| reached(after, "last"))
            })
            .expect("`last`'s arrival made room by recording `big` and `mid`");
        let late = adder_late(&spans);
        assert!(late.is_empty(), "an adder batch started late: {late:?}");
        let arrived = spans
            .iter()
            .filter(|span| span.unit().is_some_and(|unit| unit.as_str() == "mid"))
            .filter(|span| matches!(span.step(), Step::OutputAdd | Step::State))
            .map(shikumi_trace::Span::end_ns)
            .max()
            .expect("`mid` reached the adder");
        for release in second.released() {
            if let shikumi_trace::Release::Queued {
                resource: shikumi_trace::Resource::WriteLock,
                asked_ns,
                ..
            } = *release
            {
                assert!(
                    asked_ns >= arrived,
                    "the batch waited for the writer from {asked_ns} ns, before `mid` arrived at \
                     {arrived} ns: {second:?}"
                );
            }
        }
    });
}

/// the adder's record writes, its build-level state spans, that start far enough past their
/// reasons to be the engine's, as [`late::far`] has it.
fn adder_late(spans: &[shikumi_trace::Span]) -> Vec<shikumi_trace::Late> {
    late::far(spans)
        .into_iter()
        .filter(|late| late.step == Step::State && late.unit.is_none())
        .collect()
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

/// the adder's record write that carries `unit`'s output: the build-level state span released by
/// the unit's output-add or the state its reads write.
fn batch_with<'a>(spans: &'a [shikumi_trace::Span], unit: &str) -> &'a shikumi_trace::Span {
    spans
        .iter()
        .find(|span| {
            span.step() == Step::State
                && span.unit().is_none()
                && span.after().any(|after| {
                    let after = &spans[after.index()];
                    after.unit().is_some_and(|named| named.as_str() == unit)
                        && matches!(after.step(), Step::OutputAdd | Step::State)
                })
        })
        .unwrap_or_else(|| panic!("the adder recorded `{unit}`"))
}

/// whether `batch` waits for any span of `unit`'s own.
fn names_unit(spans: &[shikumi_trace::Span], batch: &shikumi_trace::Span, unit: &str) -> bool {
    batch.after().any(|after| {
        spans[after.index()]
            .unit()
            .is_some_and(|named| named.as_str() == unit)
    })
}

// a batch the adder forms because a unit asked for room is released by that ask: it waits for the
// asking unit's chain, so it isn't late however long before the ask the outputs it carries
// arrived. in KiB against a room of 2048, whose high mark is 1024: `held` (900) stays under the
// mark, and `big` (1200), let go well past the scheduling bound after `held`'s output arrived,
// doesn't fit beside it, so its ask takes `held` alone.
#[test]
fn a_batch_made_for_a_room_ask_waits_for_the_ask() {
    const KIB: u64 = 1 << 10;
    let world = World::new();
    let output =
        |kib: u32| format!("{{bb}} dd if=/dev/urandom of=$out bs={KIB} count={kib} 2>/dev/null");
    let waiter = format!("shikumi-room-ask-big-{}", std::process::id());
    let plan = Arc::new(world.shells(&[
        ("held", &[], &output(900)),
        (
            "big",
            &[0],
            &format!("{}{}", programs::waiting(&waiter), output(1200)),
        ),
    ]));
    // `big` runs only once `held` is done, so `held`'s output has gone to the adder by then.
    let letting = std::thread::spawn(move || {
        assert!(
            shikumi_testing::within(Duration::from_secs(60), || programs::program(&waiter)
                .is_some()),
            "`big` never started"
        );
        std::thread::sleep(Duration::from_nanos(4 * shikumi_trace::SCHEDULING_BOUND_NS));
        programs::let_go(&waiter);
    });
    runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(2).unwrap(),
                NonZeroUsize::new((2 * 1024 * KIB) as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let spans = build_spans(trace);
        let late = adder_late(&spans);
        assert!(late.is_empty(), "an adder batch started late: {late:?}");
        let made_room = batch_with(&spans, "held");
        assert!(
            names_unit(&spans, made_room, "big"),
            "the batch `big`'s ask formed doesn't wait for `big`: {made_room:?}"
        );
    });
    letting.join().unwrap();
}

// a batch the adder forms because a unit built as its own derivation needs held outputs in the
// store is released by that need: it waits for the needing unit's chain beside the outputs it
// carries, and isn't late.
#[test]
fn a_batch_made_for_a_derivation_s_need_waits_for_the_need() {
    let world = World::new();
    let plan = Arc::new(
        world
            .shells(&[
                ("held", &[], "echo held > $out"),
                ("file", &[0], "{bb} cat {input} > $out"),
            ])
            .writing_a_file(1),
    );
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let spans = build_spans(trace);
        let needed = batch_with(&spans, "held");
        assert!(
            names_unit(&spans, needed, "file"),
            "the batch `file`'s need formed doesn't wait for `file`: {needed:?}"
        );
        let late = adder_late(&spans);
        assert!(late.is_empty(), "an adder batch started late: {late:?}");
    });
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

// a ran unit's line says each bounded resource it held and when: its build slot over its
// process's run, the token the engine took for its program inside that, the pool's threads its
// action was made on before, by the build's walk or its own task, its place for the work around
// the process twice, once before the slot and once after it, its admission from before the first
// place to its process's exit, so not over the second, and the build's quiet for as long as its
// task ran. a step queued for any of them waited behind these,
// so a critical path can say what that wait was.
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
        within(slot, admitted);
        assert!(
            admitted.end_ns <= after.start_ns,
            "a kept its admission {admitted:?} past its process into its place after it {after:?}"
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
// recorded in its family and added to the store. the trace the build wrote validates against its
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
                world.store.holds(&produced.output),
                "unit {unit}'s output isn't in the store"
            );
        }
        // c's output reads its whole chain, so it holds every unit's line.
        let info = world
            .store
            .query_path_info(&[outputs[2].clone()])
            .await
            .unwrap();
        assert_eq!(info[0].references, BTreeSet::new());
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

// a build with nothing changed runs nothing: the index names every output and one hold finds
// them all still valid.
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

// a collection that lands right after the store answers that an output is valid, with nothing
// rooting it, must not take an output the build then reuses: the answer comes from a hold, so
// the paths it finds stay until the build is dropped.
#[test]
fn an_output_found_valid_survives_a_collection_right_after() {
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
        let outputs = first.outputs();
        drop(first);
        world.store.collect_after_next_query();
        let second = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert!(
            !world.store.holds(&world.store.busybox),
            "the collection never ran"
        );
        assert!(
            second
                .units
                .iter()
                .all(|unit| unit.outcome == Outcome::Reused)
        );
        for output in &outputs {
            assert!(
                world.store.holds(output),
                "{output:?} was reused and then collected"
            );
        }
    });
}

// the dataflow rule: c needs only b, so it runs once b is done while a, unrelated, still runs. a
// never ends here, so a schedule by graph level would never start c: c's run directory appearing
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

/// the bytes of every regular file in the run directories under the work directory `work`.
fn run_bytes(work: &Path) -> u64 {
    let mut bytes = 0;
    let mut walking = engine_entries(work, STAGING);
    while let Some(at) = walking.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&at) else {
            continue;
        };
        if metadata.is_dir() {
            walking.extend(
                std::fs::read_dir(&at)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|entry| entry.path()),
            );
        } else {
            bytes += metadata.len();
        }
    }
    bytes
}

// the outputs a build holds until its compilers are done fit its room: one whose outputs are
// several times the room makes room as it goes, adding its oldest outputs and removing their run
// directories, so it finishes, every output lands, and its run directories never hold more than
// the room, the outputs waiting for it, which the gate on new setups stops at the room's size, and
// an output for each unit past its setup: admission's four per slot, and unit work's two per slot
// finishing.
#[test]
fn a_build_larger_than_its_room_makes_room_and_finishes() {
    const MIB: u64 = 1 << 20;
    let world = World::new();
    let units: Vec<(String, Vec<usize>, String)> = (0..16)
        .map(|i| {
            (
                format!("big{i}"),
                Vec::new(),
                format!("{{bb}} dd if=/dev/urandom of=$out bs={MIB} count=1 2>/dev/null"),
            )
        })
        .collect();
    let units: Vec<(&str, &[usize], &str)> = units
        .iter()
        .map(|(name, inputs, script)| (name.as_str(), inputs.as_slice(), script.as_str()))
        .collect();
    let plan = Arc::new(world.shells(&units));
    let (slots, room) = (2, 2 * MIB);
    let work = world.work();
    let (most, built) = runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(slots).unwrap(),
                NonZeroUsize::new(room as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        let mut most = 0;
        let built = loop {
            tokio::select! {
                built = &mut build => break built,
                () = tokio::time::sleep(Duration::from_millis(20)) => {
                    most = most.max(run_bytes(&work));
                }
            }
        };
        (most, built.expect("a build larger than its room failed"))
    });
    for unit in &built.units {
        assert!(
            world.store.holds(&unit.output),
            "{} never landed",
            unit.output
        );
    }
    let bound = 2 * room + (4 + 2) * slots as u64 * MIB;
    assert!(
        most <= bound,
        "the run directories held {most} bytes, past the {bound} the room, its gate and \
         admission allow"
    );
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
        // a and b end in milliseconds; this is their whole run many times over.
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
// nothing compiling, saves what it had finished: the next build reuses both units that finished,
// and runs the one that was stopped.
#[test]
fn a_build_asked_to_stop_saves_what_it_finished() {
    let world = World::new();
    let marker = format!("shikumi-engine-saved-{}", std::process::id());
    let held = format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER);
    let (ask, asked) = tokio::sync::watch::channel(false);
    let rooting = shikumi_engine::Rooting {
        interrupt: Some(asked),
        ..handing_rooting(&world)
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
        // what it saved waited for its compilers to stop, which its trace says: no step starts
        // later than its reasons allow by more than any scheduling noise, the saving included.
        assert_eq!(late::far(&trace.finish().unwrap().spans), Vec::new());
        let next = Arc::new(finished_two(&world, "echo c > $out"));
        let built = engine
            .build_rooted(
                next,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &handing_rooting(&world),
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

// a build dropped without being asked to stop, as a second Ctrl-C drops one, saves nothing: no
// record of an output the store doesn't have is left, and the next build runs every unit again.
#[test]
fn a_build_dropped_without_asking_saves_nothing_and_leaves_no_record_without_its_output() {
    let world = World::new();
    let marker = format!("shikumi-engine-unsaved-{}", std::process::id());
    let held = format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER);
    let rooting = handing_rooting(&world);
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

/// how many units of a build that was dropped before it finished started a process, by its trace.
fn processes_started(trace: &Trace) -> usize {
    trace.failed();
    let finished = trace.finish().unwrap();
    finished
        .spans
        .iter()
        .filter(|span| span.step() == Step::ProcessStart)
        .filter_map(|span| span.unit().map(|unit| unit.as_str().to_owned()))
        .collect::<BTreeSet<_>>()
        .len()
}

// a build slot is the process's alone: a unit waiting for the build's room for its output, after
// its process has exited, holds none. with one slot and room for one output whose add never
// answers, the second unit waits for room, and the third still gets the slot and runs.
#[test]
fn a_unit_waiting_for_its_output_s_room_holds_no_build_slot() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[], "echo b > $out"),
        ("c", &[], "echo c > $out"),
    ]));
    let _unheard = world.store.unheard_add();
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::MIN, NonZeroUsize::MIN)
            .await;
        let build = engine.build(plan, &trace, shikumi_trace::Chain::start());
        let ended = tokio::time::timeout(Duration::from_secs(5), build).await;
        assert!(
            ended.is_err(),
            "the build finished with its first add unanswered"
        );
    });
    let started = processes_started(&trace);
    assert_eq!(
        started, 3,
        "a unit waiting for room kept the only build slot, so {started} of 3 units ran"
    );
}

/// a plan whose runs say when they've been keyed, which is the last thing the engine asks of the
/// plan before it admits a run that missed, when they've taken their unit-work place, which is
/// when it asks for their warm state, and when they've reached their output's queue, which is
/// when it asks what they read: a run placed and queued is running nothing.
struct Placed {
    shells: Shells,
    keyed: std::sync::Mutex<BTreeSet<usize>>,
    placed: std::sync::Mutex<BTreeSet<usize>>,
    queued: std::sync::Mutex<BTreeSet<usize>>,
}

impl Placed {
    fn new(shells: Shells) -> Self {
        Self {
            shells,
            keyed: std::sync::Mutex::default(),
            placed: std::sync::Mutex::default(),
            queued: std::sync::Mutex::default(),
        }
    }

    /// whether at least `placed` runs have taken a place, and every one that has is at its
    /// output's queue.
    fn settled(&self, placed: usize) -> bool {
        let (taken, queued) = (self.placed.lock().unwrap(), self.queued.lock().unwrap());
        taken.len() >= placed && taken.is_subset(&queued)
    }

    /// whether each of `units` has reached its output's queue.
    fn has_queued(&self, units: &[usize]) -> bool {
        let queued = self.queued.lock().unwrap();
        units.iter().all(|unit| queued.contains(unit))
    }

    /// whether every unit has been keyed.
    fn all_keyed(&self) -> bool {
        self.keyed.lock().unwrap().len() == self.shells.units().len()
    }
}

impl Plan for Placed {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn inputs(&self) -> &[Input] {
        self.shells.inputs()
    }

    fn pairs(&self) -> &[Pair] {
        self.shells.pairs()
    }

    fn node(&self, unit: usize, inputs: &[StorePath]) -> Result<Option<Node>, String> {
        Plan::node(&self.shells, unit, inputs)
    }

    fn tool_ran(&self, line: &str) -> Option<shikumi_engine::ToolRun> {
        self.shells.tool_ran(line)
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.shells.action(unit, inputs)
    }

    fn warm(
        &self,
        unit: usize,
        _: &[StorePath],
        _: &Action,
        _: &std::collections::BTreeMap<String, String>,
        _: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<shikumi_engine::Warm> {
        self.placed.lock().unwrap().insert(unit);
        None
    }

    fn source_reads_key(
        &self,
        unit: usize,
        _: &[StorePath],
        _: &Action,
    ) -> Option<shikumi_derivation::Sha256> {
        self.keyed.lock().unwrap().insert(unit);
        Some(shikumi_derivation::Sha256::digest(&unit.to_le_bytes()))
    }

    fn source_reads_of(
        &self,
        unit: usize,
        _: &Action,
        _: &Path,
        _: &BTreeSet<StorePath>,
    ) -> Option<String> {
        self.queued.lock().unwrap().insert(unit);
        Some(String::new())
    }
}

/// the room the tests of outputs waiting for it give a build: under one output of
/// [`ROOM_FILLING`]'s, so that output fills it alone.
const ROOM: NonZeroUsize = NonZeroUsize::new(4096).unwrap();

/// a script whose output is over 100 KB, more than [`ROOM`].
const ROOM_FILLING: &str = "{bb} seq 1 20000 > $out";

/// shells of [`ROOM_FILLING`]'s unit, then `units`, each after it: it has the room before they
/// run, and fills it, rather than parking itself behind one of theirs.
fn after_room_filling(world: &World, units: &[(String, String)]) -> Shells {
    let mut all: Vec<(&str, &[usize], &str)> = vec![("a", &[], ROOM_FILLING)];
    all.extend(
        units
            .iter()
            .map(|(name, script)| (name.as_str(), &[0][..], script.as_str())),
    );
    world.shells(&all)
}

/// `count` units named `u0` on, each running `script` with its number in place of `{n}`.
fn numbered(count: usize, script: &str) -> Vec<(String, String)> {
    (0..count)
        .map(|n| (format!("u{n}"), script.replace("{n}", &n.to_string())))
        .collect()
}

/// builds `plan` with one slot and [`ROOM`], its first add held until at least `placed` runs have
/// taken a place and every one that has is at its output's queue, then lets the add go and returns
/// the finished build's trace. what the bounds allow is read from that trace afterwards, so no
/// count depends on how fast the machine got there.
fn built_with_an_add_held(world: &World, plan: Arc<Placed>, placed: usize) -> Vec<Line> {
    let what = format!("fewer than {placed} runs took a place while the add was held");
    built_with_an_add_held_until(world, plan, |plan| plan.settled(placed), &what)
}

/// builds `plan` as [`built_with_an_add_held`] does, its first add held until `settled` holds of
/// it, failing with `what` if it doesn't.
fn built_with_an_add_held_until(
    world: &World,
    plan: Arc<Placed>,
    settled: impl Fn(&Placed) -> bool,
    what: &str,
) -> Vec<Line> {
    let adding = world.store.pause(shikumi_transport::Operation::AddSources);
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN, ROOM).await;
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        let deadline = held_add_deadline();
        settle(build.as_mut(), deadline, || settled(&plan), what).await;
        adding.release.notify_one();
        finished_by(deadline, build).await.unwrap();
    });
    lines(trace)
}

/// when a test that holds an add fails if its builds haven't settled, or haven't finished once
/// the add goes: inside nextest's own deadline, so the failure says which.
fn held_add_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_secs(90)
}

/// runs `build` until `settled` holds, failing with `what` if it doesn't by `deadline`, or if the
/// build finishes first, which it can't while an add it waits on is held.
async fn settle<F: std::future::Future>(
    mut build: std::pin::Pin<&mut F>,
    deadline: tokio::time::Instant,
    settled: impl Fn() -> bool,
    what: &str,
) {
    while !settled() {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::select! {
            _ = build.as_mut() => panic!("the build finished while an add it waits on was held"),
            () = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }
}

/// what `build` gives, failing if it's still running at `deadline`.
async fn finished_by<F: std::future::Future>(
    deadline: tokio::time::Instant,
    build: F,
) -> F::Output {
    tokio::time::timeout_at(deadline, build)
        .await
        .expect("a build was still running at its deadline after the held add went")
}

/// each unit's holds of `resource`, by unit.
fn holds_of(
    lines: &[Line],
    resource: shikumi_trace::Resource,
) -> Vec<(String, shikumi_trace::Hold)> {
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some(unit),
            _ => None,
        })
        .flat_map(|unit| {
            unit.holds
                .iter()
                .filter(move |hold| hold.resource == resource)
                .map(move |hold| (unit.unit.as_str().to_owned(), *hold))
        })
        .collect()
}

/// the most of `spans` that overlap at any one instant, each from its start to its end.
fn most_at_once(spans: impl IntoIterator<Item = (u64, u64)>) -> usize {
    let mut edges: Vec<(u64, bool)> = spans
        .into_iter()
        .flat_map(|(start, end)| [(start, true), (end, false)])
        .collect();
    // an end before a start at one instant, so spans that only touch don't count as overlapping.
    edges.sort_by_key(|&(at, starts)| (at, starts));
    let (mut now, mut most) = (0usize, 0usize);
    for (_, starts) in edges {
        if starts {
            now += 1;
            most = most.max(now);
        } else {
            now -= 1;
        }
    }
    most
}

/// each output's wait for room, by its unit: its `output-wait` span's start and end.
fn parked(lines: &[Line]) -> Vec<(String, u64, u64)> {
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) if span.step() == Step::OutputWait => Some((
                span.unit()?.as_str().to_owned(),
                span.start_ns(),
                span.end_ns(),
            )),
            _ => None,
        })
        .collect()
}

/// that every unit held its place for unit work at most twice, once before its process and once
/// after it, and never across its own build slot: a place granted and given straight back would
/// show as a third.
fn places_around_each_process(lines: &[Line]) {
    let mut places = std::collections::BTreeMap::<String, Vec<shikumi_trace::Hold>>::new();
    for (unit, hold) in holds_of(lines, shikumi_trace::Resource::UnitWork) {
        places.entry(unit).or_default().push(hold);
    }
    let thrice: Vec<_> = places.iter().filter(|(_, held)| held.len() > 2).collect();
    assert!(
        thrice.is_empty(),
        "units that took a unit-work place more than twice: {thrice:?}"
    );
    for (unit, slot) in holds_of(lines, shikumi_trace::Resource::BuildSlot) {
        let across: Vec<_> = places
            .get(&unit)
            .into_iter()
            .flatten()
            .filter(|place| place.start_ns < slot.end_ns && slot.start_ns < place.end_ns)
            .collect();
        assert!(
            across.is_empty(),
            "{unit} held a unit-work place across its build slot {slot:?}: {across:?}"
        );
    }
}

// a unit whose output waits for the build's room gives its unit-work place back. with one slot,
// so two places, and a room the first output fills while that output's add is held, the next
// three units' outputs all wait for room at once, none holding a place: holding them, the third
// couldn't have run.
#[test]
fn a_unit_waiting_for_its_output_s_room_holds_no_unit_work_place() {
    let world = World::new();
    let plan = Arc::new(Placed::new(after_room_filling(
        &world,
        &numbered(3, "echo {n} > $out"),
    )));
    let lines = built_with_an_add_held(&world, plan, 4);
    let waiting = parked(&lines);
    assert_eq!(
        most_at_once(waiting.iter().map(|(_, from, to)| (*from, *to))),
        3,
        "outputs waiting for room without a unit-work place at once: {waiting:?}"
    );
    places_around_each_process(&lines);
}

// an output waiting for the build's room is a span of its own unit's, over the wait, so a unit
// whose output waits on the adder can be told apart from a unit doing nothing. the three outputs
// the held add makes wait for room each have one, starting as their unit's last place went: no
// later than that, and with nothing else of the unit's starting between the two. their unit's
// admission went before it, as its process exited.
#[test]
fn an_output_waiting_for_room_is_a_span_of_its_unit_s() {
    let world = World::new();
    let plan = Arc::new(Placed::new(after_room_filling(
        &world,
        &numbered(3, "echo {n} > $out"),
    )));
    let lines = built_with_an_add_held(&world, plan, 4);
    let waiting = parked(&lines);
    assert_eq!(
        waiting.len(),
        3,
        "outputs that waited for room: {waiting:?}"
    );
    let (places, admitted) = (
        holds_of(&lines, shikumi_trace::Resource::UnitWork),
        holds_of(&lines, shikumi_trace::Resource::Admission),
    );
    // every start of each unit's spans and holds, to find what began between its place and wait.
    let starts = |unit: &str| -> Vec<u64> {
        let holds = lines.iter().filter_map(|line| match line {
            Line::Unit(line) if line.unit.as_str() == unit => Some(&line.holds),
            _ => None,
        });
        let spans = lines.iter().filter_map(|line| match line {
            Line::Span(span) if span.unit().is_some_and(|of| of.as_str() == unit) => {
                Some(span.start_ns())
            }
            _ => None,
        });
        holds
            .flatten()
            .map(|hold| hold.start_ns)
            .chain(spans)
            .collect()
    };
    let last_of = |holds: &[(String, shikumi_trace::Hold)], unit: &str| {
        holds
            .iter()
            .filter(|(name, _)| name == unit)
            .map(|(_, hold)| hold.end_ns)
            .max()
            .unwrap_or_else(|| panic!("{unit} held nothing of {holds:?}"))
    };
    for (unit, from, _) in &waiting {
        assert_eq!(
            spans(&lines, Step::OutputWait, unit).len(),
            1,
            "{unit} waited for room more than once"
        );
        let place = last_of(&places, unit);
        assert!(
            place <= *from,
            "{unit}'s wait span starts at {from}, before its place went at {place}"
        );
        let between: Vec<u64> = starts(unit)
            .into_iter()
            .filter(|start| place < *start && start < from)
            .collect();
        assert!(
            between.is_empty(),
            "{unit} started work at {between:?}, between its place going at {place} and its wait \
             for room from {from}"
        );
        let admission = last_of(&admitted, unit);
        assert!(
            admission <= *from,
            "{unit} kept its admission to {admission}, into its wait for room from {from}"
        );
    }
}

// the adder makes room once what it holds passes half the room, before any unit has to wait: with
// a room of 4096 bytes, two outputs of about 1.4 KB each fit in it, so no unit asks for room, but
// together they're past its mark of 2048, so an add starts while a third unit still runs. the third
// never ends, so nothing but the mark could start an add before the build is dropped.
#[test]
fn the_adder_makes_room_from_the_mark_before_a_unit_waits() {
    let world = World::new();
    let marker = format!("shikumi-engine-mark-{}", std::process::id());
    let plan = Arc::new(world.shells(&[
        ("a", &[], "{bb} seq 1 300 > $out"),
        ("b", &[], "{bb} seq 2 301 > $out"),
        (
            "z",
            &[],
            &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
        ),
    ]));
    let adding = world.store.pause(shikumi_transport::Operation::AddSources);
    let trace = Arc::new(Trace::start());
    let early = runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::new(2).unwrap(), ROOM).await;
        let build = engine.build(plan, &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        let entered = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::select! {
                () = adding.entered.notified() => true,
                _ = build.as_mut() => false,
            }
        })
        .await;
        adding.release.notify_one();
        entered
    });
    assert_all_gone(&marker);
    assert_eq!(
        early,
        Ok(true),
        "no add started while a unit still ran, though what the adder held passed half the room"
    );
}

// once what the adder holds passes the mark it drains to half the mark, so the batch carries
// several outputs: with a room of 4096 bytes, `a` and `b`, about 1.4 KB each, pass the mark of
// 2048 together, and draining to 1024 adds both in one batch, where bringing what's held just back
// under the mark would add one. `w` waits inside its run until both have landed, so the room is
// made while units run.
#[test]
fn making_room_drains_to_half_the_mark() {
    let world = World::new();
    let waiter = format!("shikumi-engine-drain-{}", std::process::id());
    let waiting = format!("{}echo w > $out", programs::waiting(&waiter));
    let plan = Arc::new(world.shells(&[
        ("a", &[], "{bb} seq 1 300 > $out"),
        ("b", &[], "{bb} seq 2 301 > $out"),
        ("w", &[], &waiting),
    ]));
    let store = world.store.shared();
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::new(3).unwrap(), ROOM).await;
        let trace = Arc::new(Trace::start());
        let ordering = shikumi_parallel::start_blocking(move || {
            let wait = Duration::from_secs(10);
            assert!(
                shikumi_testing::within(wait, || programs::program(&waiter).is_some()),
                "the waiter never ran"
            );
            // both outputs' NARs, while `w` still runs: one is about 1.4 KB.
            let both = shikumi_testing::within(wait, || store.received() >= 2200);
            programs::let_go(&waiter);
            both
        });
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert!(
            ordering.await.unwrap(),
            "the room made while a unit ran added one output, not both"
        );
    });
}

// a unit gives its admission back as its process exits, not once its output has room, so outputs
// waiting on a slow add keep no ready unit from starting. with one slot, so four admissions, and
// the room-filling output's add held, the first four units' outputs wait for room, small enough
// that the gate on new setups stays open, and the fifth and sixth units are still admitted, set
// up, run and reach their output's queue before the add goes. kept to the room's grant, the four
// waiting outputs' admissions would leave none for the fifth. admission still bounds the units
// started and not past their process at four, and the places at two.
#[test]
fn outputs_waiting_on_a_held_add_keep_no_ready_unit_from_its_admission() {
    let world = World::new();
    let plan = Arc::new(Placed::new(after_room_filling(
        &world,
        &numbered(6, "echo {n} > $out"),
    )));
    let lines = built_with_an_add_held(&world, plan, 1 + 6);
    let waiting = parked(&lines);
    assert!(
        most_at_once(waiting.iter().map(|(_, from, to)| (*from, *to))) >= 5,
        "fewer than five outputs waited for room at once, so a ready unit waited behind them: \
         {waiting:?}"
    );
    let admitted = holds_of(&lines, shikumi_trace::Resource::Admission);
    assert!(
        most_at_once(
            admitted
                .iter()
                .map(|(_, hold)| (hold.start_ns, hold.end_ns))
        ) <= 4,
        "admitted at once past four per slot: {admitted:?}"
    );
    let places = holds_of(&lines, shikumi_trace::Resource::UnitWork);
    assert!(most_at_once(places.iter().map(|(_, hold)| (hold.start_ns, hold.end_ns))) <= 2);
    places_around_each_process(&lines);
}

// the outputs waiting for the build's room bound new work by their bytes: a unit's place for its
// setup goes to it only while they're under the room's size, so they're at most that size and an
// output for each unit already past its setup, admission's four per slot and unit work's two
// places per slot, which a unit whose process has exited takes ahead of any setup. each output
// here is a 3,494-byte file in a NAR's few hundred bytes of framing, so with a 4,096-byte room no
// unit's setup starts while two wait, and of eight units, all ready while the room-filling
// output's add is held, at most the one under the room's size and six more ever wait at once.
#[test]
fn no_unit_s_setup_starts_while_the_outputs_waiting_pass_the_room_s_size() {
    let world = World::new();
    let plan = Arc::new(Placed::new(after_room_filling(
        &world,
        &numbered(8, "{bb} seq 1 900 > $out; echo {n} >> $out"),
    )));
    let lines = built_with_an_add_held(&world, plan, 1 + 2);
    let waiting = parked(&lines);
    let bound = shikumi_trace::SCHEDULING_BOUND_NS;
    let mut setups = std::collections::BTreeMap::<String, u64>::new();
    for (unit, place) in holds_of(&lines, shikumi_trace::Resource::UnitWork) {
        let first = setups.entry(unit).or_insert(u64::MAX);
        *first = (*first).min(place.start_ns);
    }
    for (unit, start) in &setups {
        let at: Vec<_> = waiting
            .iter()
            .filter(|(_, from, to)| from + bound < *start && start + bound < *to)
            .collect();
        assert!(
            at.len() <= 1,
            "{unit}'s setup started while {} outputs waited for room: {at:?}",
            at.len()
        );
    }
    let most = most_at_once(waiting.iter().map(|(_, from, to)| (*from, *to)));
    assert!(
        most <= 1 + 4 + 2,
        "{most} outputs waited for room at once, past one under the room's size and one for each \
         of four admissions and two places: {waiting:?}"
    );
    places_around_each_process(&lines);
}

/// the units of the fused pair numbered `n`, `meta{n}` then `code{n}`.
fn fused(n: usize) -> [(String, String); 2] {
    [
        (
            format!("meta{n}"),
            "{bb} mkdir $out; echo interface > $out/lib.rmeta".to_owned(),
        ),
        (
            format!("code{n}"),
            format!(
                "{{bb}} mkdir $out; echo interface > $out/lib.rmeta; echo '{RELEASED}'; echo code{n} > $out/lib.rlib"
            ),
        ),
    ]
}

/// that each of the first `pairs` fused pairs was admitted for both its outputs in one grant, and
/// that the metadata unit's admission is on the codegen unit's line from that grant until it's
/// handed over, then on the metadata unit's own: the codegen unit holds two admissions from its
/// grant, one of them ending where the metadata unit's begins.
fn admitted_together(lines: &[Line], pairs: usize) {
    let admitted = holds_of(lines, shikumi_trace::Resource::Admission);
    let of = |unit: &str| -> Vec<shikumi_trace::Hold> {
        admitted
            .iter()
            .filter(|(name, _)| name == unit)
            .map(|(_, hold)| *hold)
            .collect()
    };
    for n in 0..pairs {
        let (metadata, codegen) = (of(&format!("meta{n}")), of(&format!("code{n}")));
        let granted = codegen
            .iter()
            .map(|hold| hold.start_ns)
            .min()
            .unwrap_or_else(|| panic!("code{n} holds no admission: {admitted:?}"));
        let handed = metadata
            .iter()
            .map(|hold| hold.start_ns)
            .min()
            .unwrap_or_else(|| panic!("meta{n} holds no admission: {admitted:?}"));
        assert!(
            codegen
                .iter()
                .any(|hold| hold.start_ns == granted && hold.end_ns == handed),
            "pair {n}'s metadata admission wasn't on its codegen unit's line from their one grant \
             until it was handed over: {admitted:?}"
        );
        assert_eq!(
            codegen
                .iter()
                .filter(|hold| hold.start_ns == granted)
                .count(),
            2,
            "pair {n} wasn't admitted for both its outputs in one grant: {admitted:?}"
        );
    }
}

// a node's output and a fused pair's metadata output wait for room as a run's does, and neither
// holds an admission while it waits: each is admitted for its own work, a node until it's written
// and a metadata unit until its output is named and addressed. with the first add held, all four
// wait for room, each after its admission went, and the units admitted at once, nodes and both
// halves of each pair included, stay at four per slot. a codegen unit takes its pair's two
// admissions in one grant before its place.
#[test]
fn nodes_and_fused_pairs_give_their_admission_back_before_they_wait_for_room() {
    let world = World::new();
    let mut units: Vec<(String, String)> = fused(0).into_iter().chain(fused(1)).collect();
    units.extend([
        ("node0".to_owned(), String::new()),
        ("node1".to_owned(), String::new()),
    ]);
    let shells = after_room_filling(&world, &units)
        .paired(1, 2)
        .paired(3, 4)
        .node(5)
        .node(6);
    // both metadata units, 1 and 3, reach their output's queue before the add goes, so both wait
    // for room. a node's wait isn't awaited, since nothing it calls on the plan says it's queued:
    // one that waited is held to the same order.
    let what = "the pairs didn't both run and queue their metadata outputs while the add was held";
    let settled = |plan: &Placed| plan.settled(1 + 2) && plan.has_queued(&[1, 3]);
    let lines = built_with_an_add_held_until(&world, Arc::new(Placed::new(shells)), settled, what);
    let admitted = holds_of(&lines, shikumi_trace::Resource::Admission);
    let waiting = parked(&lines);
    for unit in ["meta0", "meta1", "node0", "node1"] {
        let gone = admitted
            .iter()
            .filter(|(name, _)| name == unit)
            .map(|(_, hold)| hold.end_ns)
            .max()
            .unwrap_or_else(|| panic!("{unit} was never admitted: {admitted:?}"));
        let wait = waiting.iter().find(|(name, _, _)| name == unit);
        assert!(
            wait.is_some() || unit.starts_with("node"),
            "{unit}'s output never waited for room: {waiting:?}"
        );
        if let Some((_, from, _)) = wait {
            assert!(
                gone <= *from,
                "{unit} kept its admission to {gone}, into its wait for room from {from}"
            );
        }
    }
    assert!(
        most_at_once(
            admitted
                .iter()
                .map(|(_, hold)| (hold.start_ns, hold.end_ns))
        ) <= 4,
        "admitted at once past four per slot: {admitted:?}"
    );
    admitted_together(&lines, 2);
    places_around_each_process(&lines);
}

// a fused pair is admitted for both its units in one grant. one slot, so four admissions: a first
// build's room-filling output's add is held, two of its outputs wait for room past the room's size,
// so its gate holds back every setup, and four of its other units take the four admissions and
// keep them at that gate, while a second build's four pairs wait to be admitted. once the add
// lands, the first build's units run and give their admissions back one by one; pairs admitted a
// unit at a time would each take one of the four and wait for a second nobody gives back.
#[test]
fn fused_pairs_waiting_at_once_are_each_admitted_for_both_outputs_together() {
    let world = World::new();
    let first = Arc::new(Placed::new(after_room_filling(
        &world,
        &numbered(12, "{bb} seq 1 900 > $out; echo {n} >> $out"),
    )));
    let units: Vec<(String, String)> = (0..4).flat_map(fused).collect();
    let leaves: Vec<(&str, &[usize], &str)> = units
        .iter()
        .map(|(name, script)| (name.as_str(), &[][..], script.as_str()))
        .collect();
    let second = Arc::new(Placed::new(
        (0..4).fold(world.shells(&leaves), |shells, n| {
            shells.paired(2 * n, 2 * n + 1)
        }),
    ));
    let adding = world.store.pause(shikumi_transport::Operation::AddSources);
    let (one, two) = (Arc::new(Trace::start()), Arc::new(Trace::start()));
    runtime().block_on(async {
        let engine = world.engine_with(NonZeroUsize::MIN, ROOM).await;
        let deadline = held_add_deadline();
        let first_build = engine.build(first.clone(), &one, shikumi_trace::Chain::start());
        tokio::pin!(first_build);
        let what = "the first build's outputs never waited for room past the room's size";
        settle(
            first_build.as_mut(),
            deadline,
            || first.settled(1 + 2),
            what,
        )
        .await;
        let second_build = engine.build(second.clone(), &two, shikumi_trace::Chain::start());
        tokio::pin!(second_build);
        let what = "the second build's pairs didn't all reach their admission";
        settle(second_build.as_mut(), deadline, || second.all_keyed(), what).await;
        adding.release.notify_one();
        let (first_built, second_built) =
            finished_by(deadline, async { tokio::join!(first_build, second_build) }).await;
        first_built.unwrap();
        second_built.unwrap();
    });
    let lines = lines(two);
    admitted_together(&lines, 4);
    places_around_each_process(&lines);
}

/// a plan whose unit 0's warm state, which the engine asks for before its process runs, waits
/// until a process carrying `marker` runs, and says whether one did.
struct SeedsWhile {
    shells: Shells,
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

// a build slot is the process's alone: a unit working out its warm state, before its process,
// holds none. with one slot, x waits in its warm hook until y's process runs, which it can only
// while x holds no slot.
#[test]
fn a_unit_preparing_its_run_holds_no_build_slot() {
    let world = World::new();
    let marker = format!("shikumi-engine-preparing-{}", std::process::id());
    let plan = Arc::new(SeedsWhile {
        shells: world.shells(&[
            ("x", &[], "echo x > $out"),
            (
                "y",
                &[],
                &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
            ),
        ]),
        marker: marker.clone(),
        seen: std::sync::Mutex::new(None),
    });
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::MIN, shikumi_engine::QUEUED)
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        // y never ends, so the build doesn't either; it's dropped once x has had its answer.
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
/// unit holds its place for unit work, before its sandbox's setup. unit 1 then waits there, holding
/// its place, until the test lets it go, so it can't take the build slot before unit 0, the
/// costliest and so first in every queue.
struct Warmed {
    shells: Shells,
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
        let cost = if unit == 0 { 100 } else { 1 };
        std::num::NonZeroU32::new(cost).expect("neither cost is zero")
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
        if unit == 1 {
            shikumi_testing::within(Duration::from_secs(10), || {
                self.go.load(std::sync::atomic::Ordering::SeqCst)
            });
        }
        None
    }
}

// a unit's place for unit work covers its setup and its output, not its wait for a build slot or
// its process: with one slot, and so places for two units' work, a takes the slot and never ends,
// b is let go once a's process runs and waits for the slot, and c still sets up. a unit that kept
// its place through its run, as a would, and through its wait for the slot, as b would, left c
// none until a ended. whichever two units take the first places, c sets up once a has its slot.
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
            ("b", &[], "echo b > $out"),
            ("c", &[], "echo c > $out"),
        ]),
        go: std::sync::atomic::AtomicBool::new(false),
        warmed: std::sync::Mutex::new(BTreeSet::new()),
    });
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::MIN, shikumi_engine::QUEUED)
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        // a never ends, so the build doesn't either; it's dropped once every unit has set up.
        let all_set_up = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                let runs = !running(&marker).is_empty();
                if runs {
                    plan.go.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if runs && plan.warmed.lock().unwrap().len() == 3 {
                    break;
                }
            }
        })
        .await;
        assert!(!running(&marker).is_empty(), "a ended before the check");
        assert!(
            all_set_up.is_ok(),
            "only {:?} of the three units set up while a ran: a unit waiting for the slot or \
             running kept its place for unit work",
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
// asked first: with one slot, three ready leaves ask at once and the head of a chain three units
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
        let engine = world
            .engine_with(NonZeroUsize::MIN, shikumi_engine::QUEUED)
            .await;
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

// no run directory goes while its build runs, so no removal is beside a unit's compile: with a
// and b done and c running, all three run directories are still there. here c never ends, so the
// build can't have reached the end that sets them aside.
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
// share one address. a run that stages it while the first's directory is kept has its own removed
// at once, and its output, and the add of it, are the first run's directory's; one that stages it
// once the store has it adds nothing, since the store already holds it. either way the bytes are
// sent once, and c reads them from wherever they are when it starts.
#[test]
fn two_units_with_the_same_output_send_it_to_the_store_once() {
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
        // a unit's `sent` is its address's, so a and b both name the one add.
        assert_eq!(
            [a.sent, b.sent, c.sent],
            [same.len() as u64, same.len() as u64, read.len() as u64]
        );
        assert_eq!(
            world.store.received(),
            (same.len() + read.len()) as u64,
            "the shared output was sent more than once"
        );
        for (output, expected) in [(&a.output, &same), (&c.output, &read)] {
            let info = world.store.query_path_info(std::slice::from_ref(output));
            let info = info.await.unwrap().remove(0);
            let mut bytes = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut world.store.read_nar(&info), &mut bytes)
                .await
                .unwrap();
            assert_eq!(&bytes, expected);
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

// a pair both of whose units have to run is one process: the metadata unit's output is the file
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

// a pair's line is the run's: the release it carries is when the slot read it, which is before
// the slot saw the program end. here the runtime's one thread is held while the program says its
// line and exits: the program waits for a signal the test sends only once it holds the thread, and
// the hold lasts until the program is gone, so the line, the end of its output and its exit are
// all there when the engine looks. timing the release by when the engine got to it put it after
// the compile it names, and the build's trace no longer read.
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

// the pair's process takes one slot, its codegen unit's, from the moment the pair starts until
// the process exits: with one slot, the pair still runs, and the reader of its metadata waits for
// the slot until the process has ended.
#[test]
fn a_fused_pair_holds_one_slot_from_its_start_to_its_process_s_exit() {
    let world = World::new();
    let plan = Arc::new(pair_plan(&world, "{bb} sleep 1"));
    let lines = runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::new(1).unwrap(), shikumi_engine::QUEUED)
            .await;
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
// back: the same one-slot engine builds again.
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
            .engine_with(NonZeroUsize::new(1).unwrap(), shikumi_engine::QUEUED)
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
        // it do; it needs the one slot, which the fused process held.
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
// unit gives now: the unit runs, and its new output, asserted, takes the entry's place, where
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
        // a derivation built the same bytes, so the record moved to built; then they're collected.
        let found = lost.clone();
        let mut record = world
            .database
            .read_blocking(move |read| read.outputs(std::slice::from_ref(&found)))
            .await
            .unwrap()
            .remove(&lost)
            .unwrap();
        record.facts.provenance = Provenance::Built;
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

/// the descriptors this process holds of a filesystem no mount in its own namespace shows: a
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
// it made unwritable included: it's memory, and an engine that runs for weeks would otherwise keep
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
// went that way and why; the units around it still run in the sandbox.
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
        let dir = world.store.dir();
        let file = std::fs::read_to_string(dir.display(&built.units[1].output)).unwrap();
        let read = std::fs::read_to_string(dir.display(&built.units[2].output) + "/out").unwrap();
        assert_eq!(read, format!("{file}c\n"));
    });
}

/// what [`unmountable_view`] does when the test below runs it in a process of its own.
const UNMOUNTABLE: &str = "SHIKUMI_ENGINE_UNMOUNTABLE_VIEW";

// a view that can't mount makes the owned sandbox unavailable, as any step of its setup does: the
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

/// an engine made once the view's mount is refused, and a build on it: prints the fallback's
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
            Config {
                dir: world.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(world.work()),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                queued: shikumi_engine::QUEUED,
                sessions: None,
            },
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

// a build killed outright leaves its engine's directory behind: its run directories and its
// jobserver. the next engine on the work directory removes those of every engine
// that has ended, the read-only directories a program made among them included, one whose pid
// the kernel has since given this engine among them, and leaves a running engine's alone, whose
// lock it can't take, and one whose lock something else removed.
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
// `chmod -R a-w $out` does, which a daemon's builder may: the output is moved out of the slot's
// view and read whatever the program left, and a unit that reads it sees it as a daemon's would.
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

// a fused pair's codegen program can make the file it releases a link to a host file; what the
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
        let info = world
            .store
            .query_path_info(std::slice::from_ref(&built.units[1].output));
        let info = info.await.unwrap().remove(0);
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut world.store.read_nar(&info), &mut bytes)
            .await
            .unwrap();
        bytes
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
// beside what its build set aside for a remover: an engine runs once per command, and the work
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
    // the build set its run directories aside for a remover; the rest goes with the engine, off
    // the runtime's workers.
    assert!(shikumi_engine::has_set_aside(&work));
    shikumi_engine::remove_set_aside(&work).unwrap();
    let gone = shikumi_testing::within(Duration::from_secs(5), || left().is_empty());
    assert!(gone, "an engine that ended cleanly left {:?}", left());
    drop(runtime);
}

// two engines can share a work directory with the same pid, from two PID namespaces or as two
// engines in one process: each builds with entries of its own.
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
// action names only the node: the node stands for them. the node is written, not run, and it
// reaches the store after what it names: a daemon refuses a path whose references it doesn't
// hold, as this store does, so every output landing shows the order held.
#[test]
fn a_node_shows_what_it_names_and_reaches_the_store_after_it() {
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
        let built = built.expect("the node is added once what it names is");
        assert_eq!(built.units[1].outcome, Outcome::Written);
        let read =
            std::fs::read_to_string(world.store.dir().display(&built.units[2].output) + "/out");
        assert_eq!(
            read.unwrap(),
            "lib\n",
            "the reader didn't see the library the node names"
        );
        for produced in &built.units {
            assert!(
                world.store.holds(&produced.output),
                "{:?} isn't in the store",
                produced
            );
        }
        assert!(
            world
                .store
                .shared()
                .referrers(&built.units[0].output)
                .contains(&built.units[1].output),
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
        let read =
            std::fs::read_to_string(world.store.dir().display(&built.units[4].output) + "/out");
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

// a node whose file names a path the node doesn't refer to is refused before it's addressed:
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

// a source kept on disk as a tree is shown to the units that read it from there, and the build
// sends none of it while nothing it keeps refers to it: an edit to it costs no add.
#[test]
fn a_source_kept_on_disk_is_read_from_its_tree_and_not_added() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(
        world
            .shells(&[("reader", &[], "{bb} cat {source}/src/lib.rs > $out")])
            .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]),
    );
    let source = plan.source().unwrap().clone();
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("a unit reads its source from the tree");
        let read =
            std::fs::read_to_string(world.store.dir().display(&built.units[0].output) + "/out");
        assert_eq!(read.unwrap(), "fn f() {}\n");
        assert_eq!(built.source_bytes, 0, "the build sent the source");
        assert!(!world.store.holds(&source), "the store has the source");
        lines(trace);
    });
}

// a tree is shown read-only: a unit writing under its source's path fails, and the tree keeps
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

// outputs of two units that both refer to a source kept on disk bring it to the store once,
// whichever batches they reach the adder in.
#[test]
fn outputs_of_two_units_naming_one_kept_source_add_it_once() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(
        world
            .shells(&[
                ("first", &[], "echo {source} > $out"),
                ("second", &[0], "echo {source} {input} > $out"),
                ("third", &[], "echo {source} third > $out"),
            ])
            .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]),
    );
    let (source, size) = match &plan.inputs[0] {
        Input::Added {
            address, nar_size, ..
        } => (address.path().clone(), *nar_size),
        Input::Fetched(_) => unreachable!("the plan only adds"),
    };
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("outputs naming their source are kept");
        assert!(world.store.holds(&source), "the source wasn't added");
        assert_eq!(
            built.source_bytes, size,
            "the source was sent more than once"
        );
        lines(trace);
    });
}

// confirming an output whose action reads a source the edit build never added is refused before
// anything is built, naming the source, rather than left to the daemon's refusal of the
// derivation, which doesn't say why.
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
        let refused = engine
            .confirm(&asserted, &action, &trace, shikumi_trace::Chain::start())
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

// an output that refers to a source kept on disk reaches the store only after the source, which
// the build adds then, once, and counts as source bytes it sent.
#[test]
fn an_output_naming_a_source_kept_on_disk_brings_the_source_first() {
    let world = World::new();
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(
        world
            .shells(&[
                ("keeper", &[], "echo {source} > $out"),
                ("other", &[0], "echo {input} > $out"),
            ])
            .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]),
    );
    let source = plan.source().unwrap().clone();
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("an output naming its source is kept");
        assert!(world.store.holds(&source), "the source wasn't added");
        assert!(
            world
                .store
                .shared()
                .referrers(&source)
                .contains(&built.units[0].output),
            "the output doesn't refer to its source"
        );
        assert!(built.source_bytes > 0, "the source's bytes weren't counted");
        lines(trace);
    });
}

/// where a rooted build in `world` roots, with a pending directory of the world's own to hand
/// what it hasn't added to.
fn handing_rooting(world: &World) -> shikumi_engine::Rooting {
    shikumi_engine::Rooting {
        generations: shikumi_outputs::Generations::for_worktree(
            &world.directory.path().join("worktree"),
            NonZeroUsize::new(2).unwrap(),
        ),
        cached: false,
        late: Some(shikumi_engine::Late {
            pending: shikumi_engine::WorkPlace::on_disk(pending_dir(world)),
        }),
        interrupt: None,
    }
}

fn pending_dir(world: &World) -> PathBuf {
    world.directory.path().join("pending")
}

/// a library and a binary reading it, which refers to it and to busybox, a path nothing roots.
fn handed_plan(world: &World) -> Shells {
    world.shells(&[
        ("lib", &[], "{bb} mkdir $out; echo lib > $out/lib"),
        (
            "bin",
            &[0],
            "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin; echo {bb} {input} > $out/uses",
        ),
    ])
}

/// a rooted build of `plan`, which adds nothing while its units run and so hands every output to
/// the worktree's owner, and returns.
async fn handed_over(
    engine: &Engine<MemoryStore>,
    plan: Arc<Shells>,
    rooting: &shikumi_engine::Rooting,
) -> shikumi_engine::Built<shikumi_transport::MemoryHold> {
    let built = engine
        .build_rooted(
            plan,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
            rooting,
        )
        .await
        .unwrap();
    assert_eq!(
        built.pending.len(),
        2,
        "the build didn't hand its outputs over, so the test can't fail"
    );
    built
}

/// which of `paths` the world's store has.
async fn valid(world: &World, paths: &[StorePath]) -> BTreeSet<StorePath> {
    world.store.query_valid(paths).await.unwrap()
}

/// the worktree's owner, holding what its pending paths need.
async fn owner(
    world: &World,
    rooting: &shikumi_engine::Rooting,
) -> shikumi_engine::Owner<MemoryStore> {
    shikumi_engine::Owner::hold(
        world.store.shared(),
        world.database.clone(),
        world.store.dir().clone(),
        rooting.generations.dir(),
        vec![pending_dir(world)],
    )
    .await
    .unwrap()
}

/// the paths pending for the worktree `rooting` roots in.
async fn rows(world: &World, rooting: &shikumi_engine::Rooting) -> Vec<StorePath> {
    let roots = rooting.generations.dir().to_owned();
    world
        .database
        .read_blocking(move |read| read.pending(&roots))
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.path)
        .collect()
}

/// every file under the world's pending directory but the builds' own locks.
fn staged_copies(world: &World) -> Vec<PathBuf> {
    let Ok(dirs) = std::fs::read_dir(pending_dir(world)) else {
        return Vec::new();
    };
    dirs.flat_map(|dir| std::fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name() != Some(".live".as_ref()))
        .collect()
}

/// the lock an adder of the pending path `path` holds, taken here.
fn adding_lock(rooting: &shikumi_engine::Rooting, path: &StorePath) -> std::fs::File {
    let adding = rooting.generations.dir().join("adding");
    std::fs::create_dir_all(&adding).unwrap();
    let lock = std::fs::File::create(adding.join(path.base_name())).unwrap();
    lock.lock().unwrap();
    lock
}

/// why each of what an owner or a build discarded was, by path.
fn discards(
    discarded: &[shikumi_engine::Discard],
) -> std::collections::BTreeMap<StorePath, shikumi_engine::Discarded> {
    discarded
        .iter()
        .map(|discard| (discard.path.clone(), discard.why.clone()))
        .collect()
}

// a build killed between returning and its owner's adds, so no owner ever runs, leaves nothing
// asserted: its pending outputs aren't in the store and no generation names them, since a build
// that hands over writes none and leaves its set for the owner to root. the next build in the
// worktree adds them before it reads anything, reuses them, roots them and leaves none of their
// staged copies.
#[test]
fn a_build_killed_before_its_adds_land_leaves_nothing_asserted_and_the_next_recovers() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan.clone(), &rooting).await;
        let pending: Vec<StorePath> = built.pending.keys().cloned().collect();
        let copies: Vec<PathBuf> = built.pending.values().cloned().collect();
        assert!(
            matches!(built.rooted_by, shikumi_engine::RootedBy::Owner { .. }),
            "a handing build wrote a generation"
        );
        drop(built);
        drop(engine);
        assert!(valid(&world, &pending).await.is_empty());
        assert_eq!(rooting.generations.list().unwrap(), Vec::new());
        let engine = world.engine().await;
        let next = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert!(
            next.units
                .iter()
                .all(|unit| unit.outcome == Outcome::Reused),
            "the next build ran what the killed one had handed over"
        );
        assert_eq!(valid(&world, &pending).await.len(), 2);
        assert_eq!(rooting.generations.list().unwrap().len(), 1);
        assert!(!rooting.generations.has_pending());
        assert!(
            copies.iter().all(|copy| !copy.exists()),
            "a staged copy outlived its add: {copies:?}"
        );
    });
}

// a build that returned and whose owner never ran, killed or lost with the machine's memory,
// leaves what it handed over in a place that may go with that memory: here the place for pending
// paths goes, as a restart empties a memory filesystem. the next build in the worktree discards
// the rows whose copies went, runs those units again, adds and roots their outputs, and leaves no
// row and no generation naming a path the store lacks.
#[test]
fn a_build_whose_handed_copies_went_with_memory_runs_them_again() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan.clone(), &rooting).await;
        let pending: Vec<StorePath> = built.pending.keys().cloned().collect();
        drop(built);
        drop(engine);
        shikumi_tree::remove_tree(&pending_dir(&world)).unwrap();
        let engine = world.engine().await;
        let next = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert!(
            next.units
                .iter()
                .all(|unit| matches!(unit.outcome, Outcome::Ran { .. })),
            "the next build reused an output whose bytes went"
        );
        let outputs: Vec<StorePath> = next.units.iter().map(|unit| unit.output.clone()).collect();
        assert_eq!(
            outputs.iter().collect::<BTreeSet<_>>(),
            pending.iter().collect::<BTreeSet<_>>(),
            "the units gave other outputs the second time"
        );
        let in_store = valid(&world, &outputs).await;
        let left_for_owner: BTreeSet<StorePath> = next.pending.keys().cloned().collect();
        assert!(
            outputs
                .iter()
                .all(|path| in_store.contains(path) || left_for_owner.contains(path)),
            "an output is neither in the store nor handed to an owner"
        );
        drop(next);
        owner(&world, &rooting)
            .await
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(rows(&world, &rooting).await, Vec::new());
        assert!(!rooting.generations.has_pending());
        assert!(
            !rooting.generations.list().unwrap().is_empty(),
            "nothing rooted the outputs"
        );
        assert_eq!(valid(&world, &outputs).await.len(), outputs.len());
    });
}

// a build that hands over roots nothing itself: what it reused, and what landed while it ran, is
// held only by the temporary roots it hands its owner. an owner killed before its own hold leaves
// records naming paths a collection takes. the next build checks every record's path in the
// store before it reuses it, so a record whose path went gives way and its unit runs again; a
// pending row that refers to a path that went is discarded, and its unit runs again too. here
// the library was built before, unrooted, and the handing build reuses it and hands the binary
// over.
#[test]
fn a_build_after_an_owner_killed_before_its_hold_and_a_collection_is_correct() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let lib_only =
            Arc::new(world.shells(&[("lib", &[], "{bb} mkdir $out; echo lib > $out/lib")]));
        let before = engine
            .build(
                lib_only,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let lib = before.units[0].output.clone();
        drop(before);
        let built = engine
            .build_rooted(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert_eq!(built.units[0].output, lib, "the library's output moved");
        assert_eq!(built.units[0].outcome, Outcome::Reused);
        let bin = built.units[1].output.clone();
        assert!(
            built.pending.contains_key(&bin) && !built.pending.contains_key(&lib),
            "the build didn't reuse the library and hand the binary over, so the test can't fail"
        );
        assert!(matches!(
            built.rooted_by,
            shikumi_engine::RootedBy::Owner { .. }
        ));
        // the owner is killed before its hold: nothing but the build's hold kept the library. the
        // units' program is rooted, as a toolchain is, so the collection takes only that.
        drop(built);
        drop(engine);
        let toolchain = shikumi_transport::GcRoot {
            link: world.directory.path().join("toolchain"),
            path: world.store.busybox.clone(),
        };
        world.store.add_roots(&[toolchain]).await.unwrap();
        world.store.collect_garbage();
        assert!(
            valid(&world, std::slice::from_ref(&lib)).await.is_empty(),
            "the collection kept the library, so the test can't fail"
        );
        let engine = world.engine().await;
        let next = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert!(
            matches!(next.units[0].outcome, Outcome::Ran { .. }),
            "the next build reused a library the store no longer has"
        );
        assert!(
            matches!(next.units[1].outcome, Outcome::Ran { .. }),
            "the next build reused a binary that refers to a library the store no longer has"
        );
        let outputs: Vec<StorePath> = next.units.iter().map(|unit| unit.output.clone()).collect();
        drop(next);
        owner(&world, &rooting)
            .await
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(valid(&world, &outputs).await.len(), 2);
        assert_eq!(rows(&world, &rooting).await, Vec::new());
        assert!(!rooting.generations.has_pending());
        assert!(
            !rooting.generations.list().unwrap().is_empty(),
            "nothing rooted the outputs"
        );
    });
}

/// a handing build of `handed_plan` in `world` whose library a build before it made and nothing
/// roots, with the library's printed path rooted as a handing build's command roots what it
/// printed. returns the library's path and what the build's trace named added; the build and
/// its hold are gone, as its owner is.
async fn printed_and_left(
    world: &World,
    rooting: &shikumi_engine::Rooting,
) -> (StorePath, Vec<String>) {
    let engine = world.engine().await;
    let lib_only = Arc::new(world.shells(&[("lib", &[], "{bb} mkdir $out; echo lib > $out/lib")]));
    let before = engine
        .build(
            lib_only,
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
        )
        .await
        .unwrap();
    let lib = before.units[0].output.clone();
    drop(before);
    let trace = Arc::new(Trace::start());
    let mut built = engine
        .build_rooted(
            Arc::new(handed_plan(world)),
            &trace,
            shikumi_trace::Chain::start(),
            rooting,
        )
        .await
        .unwrap();
    assert!(
        matches!(built.rooted_by, shikumi_engine::RootedBy::Owner { .. })
            && built.units[0].output == lib
            && !built.pending.contains_key(&lib),
        "the build didn't reuse the library and hand over, so the test can't fail"
    );
    shikumi_engine::root_printed(
        &*world.store.shared(),
        world.store.dir(),
        &rooting.generations,
        BTreeSet::from([lib.clone()]),
        (&trace, &mut built.chain),
    )
    .await
    .unwrap();
    drop(built);
    let named = named_added(&Arc::try_unwrap(trace).unwrap());
    drop(engine);
    let toolchain = shikumi_transport::GcRoot {
        link: world.directory.path().join("toolchain"),
        path: world.store.busybox.clone(),
    };
    world.store.add_roots(&[toolchain]).await.unwrap();
    (lib, named)
}

/// the links under the worktree's printed roots.
fn printed_links(rooting: &shikumi_engine::Rooting) -> Vec<PathBuf> {
    match std::fs::read_dir(rooting.generations.dir().join("printed")) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

// a path a handing build printed for the person stays valid through a collection whatever
// happens to its owner: here the owner never runs, so the build's hold is gone and nothing else
// keeps the library, which a build before made and nothing roots.
#[test]
fn a_printed_path_survives_a_collection_after_its_owner_died_before_its_hold() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let (lib, _) = printed_and_left(&world, &rooting).await;
        world.store.collect_garbage();
        assert!(
            world.store.holds(&lib),
            "a collection took a path the build printed"
        );
    });
}

// the next generation written for the worktree replaces a printed root: the owner's here, which
// roots what was printed, so the link goes and the path stays. any link there when a generation
// is written goes, whatever its name, and one made after the write stays until the next. the
// root's manifest is named added in the build's trace, as everything a build adds is.
#[test]
fn printed_links_go_at_the_next_generation_write_and_one_made_after_stays() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let (lib, named) = printed_and_left(&world, &rooting).await;
        let manifests = named
            .iter()
            .filter(|path| path.ends_with("-shikumi-roots"))
            .count();
        assert_eq!(
            manifests, 1,
            "the build's trace doesn't name the root's manifest added: {named:?}"
        );
        let odd = rooting
            .generations
            .dir()
            .join("printed")
            .join("zz-no-build-of-mine");
        std::os::unix::fs::symlink(world.store.dir().display(&lib), &odd).unwrap();
        assert_eq!(printed_links(&rooting).len(), 2);
        owner(&world, &rooting)
            .await
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(
            printed_links(&rooting),
            Vec::<PathBuf>::new(),
            "a printed link outlived the generation that covers it"
        );
        world.store.collect_garbage();
        assert!(
            world.store.holds(&lib),
            "the generation the owner wrote doesn't root the printed path"
        );
        let later = rooting.generations.dir().join("printed").join("made-after");
        std::os::unix::fs::symlink(world.store.dir().display(&lib), &later).unwrap();
        let rooted_here = shikumi_engine::Rooting {
            late: None,
            ..handing_rooting(&world)
        };
        let engine = world.engine().await;
        assert!(later.exists(), "a link made after the write went");
        let built = engine
            .build_rooted(
                Arc::new(handed_plan(&world)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooted_here,
            )
            .await
            .unwrap();
        assert!(matches!(
            built.rooted_by,
            shikumi_engine::RootedBy::Generation(_)
        ));
        assert_eq!(
            printed_links(&rooting),
            Vec::<PathBuf>::new(),
            "a build that roots itself left an earlier printed link"
        );
    });
}

// a build killed part way through its handover leaves what the next build recovers from,
// whichever way the handover's one transaction ends. here the build has begun handing over, so
// the worktree says paths are on their way, and its transaction waits for the database's writer,
// which the test holds; the build is dropped there, and the writer let go after. the next build
// and its owner leave every output in the store and rooted, and no row behind.
#[test]
fn a_build_killed_part_way_through_its_handover_leaves_the_next_build_correct() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let (holding, held) = tokio::sync::oneshot::channel::<()>();
        let database = world.database.clone();
        let writer = tokio::spawn(async move {
            database
                .write_blocking(move |_| {
                    let _ = holding.send(());
                    let _ = wait.recv();
                    Ok(())
                })
                .await
        });
        held.await.unwrap();
        let trace = Arc::new(Trace::start());
        let building = engine.build_rooted(
            plan.clone(),
            &trace,
            shikumi_trace::Chain::start(),
            &rooting,
        );
        let began = async {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !rooting.generations.has_pending() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the build never began handing over while the database's writer was held"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            built = building => panic!(
                "the build ended while the database's writer was held: {:?}",
                built.map(|built| built.pending.len())
            ),
            () = began => {}
        }
        release.send(()).unwrap();
        writer.await.unwrap().unwrap();
        drop(engine);
        let engine = world.engine().await;
        let next = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        let outputs: Vec<StorePath> = next.units.iter().map(|unit| unit.output.clone()).collect();
        drop(next);
        drop(engine);
        owner(&world, &rooting)
            .await
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(valid(&world, &outputs).await.len(), outputs.len());
        assert_eq!(rows(&world, &rooting).await, Vec::new());
        assert!(!rooting.generations.has_pending());
        assert!(
            !rooting.generations.list().unwrap().is_empty(),
            "nothing rooted the outputs"
        );
    });
}

// a build needing what an earlier one handed over waits while another adder has it, here only
// holding its lock, says so in its trace, and reuses the output once it's in rather than running
// again.
#[test]
fn a_build_needing_a_pending_output_waits_for_it() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan.clone(), &rooting).await;
        let lib = built.units[0].output.clone();
        drop(built);
        let lock = adding_lock(&rooting, &lib);
        let trace = Arc::new(Trace::start());
        let building = engine.build_rooted(plan, &trace, shikumi_trace::Chain::start(), &rooting);
        let adding = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(lock);
        };
        let (next, ()) = tokio::join!(building, adding);
        let next = next.unwrap();
        assert!(
            next.units
                .iter()
                .all(|unit| unit.outcome == Outcome::Reused),
            "the build ran what it should have waited for"
        );
        drop(next);
        let waited = lines(trace).iter().any(|line| match line {
            Line::Span(span) => span.released().iter().any(|released| {
                matches!(
                    released,
                    shikumi_trace::Release::Queued {
                        resource: shikumi_trace::Resource::Ingest,
                        ..
                    }
                )
            }),
            _ => false,
        });
        assert!(waited, "the build's trace doesn't say it waited");
    });
}

// a build that reads none of what an earlier one handed over doesn't wait for it, however long
// its adds take.
#[test]
fn a_build_reading_no_pending_output_doesnt_wait_for_one() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan, &rooting).await;
        let pending: Vec<StorePath> = built.pending.keys().cloned().collect();
        let locks: Vec<std::fs::File> = pending
            .iter()
            .map(|path| adding_lock(&rooting, path))
            .collect();
        drop(built);
        let other = Arc::new(world.shells(&[("other", &[], "{bb} mkdir $out")]));
        let trace = Arc::new(Trace::start());
        let building = engine.build_rooted(other, &trace, shikumi_trace::Chain::start(), &rooting);
        let built = tokio::time::timeout(Duration::from_secs(20), building)
            .await
            .expect("the build waited for pending outputs it doesn't read")
            .unwrap();
        assert!(matches!(built.units[0].outcome, Outcome::Ran { .. }));
        let left = rows(&world, &rooting).await;
        assert!(
            pending.iter().all(|path| left.contains(path)),
            "the build added pending paths it doesn't read"
        );
        drop(locks);
    });
}

// a collection between a build's return and its owner's adds deletes nothing a pending output
// refers to: the owner holds those paths before the build lets its own hold go.
#[test]
fn a_collection_between_return_and_add_deletes_nothing_a_pending_output_needs() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan.clone(), &rooting).await;
        let pending: Vec<StorePath> = built.pending.keys().cloned().collect();
        let owner = owner(&world, &rooting).await;
        drop(built);
        world.store.collect_garbage();
        let ingested = owner
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(discards(&ingested.added.discarded), Default::default());
        assert_eq!(valid(&world, &pending).await.len(), 2);
        assert!(ingested.generation.is_some());
        assert!(
            ingested.added.output_bytes > 0,
            "the owner didn't count the outputs it sent"
        );
        assert!(!rooting.generations.has_pending());
        assert_eq!(staged_copies(&world), Vec::<PathBuf>::new());
    });
}

// a staged copy that changed after it was recorded, as one a user's program wrote to, is never
// added: the store refuses it, its record and what refers to it go, and its unit runs again.
#[test]
fn a_staged_copy_that_changed_is_discarded_and_its_unit_runs_again() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan.clone(), &rooting).await;
        let (lib, bin) = (built.units[0].output.clone(), built.units[1].output.clone());
        let staged = built.pending[&lib].join("lib");
        std::fs::set_permissions(&staged, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        std::fs::write(&staged, "changed\n").unwrap();
        let owner = owner(&world, &rooting).await;
        drop(built);
        let ingested = owner
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        let discarded = discards(&ingested.added.discarded);
        // the owner's lock goes with what it did, before the next build writes a generation.
        drop(ingested);
        assert!(
            matches!(discarded[&lib], shikumi_engine::Discarded::Refused(_)),
            "{discarded:?}"
        );
        assert_eq!(
            discarded[&bin],
            shikumi_engine::Discarded::Under(lib.clone())
        );
        assert!(valid(&world, &[lib, bin]).await.is_empty());
        let next = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert!(
            next.units
                .iter()
                .all(|unit| matches!(unit.outcome, Outcome::Ran { .. })),
            "a discarded copy's unit didn't run again"
        );
    });
}

// a build that records what it hands over while the worktree's owner finishes, with no row left
// and the generation the last build named being written, keeps what it recorded: the owner
// clears only what it wrote, so the build's paths are still pending after, with the worktree
// saying so.
#[test]
fn a_build_handing_over_while_the_owner_finishes_keeps_what_it_recorded() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan.clone(), &rooting).await;
        let owner = owner(&world, &rooting).await;
        drop(built);
        // the owner adds the library, then the binary, a level each; its next store call is the
        // hold on what the last build named, as it goes to write it with no row left.
        let library = world.store.pause(shikumi_transport::Operation::AddSources);
        let store = world.store.shared();
        // what the owner wrote.
        let running = async {
            let ingested = owner
                .run(&Trace::start(), &mut shikumi_trace::Chain::start())
                .await
                .unwrap();
            ingested.generation.clone()
        };
        let second = async {
            library.entered.notified().await;
            let binary = store.pause(shikumi_transport::Operation::AddSources);
            library.release.notify_one();
            binary.entered.notified().await;
            let writing = store.pause(shikumi_transport::Operation::Hold);
            binary.release.notify_one();
            writing.entered.notified().await;
            // the owner has read what the last build named and added every row. another build of
            // the worktree hands over now, as every rooted build does.
            let named = rooting.generations.pending().unwrap();
            let other = Arc::new(world.shells(&[
                ("other", &[], "{bb} mkdir $out; echo o > $out/o"),
                ("slow", &[], "{bb} sleep 0.3; {bb} mkdir $out"),
            ]));
            let trace = Arc::new(Trace::start());
            let building =
                engine.build_rooted(other, &trace, shikumi_trace::Chain::start(), &rooting);
            let named_its_own = async {
                // the owner goes on once the build has named its set, or once a bounded wait shows
                // it can't while the owner finishes.
                let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
                while rooting.generations.pending().unwrap() == named
                    && tokio::time::Instant::now() < deadline
                {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                writing.release.notify_one();
            };
            let (built, ()) = tokio::join!(building, named_its_own);
            built.unwrap()
        };
        let (generation, built) = tokio::join!(running, second);
        assert!(generation.is_some());
        let handed: Vec<StorePath> = built.pending.keys().cloned().collect();
        assert!(
            handed.contains(&built.units[0].output),
            "the second build didn't hand over"
        );
        assert!(
            rooting.generations.has_pending(),
            "the owner cleared what the second build recorded"
        );
        assert_eq!(rows(&world, &rooting).await, handed);
    });
}

// a record whose staged copy isn't there, as a build killed between recording a path and moving
// its bytes leaves one, is discarded with what refers to it, and the build's directories go
// once no build holds them and no record names them; a running build's stays.
#[test]
fn a_record_without_its_copy_is_discarded_and_stray_handing_directories_go() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan, &rooting).await;
        let (lib, bin) = (built.units[0].output.clone(), built.units[1].output.clone());
        let copy = built.pending[&lib].clone();
        shikumi_tree::remove_tree(&copy).unwrap();
        let stray = pending_dir(&world).join("1-2");
        std::fs::create_dir_all(&stray).unwrap();
        std::fs::write(stray.join("left"), "").unwrap();
        let live = pending_dir(&world).join("3-4");
        std::fs::create_dir_all(&live).unwrap();
        let held = std::fs::File::create(live.join(".live")).unwrap();
        held.lock().unwrap();
        let owner = owner(&world, &rooting).await;
        drop(built);
        let ingested = owner
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        let discarded = discards(&ingested.added.discarded);
        assert_eq!(discarded[&lib], shikumi_engine::Discarded::Gone(copy));
        assert_eq!(discarded[&bin], shikumi_engine::Discarded::Under(lib));
        assert_eq!(rows(&world, &rooting).await, Vec::<StorePath>::new());
        assert!(
            !stray.exists(),
            "a stray handing directory outlived its sweep"
        );
        assert!(live.exists(), "a running build's directory was swept");
        let mut left: Vec<PathBuf> = std::fs::read_dir(pending_dir(&world))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        left.sort();
        assert_eq!(left, vec![live]);
        drop(held);
    });
}

// the rows of a worktree that's gone, removed or moved, are forgotten with their staged copies
// by any owner's sweep, rather than waiting for a build that never comes.
#[test]
fn a_gone_worktree_s_pending_rows_are_swept() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = handed_over(&engine, plan, &rooting).await;
        let gone = world
            .directory
            .path()
            .join("gone")
            .join(".shikumi")
            .join("roots");
        let copy = pending_dir(&world).join("5-6").join("orphan");
        std::fs::create_dir_all(&copy).unwrap();
        let orphan = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-orphan").unwrap();
        let row = shikumi_state::Pending {
            path: orphan.clone(),
            nar_hash: shikumi_derivation::Sha256::from_bytes([0; 32]),
            nar_size: 0,
            references: Vec::new(),
            staged: shikumi_state::Staged::Output(copy.clone()),
            held: true,
        };
        let at = gone.clone();
        world
            .database
            .write_blocking(move |write| write.record_pending(&at, &[row]))
            .await
            .unwrap();
        let owner = owner(&world, &rooting).await;
        drop(built);
        let ingested = owner
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(
            discards(&ingested.added.discarded).get(&orphan),
            Some(&shikumi_engine::Discarded::Orphaned)
        );
        let left = world
            .database
            .read_blocking(move |read| read.pending(&gone))
            .await
            .unwrap();
        assert!(left.is_empty());
        assert!(!copy.exists(), "an orphaned row's copy outlived it");
    });
}

// a pending source whose kept tree has lost its lock is discarded, since nothing keeps its bytes
// from changing, and the owner goes on; it doesn't fail every later build in the worktree.
#[test]
fn a_pending_source_without_its_tree_lock_is_discarded() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let tree = world.directory.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let source = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-source").unwrap();
        let lock = world.directory.path().join("no-lock");
        let row = shikumi_state::Pending {
            path: source.clone(),
            nar_hash: shikumi_derivation::Sha256::from_bytes([0; 32]),
            nar_size: 0,
            references: Vec::new(),
            staged: shikumi_state::Staged::Source {
                tree: tree.clone(),
                lock: lock.clone(),
            },
            held: true,
        };
        rooting.generations.begin_pending().unwrap();
        let roots = rooting.generations.dir().to_owned();
        world
            .database
            .write_blocking(move |write| write.record_pending(&roots, &[row]))
            .await
            .unwrap();
        let ingested = owner(&world, &rooting)
            .await
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(
            discards(&ingested.added.discarded)[&source],
            shikumi_engine::Discarded::Unkept(lock)
        );
        assert!(tree.exists(), "an owner removed a kept tree");
        assert!(!rooting.generations.has_pending());
    });
}

/// the store paths `trace` names as added, as its delete reads them.
fn named_added(trace: &Trace) -> Vec<String> {
    trace.failed();
    trace
        .finish()
        .unwrap()
        .end
        .expect("a failed trace ends")
        .added()
        .to_vec()
}

// a path a build held missing and handed over can be in the store before its owner adds it, as
// when an add the daemon had read whole registers after the build that stopped it let go. the
// build last held it missing, which its row says, so whoever finds it in the store, here the
// owner, names it as added, so a delete of what traces name takes it. the row is recorded, and the
// path put in the store, by hand, as a build's stopped add leaves them.
#[test]
fn an_add_that_lands_after_the_build_let_go_is_named_by_whoever_finds_it() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let copy = pending_dir(&world).join("5-6").join("late");
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::write(copy.join("lib"), "lib\n").unwrap();
        let lib = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-late").unwrap();
        let nar = shikumi_derivation::dump(&copy).unwrap();
        let row = shikumi_state::Pending {
            path: lib.clone(),
            nar_hash: shikumi_derivation::Sha256::from_bytes([0; 32]),
            nar_size: u64::try_from(nar.len()).unwrap(),
            references: Vec::new(),
            staged: shikumi_state::Staged::Output(copy.clone()),
            held: true,
        };
        let at = rooting.generations.dir().to_owned();
        world
            .database
            .write_blocking(move |write| write.record_pending(&at, &[row]))
            .await
            .unwrap();
        rooting.generations.begin_pending().unwrap();
        world.store.insert(lib.clone(), BTreeSet::new(), nar);
        let owner = owner(&world, &rooting).await;
        let trace = Trace::start();
        let ingested = owner
            .run(&trace, &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert!(
            ingested.added.added.contains(&lib),
            "the owner forgot an add that landed late without naming it"
        );
        let added = named_added(&trace);
        assert!(
            added.contains(&world.store.dir().display(&lib).to_string()),
            "the owner's trace doesn't name an add that landed late: {added:?}"
        );
    });
}

// the same as above, through a real build: a handing build whose output refers to a source kept
// on disk hands the source over with a row saying the build held it missing. when the source is
// in the store before the owner adds it, as a daemon that registers a stopped add late leaves
// it, the owner forgets the row's copy and names the source added, from the row a build wrote.
#[test]
fn a_held_row_a_build_wrote_names_its_path_added_when_the_owner_finds_it_in_the_store() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    let tree = tempfile::tempdir().unwrap();
    let plan = Arc::new(
        world
            .shells(&[("keeper", &[], "echo {source} > $out")])
            .sourced(tree.path(), &[("src/lib.rs", "fn f() {}\n")]),
    );
    let source = plan.source().unwrap().clone();
    // the kept tree's lock, which a worktree's kept tree has and the fixture's doesn't make.
    std::fs::write(tree.path().join("lock"), "").unwrap();
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert!(
            built.pending.contains_key(&source) && !world.store.holds(&source),
            "the build didn't hand its source over, so the test can't fail"
        );
        drop(built);
        drop(engine);
        let nar = shikumi_derivation::dump(tree.path()).unwrap();
        world.store.insert(source.clone(), BTreeSet::new(), nar);
        let trace = Trace::start();
        let ingested = owner(&world, &rooting)
            .await
            .run(&trace, &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(discards(&ingested.added.discarded), Default::default());
        let added = named_added(&trace);
        assert!(
            added.contains(&world.store.dir().display(&source).to_string()),
            "the owner forgot a held source the store had without naming it: {added:?}"
        );
        assert_eq!(rows(&world, &rooting).await, Vec::new());
    });
}

// a path the store had before the build is neither the build's nor its owner's: a build that
// hands over holds nothing at its end, so it may hand over a path the store has, and then no
// trace of the build's or of its owner's names it added, so a delete of what traces name never
// takes a path someone else made. the store holds the same bytes from another action, and every
// hold is slowed so the units are done while a batch holds it.
#[test]
fn a_path_the_store_had_before_the_build_is_never_named_added() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let first = Arc::new(world.shells(&[("lib", &[], "{bb} mkdir $out; echo lib > $out/lib")]));
        let before = engine
            .build(
                first,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let lib = before.units[0].output.clone();
        drop(before);
        let plan = Arc::new(world.shells(&[
            ("lib", &[], "{bb} mkdir $out;  echo lib > $out/lib"),
            (
                "bin",
                &[0],
                "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin; echo {input} > $out/uses",
            ),
        ]));
        world.store.delay(
            shikumi_transport::Operation::Hold,
            Duration::from_millis(400),
        );
        let trace = Arc::new(Trace::start());
        let built = engine
            .build_rooted(plan, &trace, shikumi_trace::Chain::start(), &rooting)
            .await;
        world
            .store
            .delay(shikumi_transport::Operation::Hold, Duration::ZERO);
        let built = built.unwrap();
        assert_eq!(
            built.units[0].output, lib,
            "the two actions' outputs differ, so the test can't fail"
        );
        assert!(
            built.pending.contains_key(&lib),
            "the path the store had wasn't handed over, so the owner's trace can't fail"
        );
        drop(built);
        let owned = Trace::start();
        owner(&world, &rooting)
            .await
            .run(&owned, &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        let shown = world.store.dir().display(&lib).to_string();
        for (whose, added) in [
            ("build", named_added(&trace)),
            ("owner", named_added(&owned)),
        ] {
            assert!(
                !added.contains(&shown),
                "the {whose}'s trace names a path the store had before the build: {added:?}"
            );
        }
        assert!(
            valid(&world, std::slice::from_ref(&lib))
                .await
                .contains(&lib),
            "the path the store had is gone"
        );
    });
}

// the generations the worktree's owner writes keep as many as the build that handed over was
// told to, whoever writes them.
#[test]
fn the_owner_keeps_as_many_generations_as_the_build_said() {
    let world = World::new();
    let rooting = shikumi_engine::Rooting {
        generations: shikumi_outputs::Generations::for_worktree(
            &world.directory.path().join("worktree"),
            NonZeroUsize::new(3).unwrap(),
        ),
        ..handing_rooting(&world)
    };
    runtime().block_on(async {
        let engine = world.engine().await;
        for round in ["one", "two", "three"] {
            let lib = format!("{{bb}} mkdir $out; echo {round} > $out/lib");
            let bin =
                "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin; echo {bb} {input} > $out/uses";
            let plan = Arc::new(world.shells(&[("lib", &[], &lib), ("bin", &[0], bin)]));
            drop(handed_over(&engine, plan, &rooting).await);
            let ingested = owner(&world, &rooting)
                .await
                .run(&Trace::start(), &mut shikumi_trace::Chain::start())
                .await
                .unwrap();
            assert!(ingested.generation.is_some());
        }
        assert_eq!(rooting.generations.list().unwrap().len(), 3);
    });
}

// a wait for the worktree's owners returns only once each has finished and written down what it
// did: not while one is adding, which it does without the ingest lock, nor while it writes down
// what it did, which it does while it still holds what it ran with, so whoever waited reads its
// trace whole.
#[test]
fn a_wait_for_the_owners_outlasts_every_owner_s_record() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        drop(handed_over(&engine, plan, &rooting).await);
        let owner = owner(&world, &rooting).await;
        let adding = world.store.pause(shikumi_transport::Operation::AddSources);
        let waiting = shikumi_engine::wait_for_owner(&rooting.generations);
        tokio::pin!(waiting);
        let running = async {
            owner
                .run(&Trace::start(), &mut shikumi_trace::Chain::start())
                .await
                .unwrap()
        };
        let early = async {
            adding.entered.notified().await;
            let early = tokio::time::timeout(Duration::from_millis(300), &mut waiting).await;
            adding.release.notify_one();
            early.is_err()
        };
        let (ingested, waited_while_adding) = tokio::join!(running, early);
        assert!(
            waited_while_adding,
            "the wait returned while an owner was adding"
        );
        let early = tokio::time::timeout(Duration::from_millis(300), &mut waiting).await;
        assert!(
            early.is_err(),
            "the wait returned while an owner was still writing"
        );
        drop(ingested);
        tokio::time::timeout(Duration::from_secs(10), waiting)
            .await
            .expect("the wait outlived the owner")
            .unwrap();
    });
}

// an owner adds what it was handed in one add, after one hold, however many levels of paths
// referring to each other it holds, rather than a level at a time, each waiting on the last.
#[test]
fn an_owner_adds_a_chain_of_pending_paths_in_one_add() {
    let world = World::new();
    let rooting = handing_rooting(&world);
    let plan = Arc::new(world.shells(&[
        ("lib", &[], "{bb} mkdir $out; echo lib > $out/lib"),
        ("mid", &[0], "{bb} mkdir $out; echo {input} > $out/uses"),
        ("top", &[1], "{bb} mkdir $out; echo {input} > $out/uses"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        // the build adds nothing while its units run, so it hands the whole chain over.
        let built = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert_eq!(
            built.pending.len(),
            3,
            "the build didn't hand the chain over"
        );
        let pending: Vec<StorePath> = built.pending.keys().cloned().collect();
        let owner = owner(&world, &rooting).await;
        drop(built);
        let trace = Trace::start();
        let ingested = owner
            .run(&trace, &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(discards(&ingested.added.discarded), Default::default());
        assert_eq!(valid(&world, &pending).await.len(), 3);
        // the generation the owner writes adds its own manifests, which aren't the rows' adds.
        let adds = trace
            .finish()
            .unwrap()
            .spans
            .iter()
            .filter(|span| span.step() == shikumi_trace::Step::OutputAdd)
            .count();
        assert_eq!(adds, 1, "the owner added the chain a level at a time");
    });
}

// a build no owner takes adds from adds what its units made itself once they're done, in one add,
// each path after what it refers to: the store refuses a path whose references it lacks.
#[test]
fn a_build_without_an_owner_adds_what_s_left_after_what_it_refers_to() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("c0", &[], "{bb} mkdir $out; echo 0 > $out/v"),
        ("c1", &[0], "{bb} mkdir $out; echo {input} > $out/uses"),
        ("c2", &[1], "{bb} mkdir $out; echo {input} > $out/uses"),
        ("c3", &[2], "{bb} mkdir $out; echo {input} > $out/uses"),
        ("c4", &[3], "{bb} mkdir $out; echo {input} > $out/uses"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .expect("the chain was added in an order the store refused");
        let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
        assert_eq!(valid(&world, &outputs).await.len(), 5);
        assert_eq!(
            world.store.calls(shikumi_transport::Operation::AddSources),
            1,
            "the chain wasn't added in one add"
        );
    });
}

// a handover larger than the locks an adder can hold at once, against the process's descriptor
// limit, is added a chunk at a time, so the owner adds every path rather than running out.
#[test]
fn an_owner_adds_more_pending_paths_than_it_could_lock_at_once() {
    // nextest runs each test in a process of its own, so the lowered limit is this test's alone.
    let hard = rustix::process::getrlimit(rustix::process::Resource::Nofile).maximum;
    shikumi_testing::set_descriptor_limit(Some(200), hard);
    let world = World::new();
    let rooting = handing_rooting(&world);
    let names: Vec<String> = (0..250).map(|unit| format!("user{unit}")).collect();
    let mut units: Vec<(&str, &[usize], &str)> =
        vec![("lib", &[], "{bb} mkdir $out; echo lib > $out/lib")];
    for name in &names {
        units.push((name, &[0], "{bb} mkdir $out; echo {input} > $out/uses"));
    }
    let plan = Arc::new(world.shells(&units));
    runtime().block_on(async {
        let engine = world.engine().await;
        let built = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert_eq!(
            built.pending.len(),
            251,
            "the build didn't hand everything over"
        );
        let pending: Vec<StorePath> = built.pending.keys().cloned().collect();
        let owner = owner(&world, &rooting).await;
        drop(built);
        let ingested = owner
            .run(&Trace::start(), &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_eq!(discards(&ingested.added.discarded), Default::default());
        assert_eq!(valid(&world, &pending).await.len(), 251);
    });
}

// a rooted build adds none of its outputs itself, however small they are: they go to the
// worktree's owner, so a daemon held back, as an idle-priority one is under load, holds back no
// build's return for them.
#[test]
fn a_build_whose_last_adds_are_small_returns_without_waiting_on_them() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let built = engine
            .build_rooted(plan, &trace, shikumi_trace::Chain::start(), &rooting)
            .await
            .unwrap();
        let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
        assert!(
            valid(&world, &outputs).await.is_empty(),
            "the build added an output itself"
        );
        assert!(
            outputs
                .iter()
                .all(|output| built.pending.contains_key(output)),
            "a small add wasn't handed over"
        );
        assert!(rooting.generations.has_pending());
    });
}

// a build's handover is a step of its own, which its rooting waits for: the rooting waits on a span
// that starts once every hold and add of the build has ended, so the time the handover takes is
// never a wait its trace leaves unsaid.
#[test]
fn a_build_s_rooting_waits_for_its_handover_and_says_so() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine
            .build_rooted(plan, &trace, shikumi_trace::Chain::start(), &rooting)
            .await
            .unwrap();
        let spans = trace.finish().unwrap().spans;
        let adds_end = spans
            .iter()
            .filter(|span| {
                matches!(
                    span.step(),
                    shikumi_trace::Step::Hold | shikumi_trace::Step::OutputAdd
                )
            })
            .map(|span| span.end_ns())
            .max()
            .unwrap_or(0);
        let rooted = spans
            .iter()
            .position(|span| span.step() == shikumi_trace::Step::Rooting)
            .expect("a rooted build has a rooting step");
        let named_after: Vec<&shikumi_trace::Span> = waited::on(&spans, rooted)
            .into_iter()
            .map(|index| &spans[index])
            .filter(|span| span.start_ns() >= adds_end)
            .collect();
        assert!(
            named_after
                .iter()
                .any(|span| span.step() == shikumi_trace::Step::State),
            "the rooting names no step after the build's holds and adds, so its handover went \
             unrecorded"
        );
    });
}

// a build that hands its adds over while one of them is holding its paths lets that hold finish:
// the hold's connection keeps the build's temporary roots, and a call cut short leaves it unusable
// for the holds and publishes after it.
#[test]
fn handing_over_lets_a_hold_in_progress_finish() {
    let world = World::new();
    let plan = Arc::new(handed_plan(&world));
    let rooting = handing_rooting(&world);
    runtime().block_on(async {
        let engine = world.engine().await;
        world.store.delay(
            shikumi_transport::Operation::Hold,
            Duration::from_millis(400),
        );
        let built = engine
            .build_rooted(
                plan,
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await;
        world
            .store
            .delay(shikumi_transport::Operation::Hold, Duration::ZERO);
        let built = built.expect("the build failed after its handover");
        assert!(
            built
                .warnings
                .iter()
                .all(|warning| !warning.contains("part way")),
            "{:?}",
            built.warnings
        );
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
// runs again on disk, and the build goes on, its dependent reading the output from disk; the next
// build decides afresh, and starts in memory again.
#[test]
fn a_run_that_fills_memory_runs_again_on_disk_and_the_next_build_starts_in_memory() {
    in_memory("a_run_that_fills_memory_runs_again_on_disk_inside", 8 << 20);
}

#[test]
#[ignore = "run in a namespace of its own by a_run_that_fills_memory_runs_again_on_disk_and_the_next_build_starts_in_memory"]
fn a_run_that_fills_memory_runs_again_on_disk_inside() {
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let plan = Arc::new(world.shells(&[
        ("a", &[], "{bb} dd if=/dev/zero of=$out bs=1M count=16"),
        ("b", &[0], "{bb} wc -c < {input} > $out"),
    ]));
    let room = NonZeroUsize::new(1 << 20).unwrap();
    runtime().block_on(async {
        let engine = world.engine_in_memory(&work, room).await;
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
        let b = world.store.dir().display(&built.units[1].output);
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
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    let fails = format!("echo 'write: {}' >&2; exit 1", shikumi_engine::NO_SPACE);
    let plan = Arc::new(world.shells(&[("a", &[], &fails)]));
    runtime().block_on(async {
        let engine = world
            .engine_in_memory(&work, NonZeroUsize::new(1 << 20).unwrap())
            .await;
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

// a compile error while the memory filesystem is low costs one run on disk that fails the same
// way: the build fails once, with what that run said, and leaves no run directory of either.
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
    let world = World::new();
    let work = Path::new(MEMORY).join("work");
    // 3 MiB taken leaves 5 MiB, above the room of 4 MiB as the unit starts; the 2 MiB it
    // writes before its error leave 3 MiB, below it as it fails.
    std::fs::write(Path::new(MEMORY).join("taken"), vec![1u8; 3 << 20]).unwrap();
    let plan = Arc::new(world.shells(&[(
        "a",
        &[],
        "{bb} dd if=/dev/zero of=$out bs=1M count=2; echo 'error[E0308]: mismatched types' >&2; exit 1",
    )]));
    runtime().block_on(async {
        let engine = world
            .engine_in_memory(&work, NonZeroUsize::new(4 << 20).unwrap())
            .await;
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
