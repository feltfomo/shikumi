//! a build that roots its outputs in a worktree, against a store held in memory and on disk that
//! registers roots as a daemon does: what it asks the store, and when it opens it. a no-op whose
//! guards hold opens nothing and asks nothing; any other build opens the store once and asks it
//! one query about the plan's inputs, what the walk found and what the generations name.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Work, Writes};
use shikumi_derivation::{NarNode, References, StoreName, StorePath};
use shikumi_engine::{Asked, Choice, Config, Engine, Guard, Input, Plan, Rooting, Unit};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::{Outcome, Trace};
use shikumi_transport::{MemoryStore, Operation};

#[path = "common/late.rs"]
mod late;
#[path = "common/waited.rs"]
mod waited;

const PROGRAM: &str = "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-program";

/// a chain of units, the first of which reads a source the plan adds.
struct Sourced {
    units: Vec<Unit>,
    inputs: Vec<Input>,
}

impl Sourced {
    fn new(store: &MemoryStore, length: usize, source: &str) -> Self {
        let nar = NarNode::regular(false, source.as_bytes().to_vec())
            .to_nar()
            .unwrap();
        let address = store
            .dir()
            .source_address(
                &StoreName::new("source").unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap();
        let bytes: Arc<[u8]> = nar.bytes.into();
        Self {
            units: (0..length)
                .map(|i| Unit {
                    name: format!("u{i}"),
                    inputs: if i == 0 { Vec::new() } else { vec![i - 1] },
                })
                .collect(),
            inputs: vec![Input::Added {
                address,
                nar_size: bytes.len() as u64,
                nar: Arc::new(move || Box::new(Cursor::new(bytes.clone()))),
                tree: None,
            }],
        }
    }

    fn source(&self) -> &StorePath {
        match &self.inputs[0] {
            Input::Added { address, .. } => address.path(),
            Input::Fetched(_) => unreachable!("the plan adds its one source"),
        }
    }
}

impl Plan for Sourced {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn inputs(&self) -> &[Input] {
        &self.inputs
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
        if unit == 0 {
            action = action.input(self.source().clone());
        }
        for input in inputs {
            action = action.input(input.clone());
        }
        Ok(action)
    }
}

/// what the store was asked, by operation, with how often it was opened.
fn asked(store: &MemoryStore) -> Vec<(Operation, usize)> {
    [
        Operation::AddDerivations,
        Operation::AddSources,
        Operation::Build,
        Operation::Hold,
        Operation::QueryValid,
        Operation::QueryPathInfo,
        Operation::AddRoots,
    ]
    .into_iter()
    .map(|operation| (operation, store.calls(operation)))
    .collect()
}

struct World {
    directory: tempfile::TempDir,
    store: Arc<MemoryStore>,
    database: Database,
    rooting: Rooting,
}

impl World {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let store = Arc::new(MemoryStore::on_disk().unwrap());
        store.insert(
            StorePath::from_base_name(PROGRAM).unwrap(),
            BTreeSet::new(),
            NarNode::regular(true, b"program".to_vec())
                .to_nar()
                .unwrap()
                .bytes,
        );
        let rooting = Rooting {
            registered: shikumi_engine::Registered::done(),
            generations: Generations::for_worktree(
                &directory.path().join("worktree"),
                NonZeroUsize::new(2).unwrap(),
            ),
            cached: true,
            owner: false,
            interrupt: None,
        };
        Self {
            directory,
            store,
            database,
            rooting,
        }
    }

    fn build(
        &self,
        plan: Sourced,
        rooting: &Rooting,
    ) -> shikumi_engine::Built<shikumi_transport::MemoryHold> {
        self.attempt(plan, rooting).unwrap()
    }

    fn attempt(
        &self,
        plan: Sourced,
        rooting: &Rooting,
    ) -> Result<shikumi_engine::Built<shikumi_transport::MemoryHold>, shikumi_engine::EngineError>
    {
        self.traced(plan, rooting, &Arc::new(Trace::start()))
    }

    fn traced(
        &self,
        plan: Sourced,
        rooting: &Rooting,
        trace: &Arc<Trace>,
    ) -> Result<shikumi_engine::Built<shikumi_transport::MemoryHold>, shikumi_engine::EngineError>
    {
        runtime().block_on(async {
            let (engine, _) = Engine::new(
                self.store.clone(),
                self.database.clone(),
                Config {
                    dir: self.store.dir().clone(),
                    work_dir: shikumi_engine::WorkPlace::on_disk(
                        self.directory.path().join("work"),
                    ),
                    slots: NonZeroUsize::new(2).unwrap(),
                    choice: Choice::Derivations,
                    cache: cache_beside(self.directory.path()),
                    sessions: None,
                    machine: None,
                    cores: NonZeroUsize::new(4).unwrap(),
                },
            )
            .await
            .unwrap();
            engine
                .build_rooted(
                    Arc::new(plan),
                    trace,
                    shikumi_trace::Chain::start(),
                    rooting,
                )
                .await
        })
    }
}

