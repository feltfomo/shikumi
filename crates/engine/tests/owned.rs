//! the engine driving the owned sandbox, against a store held in memory that keeps its paths on
//! disk, where a unit binds them as it would a daemon's: the schedule, reuse, early cutoff,
//! cancellation, what the build keeps on disk, and the fallback's report. what a daemon's sandbox
//! gives a derivation, and confirmation, are checked in the conformance VMs.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shikumi_action::{Action, Family, Program, Template, Work};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::layout::{ENGINES, JOBSERVER, LOCK, SLOTS, STAGING};
use shikumi_engine::{Choice, Config, Engine, EngineError, Executor, Pair, Plan, Unit};
use shikumi_state::{Database, Provenance};
use shikumi_testing::{assert_all_gone, running, runtime};
use shikumi_trace::{Line, Outcome, Run, Step, Trace};
use shikumi_transport::{MemoryStore, StoreTransport};

mod common;

/// a plan of shell units over a world's store: each runs `script` with busybox, where `$out` is
/// its output, `{bb}` busybox, `{input}` the output of its first input and `{store}` the store's
/// directory. each action is named after its unit unless [`Shells::named`] says otherwise.
struct Shells {
    units: Vec<Unit>,
    scripts: Vec<String>,
    names: Vec<String>,
    store: common::Store,
    pairs: Vec<Pair>,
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
        }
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

impl Plan for Shells {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let dir = self.store.dir();
        let bb = self.store.busybox_program();
        let mut script = self.scripts[unit]
            .replace("{bb}", &bb)
            .replace("{store}", dir.as_str());
        if let Some(input) = inputs.first() {
            script = script.replace("{input}", &dir.display(input));
        }
        let mut action = Action::new(
            StoreName::new(self.names[unit].clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script));
        for input in inputs {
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

    async fn engine_with(&self, slots: NonZeroUsize, queued: NonZeroUsize) -> Engine<MemoryStore> {
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: self.work(),
                slots,
                choice: Choice::Edit,
                queued,
                options: MemoryStore::OPTIONS,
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

/// what's in the `below` directory, [`STAGING`] for run directories and [`SLOTS`] for views, of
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
        let built = engine.build(plan.clone(), &trace).await.unwrap();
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
            .build(plan.clone(), &Arc::new(Trace::start()))
            .await
            .unwrap();
        let trace = Arc::new(Trace::start());
        let second = engine.build(plan.clone(), &trace).await.unwrap();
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
            .build(plan.clone(), &Arc::new(Trace::start()))
            .await
            .unwrap();
        let outputs = first.outputs();
        drop(first);
        world.store.collect_after_next_query();
        let second = engine
            .build(plan.clone(), &Arc::new(Trace::start()))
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
// never ends here, so a schedule by graph level would never start c: c's output reaching the
// store while a's process lives is the proof, with no timing in it.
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
    let before = world.store.len();
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace);
        tokio::pin!(build);
        // b's and c's outputs, added by the adder while the build runs.
        let both_added = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if world.store.len() >= before + 2 {
                    break;
                }
            }
        })
        .await;
        assert!(both_added.is_ok(), "c never ran while a did");
        assert!(!running(&marker).is_empty(), "a ended before c ran");
    });
    assert_all_gone(&marker);
}

// a unit's output waits on disk, in its run directory, until the store has taken it. when the store
// adds more slowly than units finish, the outputs waiting are held to the build's room, and units
// past it wait with their slots: here the store's add is stopped and the room holds one output, so
// beside the one in the stopped add, only the units in the two slots can have run.
#[test]
fn a_slow_store_holds_the_outputs_waiting_for_it_to_the_build_s_room() {
    let world = World::new();
    let units: Vec<(String, Vec<usize>, String)> = (0..12)
        .map(|i| (format!("u{i}"), Vec::new(), format!("echo {i} > $out")))
        .collect();
    let units: Vec<(&str, &[usize], &str)> = units
        .iter()
        .map(|(name, inputs, script)| (name.as_str(), inputs.as_slice(), script.as_str()))
        .collect();
    let plan = Arc::new(world.shells(&units));
    let paused = world.store.pause(shikumi_transport::Operation::AddSources);
    let work = world.work();
    let runs = || engine_entries(&work, STAGING).len();
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::new(2).unwrap(), NonZeroUsize::MIN)
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace);
        tokio::pin!(build);
        tokio::select! {
            ended = &mut build => panic!("the build ended with its add stopped: {:?}", ended.map(|b| b.units)),
            () = paused.entered.notified() => {}
        }
        // with the add stopped, a build without a bound runs every unit within this.
        let settled = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended with its add stopped: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if runs() >= 12 {
                    break;
                }
            }
        })
        .await;
        let ran = runs();
        paused.release.notify_one();
        build.await.unwrap();
        assert!(
            settled.is_err() && ran <= 3,
            "{ran} of 12 units ran while the store's add was stopped and the room held one output"
        );
    });
}

