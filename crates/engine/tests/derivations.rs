//! the engine driving one derivation per unit against a store held in memory, which builds a
//! derivation by registering its outputs. what the daemon's sandbox does with a unit is checked in
//! the conformance VMs; this checks what the engine pays around each build.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Work, Writes};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Plan, Unit, WorkPlace};
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::{Step, Trace};
use shikumi_transport::{MemoryStore, Operation, Told};

const PROGRAM: &str = "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-program";

/// the cores every engine here is given, whatever the machine has.
const CORES: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// a chain of units, each taking the one before it, run by a program the store holds.
struct Chain {
    units: Vec<Unit>,
}

impl Chain {
    fn new(length: usize) -> Self {
        Self {
            units: (0..length)
                .map(|i| Unit {
                    name: format!("u{i}"),
                    inputs: if i == 0 { Vec::new() } else { vec![i - 1] },
                })
                .collect(),
        }
    }
}

impl Plan for Chain {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let mut action = Action::new(
            StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            Writes::File,
            "x86_64-linux",
            Program {
                package: StorePath::from_base_name(PROGRAM).map_err(|e| e.to_string())?,
                path: "bin/program".to_owned(),
            },
        );
        for input in inputs {
            action = action.input(input.clone());
        }
        Ok(action)
    }
}

// the cores a build may use reach the engine through its config, read once by whoever starts it:
// an engine given a count no machine has tells its units their share of that count, not of the
// machine's, so nothing in the engine reads the machine for it.
#[test]
fn the_cores_a_build_is_given_are_what_its_units_share() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store,
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: NonZeroUsize::new(2026).unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            engine.cores().get(),
            1013,
            "a unit's share came from the machine's cores, not the 2026 the build was given"
        );
    });
}

/// what a build of a chain this long cost: state writes asked for, and path-info queries sent.
fn cost(length: usize) -> (u64, usize) {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    runtime().block_on(async {
        let (engine, fallback) = Engine::new(
            store.clone(),
            database.clone(),
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(4).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None);
        assert_eq!(engine.executor(), Executor::Derivation);
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(
                Arc::new(Chain::new(length)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert_eq!(built.units.len(), length);
    });
    (database.writes(), store.calls(Operation::QueryPathInfo))
}

// each unit's build is followed by what records it: its output's provenance, its address's and its
// action's entry. each was a transaction of its own, with the output's path info asked for twice,
// and every one of those commits waits for the disk, so a wide build waited on three fsyncs a unit
// in turn behind one lock. a unit takes one of each now, whatever the build around it costs.
#[test]
fn a_derivation_unit_writes_its_state_once_and_asks_for_its_path_info_once() {
    let (short_writes, short_queries) = cost(1);
    let (long_writes, long_queries) = cost(4);
    let writes = (long_writes - short_writes) / 3;
    let queries = (long_queries - short_queries) / 3;
    assert_eq!(writes, 1, "a derivation unit made {writes} state writes");
    assert_eq!(
        queries, 1,
        "a derivation unit asked for its output's path info {queries} times"
    );
}

/// a chain whose unit `at` tells `told` once its synthesis has begun, then holds that synthesis,
/// off the runtime, until whatever `told` wakes says on `holding` that it's under way, so the step
/// after synthesis is ready while it runs, however late that work starts.
struct Telling {
    chain: Chain,
    at: usize,
    told: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    holding: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Plan for Telling {
    fn units(&self) -> &[Unit] {
        self.chain.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        if unit == self.at
            && let Some(told) = self.told.lock().unwrap().take()
        {
            let _ = told.send(());
            self.holding
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(30))
                .map_err(|_| "what synthesis told never said it was under way".to_owned())?;
        }
        self.chain.action(unit, inputs)
    }
}

/// the late steps of a chain's build in the derivation executor. with `blocked`, a task beside the
/// build holds the runtime's one thread for that long once unit 1's synthesis has begun, as work
/// the engine runs there and records no step for would, such as freeing what it no longer reads.
/// the task starts 50 ms after it's told, as a loaded machine can start it, and synthesis waits for
/// it either way.
fn late_steps(blocked: Option<std::time::Duration>) -> Vec<shikumi_trace::Late> {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    let (told, telling) = tokio::sync::oneshot::channel();
    let (under_way, holding) = std::sync::mpsc::channel();
    let plan = Arc::new(Telling {
        chain: Chain::new(3),
        at: 1,
        told: std::sync::Mutex::new(Some(told)),
        holding: std::sync::Mutex::new(holding),
    });
    let trace = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(4).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        let blocking = tokio::spawn(async move {
            if telling.await.is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                let _ = under_way.send(());
                if let Some(blocked) = blocked {
                    std::thread::sleep(blocked);
                }
            }
        });
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        blocking.await.unwrap();
        trace
    });
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    shikumi_trace::late(&finished.spans)
}