// a part of the build that fails while a unit waits on it, here the add of the source the first
// unit reads, stops the build's other parts, and the build returns that failure once every unit's
// task has ended, never finding one still holding the build.
#[test]
fn a_failed_source_add_returns_its_error_once_the_units_waiting_on_it_end() {
    let world = World::new();
    let mut plan = Sourced::new(&world.store, 3, "source");
    let Input::Added { nar, nar_size, .. } = &mut plan.inputs[0] else {
        unreachable!("the plan adds its one source");
    };
    // bytes other than the ones the source's address was computed from, which the store refuses.
    let other: Arc<[u8]> = vec![0; *nar_size as usize].into();
    *nar = Arc::new(move || Box::new(Cursor::new(other.clone())));
    let Err(error) = world.attempt(plan, &world.rooting) else {
        panic!("a source the store refuses failed nothing");
    };
    assert!(
        error
            .to_string()
            .contains("isn't the NAR its address was computed from"),
        "{error}"
    );
}

// a no-op whose guards hold opens no connection and asks the store nothing, and a build that
// ran its units opens the store once. the build before it, with a plan not from a cache, is
// sent to the store by that guard.
#[test]
fn a_guarded_no_op_opens_nothing_and_a_build_opens_the_store_once() {
    let world = World::new();
    let first = world.build(
        Sourced::new(&world.store, 3, "one"),
        &Rooting {
            registered: shikumi_engine::Registered::done(),
            cached: false,
            ..world.rooting.clone()
        },
    );
    assert_eq!(first.asked, Asked::Store(Some(Guard::Plan)));
    assert_eq!(
        world.store.opens(),
        1,
        "a build opened its store more than once"
    );
    assert!(
        first.source_bytes > 0,
        "the engine didn't add the plan's source"
    );
    let rooted = first.rooted_by.written().cloned().unwrap();
    drop(first);
    let before = asked(&world.store);
    let noop = world.build(Sourced::new(&world.store, 3, "one"), &world.rooting);
    assert_eq!(noop.asked, Asked::Guards);
    assert_eq!(world.store.opens(), 1, "a guarded no-op opened its store");
    assert_eq!(
        asked(&world.store),
        before,
        "a guarded no-op asked the store"
    );
    assert_eq!(noop.rooted_by.written(), Some(&rooted));
    assert!(
        noop.units
            .iter()
            .all(|unit| unit.outcome == Outcome::Reused)
    );
}

// a build that reaches the store asks it one query: the plan's source, the outputs the walk
// found and the generations' manifests go out together, and a no-op through the store roots
// from that answer without asking again or adding anything.
#[test]
fn a_no_op_through_the_store_asks_it_once() {
    let world = World::new();
    drop(world.build(Sourced::new(&world.store, 3, "one"), &world.rooting));
    let before = asked(&world.store);
    let unguarded = Rooting {
        registered: shikumi_engine::Registered::done(),
        cached: false,
        ..world.rooting.clone()
    };
    let noop = world.build(Sourced::new(&world.store, 3, "one"), &unguarded);
    assert_eq!(noop.asked, Asked::Store(Some(Guard::Plan)));
    assert!(
        noop.units
            .iter()
            .all(|unit| unit.outcome == Outcome::Reused)
    );
    assert_eq!(noop.source_bytes, 0);
    let after = asked(&world.store);
    let changed: Vec<(Operation, usize)> = before
        .iter()
        .zip(&after)
        .filter(|(before, after)| before != after)
        .map(|(&(operation, before), &(_, after))| (operation, after - before))
        .collect();
    assert_eq!(changed, vec![(Operation::Hold, 1)]);
}

