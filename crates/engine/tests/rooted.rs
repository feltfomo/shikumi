//! what a build that roots its outputs in a worktree asks the store, and when it opens it. the
//! store is held in memory and on disk, and registers roots as a daemon does.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Work, Writes};
use shikumi_derivation::{NarNode, References, StoreName, StorePath};
use shikumi_engine::{Asked, Choice, Engine, Guard, Input, Plan, Rooting, Unit};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::{Outcome, Trace};
use shikumi_transport::{MemoryStore, Operation};

#[path = "common/config.rs"]
mod config;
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
            StorePath::from_base_name(PROGRAM).map_err(|e| e.to_string())?,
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
    Operation::ALL
        .iter()
        .map(|&operation| (operation, store.calls(operation)))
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
        runtime().block_on(self.running(plan, rooting, trace))
    }

    async fn running(
        &self,
        plan: Sourced,
        rooting: &Rooting,
        trace: &Arc<Trace>,
    ) -> Result<shikumi_engine::Built<shikumi_transport::MemoryHold>, shikumi_engine::EngineError>
    {
        let (engine, _) = Engine::new(
            self.store.clone(),
            self.database.clone(),
            config::config(
                self.store.dir().clone(),
                self.directory.path(),
                NonZeroUsize::new(2).unwrap(),
                Choice::Derivations,
            ),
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

// a build that reaches the store asks it one query. the plan's source, the outputs the walk
// found and the generations' manifests go out together. a no-op through the store roots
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

// every path a build adds to the store has its row first, so a build that dies after any of its
// calls to the store leaves nothing there unrecorded: a source, a `.drv`, an output the daemon
// registered, its re-addressed copy or a generation's manifest. what the store had is no one's row.
#[test]
fn a_build_that_dies_after_any_store_call_leaves_no_path_without_a_row() {
    for calls in 0.. {
        let world = World::new();
        let there = world.store.paths();
        let stopped = world.store.stop_after(calls);
        let plan = Sourced::new(&world.store, 3, "one");
        let trace = Arc::new(Trace::start());
        let finished = runtime().block_on(async {
            tokio::select! {
                built = world.running(plan, &world.rooting, &trace) => {
                    built.unwrap();
                    true
                }
                () = stopped.notified() => false,
            }
        });
        let recorded = world.database.read(shikumi_cache::store_paths).unwrap();
        let added: BTreeSet<StorePath> = world.store.paths().difference(&there).cloned().collect();
        let unrecorded: Vec<_> = added.difference(&recorded).collect();
        assert!(
            unrecorded.is_empty(),
            "a build that died after {calls} store calls left {unrecorded:?} with no row"
        );
        assert!(
            recorded.is_disjoint(&there),
            "a path the store had got a row"
        );
        if finished {
            // a source, three units' `.drv`s, outputs and copies, and a manifest at least.
            assert!(added.len() > 10, "the build added only {added:?}");
            assert_eq!(
                recorded, added,
                "a finished build recorded what it never added"
            );
            return;
        }
    }
}

// a build holds the compile lock over every unit's work, on the derivation executor too, and lets
// it go before it roots anything, so nothing of its own that isn't a compile holds a removal back.
// a build with nothing to run opens no window.
#[test]
fn a_build_s_compile_window_covers_its_units_and_nothing_after() {
    let world = World::new();
    let windows = |trace: Arc<Trace>| {
        let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
        let windows: Vec<(u64, u64)> = finished
            .locks
            .iter()
            .filter(|lock| lock.path().as_str().ends_with("/compile"))
            .map(|lock| {
                (
                    lock.taken_ns(),
                    lock.released_ns().expect("the window closed"),
                )
            })
            .collect();
        (windows, finished.spans)
    };
    let trace = Arc::new(Trace::start());
    drop(
        world
            .traced(Sourced::new(&world.store, 3, "one"), &world.rooting, &trace)
            .unwrap(),
    );
    let (opened, spans) = windows(trace);
    let [(from, until)] = opened[..] else {
        panic!("the build opened {} windows", opened.len());
    };
    let compiles: Vec<_> = spans
        .iter()
        .filter(|span| span.step() == shikumi_trace::Step::Build && span.unit().is_some())
        .collect();
    assert_eq!(compiles.len(), 3);
    for compile in compiles {
        assert!(
            from <= compile.start_ns() && compile.end_ns() <= until,
            "a unit compiled outside the window"
        );
    }
    let rooting = spans
        .iter()
        .find(|span| span.step() == shikumi_trace::Step::Rooting)
        .expect("the build rooted its outputs");
    assert!(
        until <= rooting.start_ns(),
        "the window was open as the build rooted"
    );

    let trace = Arc::new(Trace::start());
    drop(
        world
            .traced(Sourced::new(&world.store, 3, "one"), &world.rooting, &trace)
            .unwrap(),
    );
    assert!(windows(trace).0.is_empty(), "a no-op opened a window");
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

// the worktree's registration lands while the build runs, and the build's roots wait for it. a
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