// the wait rule is held where the gate runs: work that holds the runtime's thread while a step's
// data is ready shows as that step starting late, named, in a real build's trace. the bound the
// test asks for is far above any scheduling noise, so neither side flakes on a loaded machine: the
// planted wait is caught by tens of milliseconds, and the same build without it has no step that
// late.
#[test]
fn work_holding_the_runtime_while_a_step_could_start_is_named_late() {
    let blocked = std::time::Duration::from_millis(100);
    let far = 50_000_000;
    let late = late_steps(Some(blocked));
    assert!(
        late.iter().any(|late| late.at_ns - late.allowed_ns >= far),
        "a build whose runtime was held for {blocked:?} named no step late: {late:?}"
    );
    let control = late_steps(None);
    assert!(
        control
            .iter()
            .all(|late| late.at_ns - late.allowed_ns < far),
        "a build with nothing holding its runtime named a step late by 50 ms: {control:?}"
    );
}

// a unit's `.drv` between its add and its build, and its output between its build and the read that
// re-addresses it, may be on a connection or in a process that has ended, so only the build's hold
// keeps them from a collection; without it the build fails with a missing derivation or output, as
// the conformance `windows` probe shows on a daemon. a store held in memory roots nothing on its
// own, so a collection at either point takes whatever the build's hold doesn't keep.
#[test]
fn a_collection_between_a_unit_s_steps_takes_nothing_the_unit_needs() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    let built = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(1).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        let building = store.pause(Operation::Build);
        let reading = store.pause(Operation::QueryPathInfo);
        let collector = {
            let store = store.clone();
            tokio::spawn(async move {
                for pause in [building, reading] {
                    pause.entered.notified().await;
                    store.collect_garbage();
                    pause.release.notify_one();
                }
            })
        };
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(
                Arc::new(Chain::new(1)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await;
        // a build that failed at the first window never reaches the second.
        collector.abort();
        built
    });
    assert!(
        built.is_ok(),
        "a collection between a unit's steps broke its build: {:?}",
        built.err()
    );
}

/// the derivations a build of a short chain added on an engine with `slots` slots over `store`,
/// and what its builds were told.
fn built_with(slots: usize, store: MemoryStore) -> (BTreeSet<StorePath>, BTreeSet<Option<Told>>) {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(store);
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(slots).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        engine
            .build(
                Arc::new(Chain::new(3)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
    });
    (store.derivation_paths(), store.told())
}

// a derivation's path is its identity in the action index and in every binary cache, so it has to
// be the same on every machine. the cores a build may use differ with what it's given and its
// slots, and reach the builder only through what the store is told beside the build: two engines
// that split their cores differently tell their builds different cores and add the same
// derivations.
#[test]
fn the_cores_a_build_is_told_never_reach_a_derivation_s_hash() {
    let (whole, whole_told) = built_with(1, MemoryStore::default());
    let (split, split_told) = built_with(CORES.get(), MemoryStore::default());
    assert_eq!(
        whole, split,
        "a derivation's path changed with the cores it may use"
    );
    let told = |cores: usize| {
        BTreeSet::from([Some(Told {
            cores: NonZeroU32::new(cores as u32).unwrap(),
            // the options are the store's, passed through unchanged.
            options: MemoryStore::OPTIONS,
        })])
    };
    assert_eq!(
        whole_told,
        told(CORES.get()),
        "a build wasn't told the cores it was given"
    );
    assert_eq!(
        split_told,
        told(1),
        "a build wasn't told its share of the cores it was given"
    );
}

// an engine reads the client's options once, under the trace of the first build that needs them,
// and serves later builds on it too. a later build under a trace of its own builds a derivation
// with those options, and its trace still finishes: nothing in it waits on a span another trace
// holds.
#[test]
fn a_second_build_on_one_engine_reads_no_span_of_the_first_s_trace() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    let (first, second) = (Arc::new(Trace::start()), Arc::new(Trace::start()));
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::MIN,
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        // a trace numbers its spans from zero, so the first trace's span for the read has to have
        // a number the second's never reaches, or a wait on it would name some other span of the
        // second's and nothing would fail.
        for _ in 0..1000 {
            let now = shikumi_trace::monotonic_ns();
            first.step(
                &mut shikumi_trace::Chain::start(),
                Step::Planning,
                None,
                now,
                now,
            );
        }
        // the second chain's first unit is the first's, reused; its second is built.
        for (length, trace) in [(1, &first), (2, &second)] {
            engine
                .build(
                    Arc::new(Chain::new(length)),
                    trace,
                    shikumi_trace::Chain::start(),
                )
                .await
                .unwrap();
        }
    });
    assert_eq!(
        store.calls(Operation::Build),
        2,
        "the second build built nothing"
    );
    first
        .finish()
        .expect("the first build's trace didn't finish");
    second
        .finish()
        .expect("the second build's trace names a span only the first's holds");
}