// what a build makes of its hold's answer, a pass over every unit, is a step of its own, so the
// steps after the hold, such as the generation's write, wait on it, and nothing they waited for
// goes unrecorded on the runtime's thread.
#[test]
fn what_follows_the_hold_waits_for_a_step_that_records_the_hold_s_answer() {
    let world = World::new();
    drop(world.build(Sourced::new(&world.store, 3, "one"), &world.rooting));
    let unguarded = Rooting {
        registered: shikumi_engine::Registered::done(),
        cached: false,
        ..world.rooting.clone()
    };
    let trace = Arc::new(Trace::start());
    drop(
        world
            .traced(Sourced::new(&world.store, 3, "one"), &unguarded, &trace)
            .unwrap(),
    );
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let spans = &finished.spans;
    let at = |step: shikumi_trace::Step| {
        spans
            .iter()
            .position(|span| span.step() == step && span.unit().is_none())
            .unwrap_or_else(|| panic!("the build recorded no {step:?} step"))
    };
    let (hold, writing) = (
        at(shikumi_trace::Step::Hold),
        at(shikumi_trace::Step::RootingFiles),
    );
    assert!(
        !spans[writing].after().any(|span| span.index() == hold),
        "the generation's write names the hold itself as what released it, so the work between \
         went unrecorded"
    );
    let answered = waited::on(spans, writing).into_iter().any(|span| {
        spans[span].step() == shikumi_trace::Step::State
            && spans[span].start_ns() >= spans[hold].end_ns()
    });
    assert!(
        answered,
        "the generation's write waits for no state step after the hold"
    );
    assert_eq!(late::far(spans), Vec::new());
}

// a source the store lacks is added by the engine before its unit runs, and only it is sent.
#[test]
fn an_edited_source_is_added_by_the_engine_before_its_unit_runs() {
    let world = World::new();
    drop(world.build(Sourced::new(&world.store, 2, "one"), &world.rooting));
    let edited = Sourced::new(&world.store, 2, "two");
    let source = edited.source().clone();
    assert!(!world.store.holds(&source));
    let built = world.build(edited, &world.rooting);
    assert!(world.store.holds(&source));
    assert!(built.source_bytes > 0);
    assert!(world.store.calls(Operation::AddSources) > 0);
    assert!(
        built
            .units
            .iter()
            .all(|unit| matches!(unit.outcome, Outcome::Ran { .. }))
    );
}

/// a cache for an engine whose work directory is under `base`, beside it.
fn cache_beside(base: &std::path::Path) -> shikumi_engine::Cache {
    shikumi_engine::Cache {
        dir: shikumi_state::CacheDir::new(base.join("cache")),
        handed: shikumi_engine::WorkPlace::on_disk(base.join("handed")),
    }
}

// the worktree's registration lands while the build runs, and the build's roots wait for it: a
// unit runs before it lands, and the generation's write starts only once it has.
#[test]
fn a_build_s_roots_wait_for_its_worktree_s_registration_and_its_units_don_t() {
    let world = World::new();
    let (registering, registered) = shikumi_engine::Registered::pending();
    let rooting = Rooting {
        registered,
        ..world.rooting.clone()
    };
    let landing = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let at = shikumi_trace::monotonic_ns();
        registering.landed(Ok(()));
        at
    });
    let trace = Arc::new(Trace::start());
    drop(
        world
            .traced(Sourced::new(&world.store, 3, "one"), &rooting, &trace)
            .unwrap(),
    );
    let landed = landing.join().unwrap();
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let start = finished.header.started_at_monotonic_ns;
    let at = |span: &shikumi_trace::Span| start + span.start_ns();
    assert!(
        finished
            .spans
            .iter()
            .any(|span| span.unit().is_some() && at(span) < landed),
        "no unit ran before the registration landed"
    );
    let writing = finished
        .spans
        .iter()
        .find(|span| span.step() == shikumi_trace::Step::RootingFiles)
        .expect("the build wrote its generation");
    assert!(
        at(writing) >= landed,
        "the generation's write started before the registration landed"
    );
}

// a registration that fails fails the build before it roots anything.
#[test]
fn a_registration_that_fails_fails_the_build_with_nothing_rooted() {
    let world = World::new();
    let (registering, registered) = shikumi_engine::Registered::pending();
    registering.landed(Err("planted".to_owned()));
    let rooting = Rooting {
        registered,
        ..world.rooting.clone()
    };
    let trace = Arc::new(Trace::start());
    let failed = world
        .traced(Sourced::new(&world.store, 3, "one"), &rooting, &trace)
        .expect_err("a build whose registration failed rooted its outputs");
    assert!(
        matches!(failed, shikumi_engine::EngineError::Registration(ref why) if why == "planted"),
        "{failed}"
    );
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    assert!(
        !finished
            .spans
            .iter()
            .any(|span| span.step() == shikumi_trace::Step::RootingFiles),
        "the build wrote a generation"
    );
}
