//! the engine driving one derivation per unit against a store held in memory, which builds a
//! derivation by registering its outputs. what the daemon's sandbox does with a unit is checked in
//! the conformance VMs; this checks what the engine pays around each build.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Work};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Plan, Unit};
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::Trace;
use shikumi_transport::{MemoryStore, Operation, Told};

const PROGRAM: &str = "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-program";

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
                work_dir: directory.path().join("work"),
                slots: NonZeroUsize::new(4).unwrap(),
                choice: Choice::Derivations,
                queued: shikumi_engine::QUEUED,
                options: MemoryStore::OPTIONS,
                sessions: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None);
        assert_eq!(engine.executor(), Executor::Derivation);
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(Arc::new(Chain::new(length)), &trace)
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
                work_dir: directory.path().join("work"),
                slots: NonZeroUsize::new(1).unwrap(),
                choice: Choice::Derivations,
                queued: shikumi_engine::QUEUED,
                options: MemoryStore::OPTIONS,
                sessions: None,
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
        let built = engine.build(Arc::new(Chain::new(1)), &trace).await;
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
                work_dir: directory.path().join("work"),
                slots: NonZeroUsize::new(slots).unwrap(),
                choice: Choice::Derivations,
                queued: shikumi_engine::QUEUED,
                options: MemoryStore::OPTIONS,
                sessions: None,
            },
        )
        .await
        .unwrap();
        engine
            .build(Arc::new(Chain::new(3)), &Arc::new(Trace::start()))
            .await
            .unwrap();
    });
    (store.derivation_paths(), store.told())
}

// a derivation's path is its identity in the action index and in every binary cache, so it has to
// be the same on every machine. the cores a build may use differ with the machine and the slots,
// and reach the builder only through what the store is told beside the build: two engines that
// split this machine differently tell their builds different cores and add the same derivations.
#[test]
fn the_cores_a_build_is_told_never_reach_a_derivation_s_hash() {
    let machine = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let (whole, whole_told) = built_with(1, MemoryStore::default());
    let (split, split_told) = built_with(machine.max(2), MemoryStore::default());
    assert_eq!(
        whole, split,
        "a derivation's path changed with the cores it may use"
    );
    let told = |cores: usize| {
        BTreeSet::from([Some(Told {
            cores: NonZeroU32::new(cores as u32).unwrap(),
            // the options are the engine's config's, passed through unchanged.
            options: MemoryStore::OPTIONS,
        })])
    };
    assert_eq!(
        whole_told,
        told(machine),
        "a build wasn't told the machine's cores"
    );
    assert_eq!(
        split_told,
        told(1),
        "a build wasn't told its share of the machine"
    );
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
                work_dir: directory.path().join("work"),
                slots: NonZeroUsize::MIN,
                choice: Choice::Derivations,
                queued: shikumi_engine::QUEUED,
                options: MemoryStore::OPTIONS,
                sessions: None,
            },
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        let output = engine.build(plan.clone(), &trace).await.unwrap().units[0]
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
            engine.confirm(&output, &action, &trace),
            engine.confirm(&output, &action, &trace),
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