// a daemon reached over `ssh-ng` builds on a machine of its own, whose cores this one's count
// says nothing about, so its builds are told nothing and its own settings decide.
#[test]
fn a_build_on_another_machine_is_told_nothing() {
    let store = MemoryStore::default();
    store.elsewhere();
    let (_, told) = built_with(1, store);
    assert_eq!(told, BTreeSet::from([None]));
}

// a confirmation is a derivation build like a unit's, told the same share of the machine's cores,
// so it takes a build slot as a unit does: on one slot, a second confirmation waits while the
// first builds, rather than building beside it on cores nothing counted.
#[test]
fn confirmations_side_by_side_take_a_build_slot_each() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    let plan = Arc::new(Chain::new(1));
    let beside = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::MIN,
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        let output = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap()
            .units[0]
            .output
            .clone();
        let action = plan.action(0, &[]).unwrap();
        let before = store.calls(Operation::Build);
        let building = store.pause(Operation::Build);
        let watching = async {
            building.entered.notified().await;
            // long enough for a second confirmation that took no slot to reach its build.
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let beside = store.calls(Operation::Build) - before;
            building.release.notify_one();
            beside
        };
        let (first, second, beside) = tokio::join!(
            engine.confirm(&output, &action, &trace, shikumi_trace::Chain::start()),
            engine.confirm(&output, &action, &trace, shikumi_trace::Chain::start()),
            watching
        );
        first.unwrap();
        second.unwrap();
        beside
    });
    assert_eq!(
        beside, 1,
        "{beside} confirmations built at once on one slot"
    );
}

/// what a build of a three-unit chain on `store`, with a state database of its own, says it added.
fn added_by(store: &Arc<MemoryStore>) -> Vec<String> {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        engine
            .build(
                Arc::new(Chain::new(3)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        trace.build(shikumi_trace::BuildLine {
            memory: None,
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: None,
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
        });
        Arc::into_inner(trace)
            .unwrap()
            .finish()
            .unwrap()
            .end
            .unwrap()
            .added()
            .to_vec()
    })
}

// a build names only what the store lacked before it: whoever deletes what a job added mustn't
// take a path the store already held. a second build with a state database of its own makes
// every unit again, but its derivations, outputs and their content-addressed copies are there.
#[test]
fn a_path_the_store_already_held_isnt_named_as_added() {
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    let first = added_by(&store);
    assert!(!first.is_empty(), "the first build added nothing");
    assert_eq!(added_by(&store), Vec::<String>::new());
}

/// a cache for an engine whose work directory is under `base`, beside it.
// a derivation whose two builds give different bytes, its first output collected in between, is
// marked by the second, and that build's trace says on the unit's line why it got no cutoff, as the
// build's result does. the unit after it rebuilds, since what it reads changed.
#[test]
fn a_unit_whose_rebuild_gave_other_bytes_says_why_it_got_no_cutoff() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = Arc::new(MemoryStore::default());
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    let plan = Arc::new(Chain::new(2));
    let synthesized = plan
        .action(0, &[])
        .unwrap()
        .derivation(&StoreDir::default())
        .unwrap();
    store.rebuilds_differently(synthesized.path());
    let written = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database.clone(),
            Config {
                dir: StoreDir::default(),
                work_dir: WorkPlace::on_disk(directory.path().join("work")),
                slots: NonZeroUsize::new(4).unwrap(),
                choice: Choice::Derivations,
                cache: cache_beside(directory.path()),
                sessions: None,
                machine: None,
                cores: CORES,
            },
        )
        .await
        .unwrap();
        let first = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let output = first.units[0].output.clone();
        drop(first);
        // the store collects the first output, and the derivation's own, so the next build runs it.
        store.remove(&output);
        for path in synthesized.outputs().values() {
            store.remove(path);
        }
        let trace = Arc::new(Trace::start());
        let second = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert_ne!(
            second.units[0].output, output,
            "the second build gave the first's bytes"
        );
        drop(second);
        drop(engine);
        let finished = Arc::try_unwrap(trace).unwrap().finish().unwrap();
        let mut bytes = Vec::new();
        finished.write(&mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    });
    let lines: Vec<&str> = written
        .lines()
        .filter(|line| line.contains(r#""kind":"unit""#) && line.contains(r#""unit":"u0""#))
        .collect();
    assert!(
        lines.len() == 1 && lines[0].contains(r#""irreproducible":"rebuilt""#),
        "u0's line doesn't say its output differs from an earlier build's: {lines:?}"
    );
}

fn cache_beside(base: &std::path::Path) -> shikumi_engine::Cache {
    shikumi_engine::Cache {
        dir: shikumi_state::CacheDir::new(base.join("cache")),
        handed: shikumi_engine::WorkPlace::on_disk(base.join("handed")),
    }
}