/// how many outputs the room test's fan-in has, and each one's size.
const WIDE: usize = 64;
const MIB: u64 = 1 << 20;

/// the room test's plan: [`WIDE`] units writing a MiB each, a slow unit, and one unit reading them
/// all. the slow unit's warm hook, which the engine calls before its run, waits until the store has
/// every wide output and then measures the run directories' bytes, at the moment a build that
/// kept them for the reader would hold them all and the reader still hasn't started.
struct FanIn {
    shells: Shells,
    store: Arc<MemoryStore>,
    work: PathBuf,
    /// the run directories' bytes once every wide output was in the store.
    at_gate: std::sync::Mutex<Option<u64>>,
}

impl Plan for FanIn {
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
        if unit == WIDE {
            // busybox and the wide outputs; nothing else is added before the slow unit runs.
            let added =
                shikumi_testing::within(Duration::from_secs(120), || self.store.len() > WIDE);
            assert!(added, "the wide outputs never all reached the store");
            *self.at_gate.lock().unwrap() = Some(run_bytes(&self.work));
        }
        None
    }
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
                    .map(|e| e.path()),
            );
        } else {
            bytes += metadata.len();
        }
    }
    bytes
}

// a build's run directories hold at most its room's outputs and the one each unit waiting for the
// room has written, however many outputs wait for a reader that hasn't started: a reader that
// starts after the store has an output binds it from there. here the fan-in is far wider than the
// room, and the slow unit holds the one reader back until every wide output is in the store, where
// a build keeping them for that reader would hold them all; the bytes are also sampled throughout
// the build.
#[test]
fn a_wide_fan_in_keeps_its_run_directories_within_the_room() {
    let world = World::new();
    let wide: Vec<(String, Vec<usize>, String)> = (0..WIDE)
        .map(|i| {
            (
                format!("wide{i}"),
                Vec::new(),
                format!("{{bb}} dd if=/dev/urandom of=$out bs={MIB} count=1 2>/dev/null"),
            )
        })
        .chain([
            ("slow".to_owned(), Vec::new(), "echo slow > $out".to_owned()),
            (
                "top".to_owned(),
                (0..=WIDE).collect(),
                "{bb} cat {input} > $out".to_owned(),
            ),
        ])
        .collect();
    let units: Vec<(&str, &[usize], &str)> = wide
        .iter()
        .map(|(name, inputs, script)| (name.as_str(), inputs.as_slice(), script.as_str()))
        .collect();
    let slots = 4;
    let room = 2 * MIB;
    let plan = Arc::new(FanIn {
        shells: world.shells(&units),
        store: world.store.shared(),
        work: world.work(),
        at_gate: std::sync::Mutex::new(None),
    });
    let sampled = runtime().block_on(async {
        let engine = world
            .engine_with(
                NonZeroUsize::new(slots).unwrap(),
                NonZeroUsize::new(room as usize).unwrap(),
            )
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace);
        tokio::pin!(build);
        let mut most = 0;
        let built = tokio::time::timeout(Duration::from_secs(300), async {
            loop {
                tokio::select! {
                    built = &mut build => break built,
                    () = tokio::time::sleep(Duration::from_millis(20)) => {
                        most = most.max(run_bytes(&world.work()));
                    }
                }
            }
        })
        .await
        .expect("the fan-in's build never finished");
        let built = built.expect("the fan-in's build failed");
        assert!(world.store.holds(&built.units[WIDE + 1].output));
        most
    });
    let at_gate = plan
        .at_gate
        .lock()
        .unwrap()
        .expect("the slow unit never ran");
    // the room, and an output written by each slot's unit while it waits for the room.
    let bound = room + slots as u64 * MIB;
    assert!(
        at_gate <= bound,
        "the run directories held {at_gate} bytes once every wide output was in the store, past \
         the {bound} the room and the slots allow"
    );
    assert!(
        sampled <= bound,
        "the run directories held {sampled} bytes during the build, past the {bound} the room \
         and the slots allow"
    );
}

