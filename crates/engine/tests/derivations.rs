//! the engine driving one derivation per unit against a store held in memory, which builds a
//! derivation by registering its outputs. what the daemon's sandbox does with a unit is checked in
//! the conformance VMs; this checks what the engine pays around each build.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Work};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Plan, Unit};
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::Trace;
use shikumi_transport::{MemoryStore, Operation};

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
