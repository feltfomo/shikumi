//! the engine driving the owned sandbox, against a store held in memory: the schedule, reuse,
//! early cutoff, cancellation and the fallback's report. what a daemon's sandbox gives a
//! derivation, and confirmation, are checked in the conformance VMs.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use shikumi_action::{Action, Family, Program, Template, Work};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, EngineError, Executor, Plan, Unit};
use shikumi_state::{Database, Provenance};
use shikumi_testing::{assert_all_gone, busybox, running, runtime};
use shikumi_trace::{Line, Outcome, Step, Trace};
use shikumi_transport::{MemoryStore, StoreTransport};

fn busybox_package(dir: &StoreDir) -> StorePath {
    let package = shikumi_testing::busybox_package();
    dir.parse(&package.to_string_lossy())
        .expect("busybox is in the store")
}

/// a plan of shell units: each runs `script` with busybox, where `$out` is its output and
/// `{input}` the output of its first input.
struct Shells {
    units: Vec<Unit>,
    scripts: Vec<String>,
    package: StorePath,
}

impl Shells {
    fn new(units: &[(&str, &[usize], &str)]) -> Self {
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
            package: busybox_package(&StoreDir::default()),
        }
    }
}

impl Plan for Shells {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let dir = StoreDir::default();
        let bb = busybox().to_string_lossy().into_owned();
        let mut script = self.scripts[unit].replace("{bb}", &bb);
        if let Some(input) = inputs.first() {
            script = script.replace("{input}", &dir.display(input));
        }
        let mut action = Action::new(
            StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            "x86_64-linux",
            Program {
                package: self.package.clone(),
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
    store: Arc<MemoryStore>,
    database: Database,
}

impl World {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let store = Arc::new(MemoryStore::default());
        // the store knows busybox as it would a toolchain: valid, referring to nothing.
        store.insert(
            busybox_package(&StoreDir::default()),
            BTreeSet::new(),
            b"busybox".to_vec(),
        );
        Self {
            directory,
            store,
            database,
        }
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
            self.store.clone(),
            self.database.clone(),
            Config {
                dir: StoreDir::default(),
                work_dir: self.work(),
                slots,
                choice: Choice::Edit,
                queued,
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        assert_eq!(engine.executor(), Executor::OwnedSandbox);
        engine
    }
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
    let plan = Arc::new(Shells::new(&[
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
                    executor: Executor::OwnedSandbox,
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
    let plan = Arc::new(Shells::new(&[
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
    let plan = Arc::new(Shells::new(&[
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
            !world.store.holds(&busybox_package(&StoreDir::default())),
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
    let plan = Arc::new(Shells::new(&[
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

// a unit's output waits in memory, its whole NAR, until the store has taken it. when the store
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
    let plan = Arc::new(Shells::new(&units));
    let paused = world.store.pause(shikumi_transport::Operation::AddSources);
    let staging = world.work().join("staging");
    let runs = || std::fs::read_dir(&staging).map_or(0, |dir| dir.count());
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

// early cutoff: a changed unit whose bytes come out the same lands on the address it had, so its
// dependent's action is the one already built, and the dependent is reused.
#[test]
fn a_changed_unit_with_the_same_bytes_stops_the_rebuild_there() {
    let world = World::new();
    let first = Arc::new(Shells::new(&[
        ("a", &[], "echo same > $out"),
        ("b", &[0], "{bb} cat {input} > $out; echo b >> $out"),
    ]));
    let changed = Arc::new(Shells::new(&[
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

/// a store path this test didn't declare, from the environment it runs in.
fn undeclared_store_path() -> String {
    std::env::var("PATH")
        .unwrap()
        .split(':')
        .find(|entry| entry.starts_with("/nix/store/") && Path::new(entry).exists())
        .expect("the test runs with a store path on its PATH")
        .to_owned()
}

// the owned sandbox's invariant, through the engine: a unit that reads a store path it didn't
// declare fails, since only its declared inputs' closure is there to read.
#[test]
fn a_unit_that_reads_an_undeclared_store_path_fails() {
    let world = World::new();
    let undeclared = undeclared_store_path();
    let plan = Arc::new(Shells::new(&[(
        "reader",
        &[],
        &format!("{{bb}} ls {undeclared} > $out"),
    )]));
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
    let plan = Arc::new(Shells::new(&[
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
    // SAFETY: unshare is a system call, and nothing else runs between the fork and the exec.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            if libc::unshare(libc::CLONE_NEWUSER) == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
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
    let plan = Arc::new(Shells::new(&[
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

// a build's disk holds what its units in flight need, not every output it has made: once a's
// output is in the store and nothing binds it from its run's directory, that directory goes, while
// the build still runs. here c never ends, so the build can't be what cleaned it.
#[test]
fn a_run_s_directory_goes_once_its_output_is_added_and_unbound() {
    let world = World::new();
    let marker = format!("shikumi-engine-staging-{}", std::process::id());
    let plan = Arc::new(Shells::new(&[
        ("a", &[], "echo a > $out"),
        ("b", &[0], "{bb} cat {input} > $out"),
        (
            "c",
            &[1],
            &format!("{}={marker} {{bb}} sleep 1000", shikumi_testing::MARKER),
        ),
    ]));
    let staging = world.work().join("staging");
    let runs = |staging: &Path| std::fs::read_dir(staging).map_or(0, Iterator::count);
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
                    && runs(&staging) <= 2
                {
                    break;
                }
            }
        })
        .await;
        assert!(
            retired.is_ok(),
            "{} run directories stayed while c ran, a's among them",
            runs(&staging)
        );
    });
    assert_all_gone(&marker);
}