/// the plan of the test below: `a`, then `holder`, which holds the one slot and, from its warm
/// hook, waits for `a`'s run directory to go, and `reader`, which reads `a`.
struct SlotWait {
    shells: Shells,
    store: common::Store,
    work: PathBuf,
    /// set once the engine has made the reader's action, which it does before the reader waits
    /// for a slot.
    reader_made: std::sync::atomic::AtomicBool,
    /// whether `a`'s run directory went while the reader waited, once the holder looked.
    gone: std::sync::Mutex<Option<bool>>,
}

impl Plan for SlotWait {
    fn units(&self) -> &[Unit] {
        self.shells.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        if unit == 2 {
            self.reader_made
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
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
        if unit == 1 {
            let added = shikumi_testing::within(Duration::from_secs(60), || self.store.len() > 1);
            assert!(added, "a's output never reached the store");
            let gone = shikumi_testing::within(Duration::from_secs(10), || {
                run_bytes(&self.work) == 0 && engine_entries(&self.work, STAGING).is_empty()
            });
            *self.gone.lock().unwrap() = Some(gone);
        }
        None
    }
}

// a unit that's ready but waiting for a slot holds no lease: its inputs' run directories go once
// the store has them, and it binds them from there when it runs. otherwise every ready unit
// queued behind the slots keeps its inputs on disk, and a build with more ready readers than
// slots keeps far more than its room. here the one slot goes to `a`, then to `holder`; `a`'s add
// waits until the engine has made the reader, which then waits for the slot `holder` keeps until
// `a`'s directory is gone.
#[test]
fn a_reader_waiting_for_a_slot_keeps_no_run_directory() {
    let world = World::new();
    let plan = Arc::new(SlotWait {
        shells: world.shells(&[
            ("a", &[], "echo a > $out"),
            ("holder", &[], "echo holder > $out"),
            ("reader", &[0], "{bb} cat {input} > $out"),
        ]),
        store: world.store.clone(),
        work: world.work(),
        reader_made: std::sync::atomic::AtomicBool::new(false),
        gone: std::sync::Mutex::new(None),
    });
    let paused = world.store.pause(shikumi_transport::Operation::AddSources);
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::MIN, shikumi_engine::QUEUED)
            .await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan.clone(), &trace);
        tokio::pin!(build);
        let gated = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::select! {
                ended = &mut build => panic!("the build ended early: {}", ended.is_ok()),
                () = paused.entered.notified() => {}
            }
            while !plan.reader_made.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::select! {
                    ended = &mut build => panic!("the build ended early: {}", ended.is_ok()),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
            }
        })
        .await;
        assert!(gated.is_ok(), "a's add or the reader never came");
        paused.release.notify_one();
        tokio::time::timeout(Duration::from_secs(120), &mut build)
            .await
            .expect("the build never finished")
            .expect("the build failed");
    });
    let gone = plan.gone.lock().unwrap().expect("the holder never looked");
    assert!(
        gone,
        "a's run directory stayed while its reader only waited for a slot"
    );
}

// early cutoff: a changed unit whose bytes come out the same lands on the address it had, so its
// dependent's action is the one already built, and the dependent is reused.
#[test]
fn a_changed_unit_with_the_same_bytes_stops_the_rebuild_there() {
    let world = World::new();
    let first = Arc::new(world.shells(&[
        ("a", &[], "echo same > $out"),
        ("b", &[0], "{bb} cat {input} > $out; echo b >> $out"),
    ]));
    let changed = Arc::new(world.shells(&[
        (
            "a",
            &[],
            "echo same > $out # a change that writes the same bytes",
        ),
        ("b", &[0], "{bb} cat {input} > $out; echo b >> $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let before = engine
            .build(first, &Arc::new(Trace::start()))
            .await
            .unwrap();
        let after = engine
            .build(changed, &Arc::new(Trace::start()))
            .await
            .unwrap();
        assert!(
            matches!(after.units[0].outcome, Outcome::Ran { .. }),
            "the changed unit has to run"
        );
        assert_eq!(after.units[0].output, before.units[0].output);
        assert_eq!(after.units[1].outcome, Outcome::Reused);
        assert_eq!(after.units[1].output, before.units[1].output);
    });
}

/// confines the calling thread, and the runtime and processes it starts, to two of the cores it
/// may use, so an engine made after sizes itself for a machine of two.
fn confine_to_two_cores() {
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: a cpu_set_t is plain bits, which zeroed is the empty set.
    let mut allowed: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: sched_getaffinity writes one set of the size it's given into a live local.
    let got = unsafe { libc::sched_getaffinity(0, size, &mut allowed) };
    assert_eq!(got, 0);
    // SAFETY: as `allowed`.
    let mut two: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    let cores = (0..libc::CPU_SETSIZE as usize).filter(|&cpu| {
        // SAFETY: CPU_ISSET reads one bit of a live set, and cpu is below CPU_SETSIZE.
        unsafe { libc::CPU_ISSET(cpu, &allowed) }
    });
    for cpu in cores.take(2) {
        // SAFETY: CPU_SET writes one bit of a live set, and cpu is below CPU_SETSIZE.
        unsafe { libc::CPU_SET(cpu, &mut two) };
    }
    // SAFETY: CPU_COUNT reads a live set.
    let count = unsafe { libc::CPU_COUNT(&two) };
    assert_eq!(count, 2, "this test needs two cores");
    // SAFETY: sched_setaffinity reads one set of the size it's given, for this thread.
    let set = unsafe { libc::sched_setaffinity(0, size, &two) };
    assert_eq!(set, 0);
}

// whatever runs on one engine at once shares its pool of the machine's cores: a confirmation's
// derivation holds a token for each core it's told while it builds, so the owned sandbox's
// programs beside it take only what's left. on two cores with four slots, every unit and
// confirmation is told one core, so a confirmation held in its build leaves room for one program.
#[test]
fn a_confirmation_beside_a_build_shares_the_machine_s_cores_with_it() {
    confine_to_two_cores();
    let world = World::new();
    let marker = format!("shikumi-engine-shared-cores-{}", std::process::id());
    let asserting = world.shells(&[("asserted", &[], "echo asserted > $out")]);
    let sleeping = format!(
        "{}={marker} {{bb}} sleep 1; echo $0 > $out",
        shikumi_testing::MARKER
    );
    let beside = Arc::new(world.shells(&[
        ("one", &[], &sleeping),
        ("two", &[], &sleeping),
        ("three", &[], &sleeping),
    ]));
    let most = runtime().block_on(async {
        let engine = world.engine().await;
        assert_eq!(engine.cores().get(), 1, "two cores over four slots");
        let trace = Arc::new(Trace::start());
        let asserted = engine
            .build(Arc::new(asserting), &trace)
            .await
            .unwrap()
            .units[0]
            .output
            .clone();
        let action = world
            .shells(&[("asserted", &[], "echo asserted > $out")])
            .action(0, &[])
            .unwrap();
        let building = world.store.pause(shikumi_transport::Operation::Build);
        let confirming = engine.confirm(&asserted, &action, &trace);
        let alongside = async {
            building.entered.notified().await;
            let build = engine.build(beside, &trace);
            tokio::pin!(build);
            let mut most = 0;
            loop {
                tokio::select! {
                    built = &mut build => {
                        built.unwrap();
                        break;
                    }
                    () = tokio::time::sleep(Duration::from_millis(20)) => {
                        most = most.max(running(&marker).len());
                    }
                }
            }
            building.release.notify_one();
            most
        };
        let (confirmed, most) = tokio::join!(confirming, alongside);
        confirmed.unwrap();
        most
    });
    assert!(
        most < 2,
        "{most} programs ran beside a confirmation told one core, on two cores"
    );
    assert!(most >= 1, "no program of the build was seen running");
}

// the owned sandbox's invariant, through the engine: a unit that reads a store path it didn't
// declare fails, since only its declared inputs' closure is there to read.
#[test]
fn a_unit_that_reads_an_undeclared_store_path_fails() {
    let world = World::new();
    // valid in the store and on its disk, as a toolchain the unit doesn't declare would be.
    let dir = world.store.dir();
    let undeclared = dir
        .parse(&format!(
            "{}/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-undeclared",
            dir.as_str()
        ))
        .unwrap();
    let nar = shikumi_derivation::NarNode::regular(false, b"undeclared\n".to_vec());
    world.store.insert(
        undeclared.clone(),
        BTreeSet::new(),
        nar.to_nar().unwrap().bytes,
    );
    let undeclared = dir.display(&undeclared);
    assert!(
        Path::new(&undeclared).exists(),
        "the undeclared path isn't on disk"
    );
    let plan =
        Arc::new(world.shells(&[("reader", &[], &format!("{{bb}} cat {undeclared} > $out"))]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let error = engine
            .build(plan, &Arc::new(Trace::start()))
            .await
            .expect_err("a unit read a store path it didn't declare");
        assert!(
            matches!(&error, EngineError::Unit { unit, .. } if unit == "reader"),
            "{error}"
        );
    });
}

// cancelling a build drops it, and that has to leave nothing behind: no process of a unit, and no
// hold keeping paths from collection.
#[test]
fn dropping_a_build_leaves_no_process_and_no_hold() {
    let world = World::new();
    let marker = format!("shikumi-engine-drop-{}", std::process::id());
    let plan = Arc::new(world.shells(&[
        ("quick", &[], "echo quick > $out"),
        (
            "slow",
            &[0],
            &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
        ),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace);
        tokio::pin!(build);
        let started = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if !running(&marker).is_empty() {
                    break;
                }
            }
        })
        .await;
        assert!(started.is_ok(), "the slow unit never started");
        assert!(world.store.open_holds() > 0, "the build held nothing while it ran");
    });
    assert_all_gone(&marker);
    assert_eq!(
        world.store.open_holds(),
        0,
        "a dropped build left a hold open"
    );
}

const FALLBACK_WORK: &str = "SHIKUMI_ENGINE_FALLBACK_WORK";

/// prints the fallback an engine reports, run by the test below in a process the kernel won't
/// let create a user namespace.
#[test]
#[ignore = "a child process of an_engine_that_cant_sandbox_says_why_and_falls_back"]
fn engine_and_print() {
    let Some(work) = std::env::var_os(FALLBACK_WORK) else {
        return;
    };
    let work = PathBuf::from(work);
    runtime().block_on(async {
        let database = Database::open(&work.join("state.sqlite")).unwrap();
        let (engine, fallback) = Engine::new(
            Arc::new(MemoryStore::default()),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: work.join("work"),
                slots: NonZeroUsize::MIN,
                choice: Choice::Edit,
                queued: shikumi_engine::QUEUED,
                options: shikumi_transport::MemoryStore::OPTIONS,
                sessions: None,
            },
        )
        .await
        .unwrap();
        println!("executor: {:?}", engine.executor());
        println!(
            "fallback: {}",
            fallback.map_or_else(|| "none".to_owned(), |f| f.to_string())
        );
    });
}

// where the owned sandbox can't start, the engine says so, says why and what would
// let it, and builds every unit as a derivation instead. the kernel refuses a user namespace to a
// process whose user has no mapping in its own, which is how this makes it unavailable for real.
#[test]
fn an_engine_that_cant_sandbox_says_why_and_falls_back() {
    let directory = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "engine_and_print", "--ignored", "--nocapture"])
        .env(FALLBACK_WORK, directory.path());
    let unshare = || {
        // SAFETY: unshare takes a plain value and touches no memory.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    // SAFETY: the hook makes one system call, as a child may between the fork and the exec.
    unsafe { std::os::unix::process::CommandExt::pre_exec(&mut command, unshare) };
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("executor: Derivation"), "{stdout}");
    let fallback = stdout
        .lines()
        .find_map(|line| line.strip_prefix("fallback: "))
        .unwrap_or_else(|| panic!("no fallback line: {stdout}"));
    assert!(fallback.contains("can't start"), "{fallback}");
    assert!(fallback.contains("creating its namespaces"), "{fallback}");
    assert!(
        fallback.contains("security module"),
        "the fallback says nothing of what would lift it: {fallback}"
    );
}

// the walk makes every unit whose inputs it knows into its action and looks it up, and a unit
// that starts from those same inputs takes that. making and looking it up again as it started
// cost a derivation and a database read per unit, which a wide graph paid a thousand times over.
// c's input isn't known to the walk, so c is made once, when it starts.
#[test]
fn a_unit_the_walk_made_is_not_made_again_when_it_starts() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[
        ("a", &[], "echo a > $out"),
        ("b", &[], "echo b > $out"),
        ("c", &[0], "{bb} cat {input} > $out"),
    ]));
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        engine.build(plan, &trace).await.unwrap();
        let lines = lines(trace);
        for unit in ["a", "b", "c"] {
            let made = spans(&lines, Step::DrvSynthesis, unit).len();
            assert_eq!(made, 1, "unit {unit} was made into its action {made} times");
        }
    });
}

// a build's disk doesn't keep every output it has made: once a's output is in the store and no
// running unit leases it, a's run directory goes while the build still runs. here c never ends, so
// the build can't be what cleaned it.
#[test]
fn a_run_s_directory_goes_once_its_output_is_added_and_unbound() {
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
    let runs = |work: &Path| engine_entries(work, STAGING).len();
    let before = world.store.len();
    runtime().block_on(async {
        let engine = world.engine().await;
        let trace = Arc::new(Trace::start());
        let build = engine.build(plan, &trace);
        tokio::pin!(build);
        let retired = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                // a's and b's outputs are in the store, c runs, and at most c's directory and
                // b's, which c may still bind, are left.
                if world.store.len() >= before + 2
                    && !running(&marker).is_empty()
                    && runs(&work) <= 2
                {
                    break;
                }
            }
        })
        .await;
        assert!(
            retired.is_ok(),
            "{} run directories stayed while c ran, a's among them",
            runs(&work)
        );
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
            .build(plan, &Arc::new(Trace::start()))
            .await
            .expect("a build whose units share an output failed");
        let [a, b, c] = &built.units[..] else {
            panic!("three units were planned");
        };
        assert_eq!(a.output, b.output, "the two outputs have one address");
        let nar = |contents: &[u8]| {
            shikumi_derivation::NarNode::regular(false, contents.to_vec())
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
        let built = engine.build(plan.clone(), &trace).await.unwrap();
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
            .build(unpaired, &Arc::new(Trace::start()))
            .await
            .unwrap()
    });
    assert_eq!(
        built.units[0].output, ran_alone.units[0].output,
        "the released metadata isn't what the metadata unit's own program gives"
    );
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
        let built = tokio::time::timeout(Duration::from_secs(60), engine.build(plan, &trace))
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
    runtime().block_on(async {
        let engine = world
            .engine_with(NonZeroUsize::new(1).unwrap(), shikumi_engine::QUEUED)
            .await;
        {
            let trace = Arc::new(Trace::start());
            let build = engine.build(plan, &trace);
            tokio::pin!(build);
            let released = tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    tokio::select! {
                        ended = &mut build => panic!("the build ended by itself: {:?}", ended.map(|b| b.units)),
                        () = tokio::time::sleep(Duration::from_millis(20)) => {}
                    }
                    // the metadata unit's output reaches the store only once it's done.
                    if world.store.len() > 1 && !running(&marker).is_empty() {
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
            engine.build(again, &Arc::new(Trace::start())),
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
            .build(plan.clone(), &Arc::new(Trace::start()))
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
            .build(plan.clone(), &Arc::new(Trace::start()))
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

// a slot's view goes with its build whatever the last program to run in it left there, a directory
// it made unwritable included: an engine that runs for weeks would otherwise keep a view per slot
// for every build.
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
    runtime.block_on(async {
        let engine = world.engine().await;
        engine.build(plan, &Arc::new(Trace::start())).await.unwrap();
    });
    let work = world.work();
    let views = || engine_entries(&work, SLOTS);
    // the views go off the runtime's workers, so the runtime stays up while they do.
    let gone = shikumi_testing::within(Duration::from_secs(5), || views().is_empty());
    assert!(gone, "a slot's view outlived its build: {:?}", views());
    drop(runtime);
}

// a build killed outright leaves its engine's directory behind: its run directories, its slots'
// views and its jobserver. the next engine on the work directory removes those of every engine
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
    let made = |engine: &Path| [engine.join(STAGING).join("0"), engine.join(SLOTS).join("1")];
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
            .build(plan, &Arc::new(Trace::start()))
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
            .build(plan, &Arc::new(Trace::start()))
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
            .build(plan, &Arc::new(Trace::start()))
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
            .build(plan, &Arc::new(Trace::start()))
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
    let unread = shikumi_derivation::NarNode::regular(false, b"unread\n".to_vec())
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

// an engine that ends cleanly leaves nothing of its own in the work directory, its lock included:
// an engine runs once per command, and the work directory outlives thousands of them.
#[test]
fn an_engine_that_ends_cleanly_leaves_nothing_behind() {
    let world = World::new();
    let plan = Arc::new(world.shells(&[("unit", &[], "echo built > $out")]));
    let runtime = runtime();
    runtime.block_on(async {
        let engine = world.engine().await;
        engine.build(plan, &Arc::new(Trace::start())).await.unwrap();
    });
    let work = world.work();
    let left = || -> Vec<PathBuf> {
        let mut left = Vec::new();
        let mut walking = vec![work.clone()];
        while let Some(dir) = walking.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path == work.join("root") || path == work.join("warm") {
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
    // what goes with the engine goes off the runtime's workers.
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
        let (one, two) = tokio::join!(one.build(plan(), &first), two.build(plan(), &second));
        one.expect("the first engine's build failed beside the second's");
        two.expect("the second engine's build failed beside the first's");
    });
}
