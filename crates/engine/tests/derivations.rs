//! the engine driving one derivation per unit against a store held in memory, which builds a
//! derivation by registering its outputs. it checks what the engine pays around each build, what
//! vouches for an output, and what a derivation's hash rests on. what the daemon's sandbox does
//! with a unit is checked in the conformance VMs.

use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Work, Writes};
use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Executor, Node, Plan, Unit};
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::{Step, Trace};
use shikumi_transport::{MemoryStore, Operation, Told};

#[path = "common/config.rs"]
mod config;

use config::{CORES, config};

const PROGRAM: &str = "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-program";

/// a store holding the program every unit here runs.
fn holding_program() -> Arc<MemoryStore> {
    with_program(MemoryStore::default())
}

/// `store`, holding the program every unit here runs too.
fn with_program(store: MemoryStore) -> Arc<MemoryStore> {
    store.insert(
        StorePath::from_base_name(PROGRAM).unwrap(),
        BTreeSet::new(),
        b"program".to_vec(),
    );
    Arc::new(store)
}

/// units run by a program the store holds, in a chain or a fan.
struct Graph {
    units: Vec<Unit>,
}

impl Graph {
    /// `length` units, each taking the one before it.
    fn chain(length: usize) -> Self {
        Self {
            units: (0..length)
                .map(|i| Unit {
                    name: format!("u{i}"),
                    inputs: if i == 0 { Vec::new() } else { vec![i - 1] },
                })
                .collect(),
        }
    }

    /// `width` units that take nothing, all ready as the build starts.
    fn wave(width: usize) -> Self {
        Self {
            units: (0..width)
                .map(|i| Unit {
                    name: format!("u{i}"),
                    inputs: Vec::new(),
                })
                .collect(),
        }
    }

    /// a unit, then `width` units that each take it alone, all ready once it's done.
    fn fan(width: usize) -> Self {
        Self {
            units: (0..=width)
                .map(|i| Unit {
                    name: format!("u{i}"),
                    inputs: if i == 0 { Vec::new() } else { vec![0] },
                })
                .collect(),
        }
    }
}

impl Plan for Graph {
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
            StorePath::from_base_name(PROGRAM).map_err(|e| e.to_string())?,
        );
        for input in inputs {
            action = action.input(input.clone());
        }
        Ok(action)
    }
}

// the cores a build may use reach the engine through its config, read once by whoever starts it.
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
                cores: NonZeroUsize::new(2026).unwrap(),
                ..config(
                    StoreDir::default(),
                    directory.path(),
                    NonZeroUsize::new(2).unwrap(),
                    Choice::Derivations,
                )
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

/// what a build of a chain this long cost, in state writes asked for and path-info queries sent.
fn cost(length: usize) -> (u64, usize) {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    runtime().block_on(async {
        let (engine, fallback) = Engine::new(
            store.clone(),
            database.clone(),
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::new(4).unwrap(),
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        assert_eq!(fallback, None);
        assert_eq!(engine.executor(), Executor::Derivation);
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(
                Arc::new(Graph::chain(length)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert_eq!(built.units.len(), length);
    });
    (database.writes(), store.calls(Operation::QueryPathInfo))
}

// a unit's `.drv` and output are recorded as store paths before the `.drv` is added. its output's
// provenance, its address's entry, its action's entry and its copy's record are written before the
// copy is. every commit waits for the disk behind one lock, so a unit makes those two and one
// path-info query, whatever the build around it costs.
#[test]
fn a_derivation_unit_commits_once_before_each_add_and_asks_for_its_path_info_once() {
    let (short_writes, short_queries) = cost(1);
    let (long_writes, long_queries) = cost(4);
    let writes = (long_writes - short_writes) / 3;
    let queries = (long_queries - short_queries) / 3;
    assert_eq!(writes, 2, "a derivation unit made {writes} state writes");
    assert_eq!(
        queries, 1,
        "a derivation unit asked for its output's path info {queries} times"
    );
}

/// a fan whose units after the first tell `told` once the first of their syntheses has begun,
/// then each hold that synthesis, off the runtime, until whatever `told` wakes says through
/// `began` that its hold is under way, so every one of their next steps is ready while it runs.
struct Telling {
    graph: Graph,
    told: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
    began: Began,
}

/// set once a hold is under way, for syntheses on the pool to wait on.
#[derive(Default)]
struct Began {
    under_way: std::sync::Mutex<bool>,
    said: std::sync::Condvar,
}

impl Began {
    fn say(&self) {
        *self.under_way.lock().unwrap() = true;
        self.said.notify_all();
    }

    fn wait(&self) -> Result<(), String> {
        let (under_way, waited) = self
            .said
            .wait_timeout_while(
                self.under_way.lock().unwrap(),
                std::time::Duration::from_secs(30),
                |under_way| !*under_way,
            )
            .unwrap();
        drop(under_way);
        match waited.timed_out() {
            true => Err("what synthesis told never said its hold was under way".to_owned()),
            false => Ok(()),
        }
    }
}

impl Plan for Telling {
    fn units(&self) -> &[Unit] {
        self.graph.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        if unit > 0 {
            if let Some(told) = self.told.lock().unwrap().take() {
                let _ = told.send(());
            }
            self.began.wait()?;
        }
        self.graph.action(unit, inputs)
    }
}

/// the workers of every runtime a test here builds as a build's, whatever the machine has.
const WORKERS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// how many units after the first a fan here has, each ready at once.
const WIDTH: usize = 6;

/// the runtime's workers as its park and unpark hooks see them, for holding every one at once. a
/// parked worker runs no task until its unpark hook returns, so a worker held there is held
/// without any task having to be scheduled onto it, and nothing it queues can be stranded.
#[derive(Default)]
struct Holding {
    state: std::sync::Mutex<Held>,
    changed: std::sync::Condvar,
}

#[derive(Default)]
struct Held {
    /// the workers parked now, whose park hook ran and whose unpark hook hasn't since.
    parked: std::collections::HashSet<std::thread::ThreadId>,
    /// the workers waiting in their unpark hook for the hold to begin.
    waiting: std::collections::HashSet<std::thread::ThreadId>,
    /// set once the hold is asked for. every unpark from then waits for it to begin.
    armed: bool,
    /// when the hold ends, set as it begins. every unpark before then lasts until then.
    until: Option<std::time::Instant>,
}

impl Holding {
    fn parked(&self) {
        let mut state = self.state.lock().unwrap();
        state.parked.insert(std::thread::current().id());
        self.changed.notify_all();
    }

    fn unparked(&self) {
        let here = std::thread::current().id();
        let mut state = self.state.lock().unwrap();
        state.parked.remove(&here);
        if state.armed && state.until.is_none() {
            state.waiting.insert(here);
            self.changed.notify_all();
            state = self
                .changed
                .wait_while(state, |state| state.until.is_none())
                .unwrap();
            state.waiting.remove(&here);
        }
        let until = state.until;
        drop(state);
        if let Some(wait) =
            until.and_then(|until| until.checked_duration_since(std::time::Instant::now()))
        {
            std::thread::sleep(wait);
        }
    }

    /// arms the hold, waits until each of the runtime's `workers` is parked or waiting in its
    /// unpark hook, so none can run a task before its hook returns, then holds them all for
    /// `held` from now.
    fn hold(&self, workers: usize, held: std::time::Duration) {
        let mut state = self.state.lock().unwrap();
        state.armed = true;
        state = self
            .changed
            .wait_while(state, |state| {
                state.parked.len() + state.waiting.len() < workers
            })
            .unwrap();
        state.until = Some(std::time::Instant::now() + held);
        self.changed.notify_all();
    }
}

/// which of a runtime's workers a test holds.
#[derive(Clone, Copy)]
enum Hold {
    /// every worker, from its next unpark, as the machine stalling them all would.
    Every,
    /// the one that polls a task spawned for it, inside that poll, as a poll the engine made
    /// without a step would. the task is spawned from off the runtime, so nothing queues behind
    /// the worker that takes it.
    One,
}

/// the late steps of a fan's build in the derivation executor, on a runtime built as a build's
/// with `workers` workers, with `hold`'s workers held for `held` once the fan's units' syntheses
/// have begun. the syntheses go on once the hold has begun, so each of their next steps is ready
/// while it lasts. beside them, for a failure to name, it returns which worker [`Hold::One`] held
/// and from when, and each late step's worker's wake and held lines over its stretch.
fn late_steps(
    workers: NonZeroUsize,
    hold: Hold,
    held: std::time::Duration,
) -> (Vec<shikumi_trace::Late>, String) {
    let held_on: Arc<std::sync::Mutex<HeldOn>> = Arc::default();
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let (told, telling) = std::sync::mpsc::channel();
    let plan = Arc::new(Telling {
        graph: Graph::fan(WIDTH),
        told: std::sync::Mutex::new(Some(told)),
        began: Began::default(),
    });
    let holding = Arc::new(Holding::default());
    let (parking, unparking) = (Arc::clone(&holding), Arc::clone(&holding));
    let runtime = shikumi_parallel::runtime(workers, move |builder| {
        shikumi_trace::watch_wakes_then(
            builder,
            move || parking.parked(),
            move || unparking.unparked(),
        )
    })
    .unwrap();
    // the hold is made off the runtime, so nothing that makes it waits for a worker.
    let holder = std::thread::spawn({
        let (plan, handle) = (Arc::clone(&plan), runtime.handle().clone());
        let (held_on, building) = (Arc::clone(&held_on), Arc::clone(&store));
        move || {
            if telling.recv().is_err() {
                return;
            }
            match hold {
                Hold::Every => {
                    holding.hold(workers.get(), held);
                    plan.began.say();
                }
                // the one worker is held until every unit of the fan has asked the store to build
                // it, so a unit's step queued behind it would never be asked for, and the test
                // would hang to its deadline rather than pass.
                Hold::One => drop(handle.spawn(async move {
                    *held_on.lock().unwrap() = Some((
                        shikumi_parallel::sched::thread_id(),
                        shikumi_trace::monotonic_ns(),
                    ));
                    plan.began.say();
                    while building.calls(Operation::Build) < WIDTH + 1 {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                })),
            }
        }
    });
    let built = runtime.spawn(async move {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::new(WIDTH).unwrap(),
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        // the trace starts as the build does, so the engine's own start isn't a step's wait.
        let trace = Arc::new(Trace::start());
        let waking = trace.waking();
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        (trace, waking)
    });
    let (trace, waking) = runtime.block_on(built).unwrap();
    waking.settle();
    holder.join().unwrap();
    let finished = alone(trace, &runtime).finish().unwrap();
    let late = shikumi_trace::late(&finished.spans, &finished.wakes);
    let record = record(&finished, &late, *held_on.lock().unwrap());
    (late, record)
}

/// `trace`, once nothing but this holds it, which is so once its build has returned and its waking
/// guard is settled. a holder left past that is work outliving its owner, the build's or the
/// guard's hooks. the failure says how many hold it, what was still running on the runtime and its
/// pools, and when the last of them let go.
fn alone(trace: Arc<Trace>, runtime: &tokio::runtime::Runtime) -> Trace {
    let trace = match Arc::try_unwrap(trace) {
        Ok(trace) => return trace,
        Err(trace) => trace,
    };
    let holders = Arc::strong_count(&trace);
    let metrics = runtime.metrics();
    let running = format!(
        "{} tasks alive, {} of {} blocking threads busy, threads {:?}",
        metrics.num_alive_tasks(),
        metrics
            .num_blocking_threads()
            .saturating_sub(metrics.num_idle_blocking_threads()),
        metrics.num_blocking_threads(),
        shikumi_parallel::thread::counts(),
    );
    let from = std::time::Instant::now();
    let let_go = loop {
        if Arc::strong_count(&trace) == 1 {
            break Some(from.elapsed());
        }
        if from.elapsed() > std::time::Duration::from_secs(2) {
            break None;
        }
        std::thread::yield_now();
    };
    panic!(
        "the build's trace was held {} times after the build returned; {running}; the last \
         other holder let go after {let_go:?}",
        holders - 1
    );
}

/// the worker [`Hold::One`] held, as the trace's counters name a thread, and when its hold began
/// on the monotonic clock. it's none until it begins.
type HeldOn = Option<(Option<u32>, u64)>;

/// what names a failure of a run whose hold, if one worker's, began at `held_on` on its worker.
/// it gives the hold, then each late step with its worker's wakes and every worker's held polls
/// over its stretch, so it says whether the step waited behind the held worker or somewhere
/// else. each step also comes with the reasons that set when it was allowed and its own task's
/// spans over the stretch, so it says what the step waited on.
fn record(
    finished: &shikumi_trace::Finished,
    late: &[shikumi_trace::Late],
    held_on: HeldOn,
) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let start = finished.header.started_at_monotonic_ns;
    let mut out = match held_on {
        Some((worker, at)) => format!(
            "the hold was on worker {worker:?}, from {:.3} ms",
            ms(at.saturating_sub(start))
        ),
        None => "no one worker was held".to_owned(),
    };
    for late in late {
        let over = |at: u64| late.allowed_ns <= at && at <= late.at_ns;
        let wakes: Vec<String> = finished
            .wakes
            .iter()
            .filter(|wake| wake.counters.and_then(|counters| counters.thread) == late.worker)
            .filter(|wake| over(wake.at_ns))
            .map(|wake| {
                format!(
                    "{:.3} ms {:?} by {:?}",
                    ms(wake.at_ns),
                    wake.source,
                    wake.by
                )
            })
            .collect();
        let held: Vec<String> = finished
            .waits
            .iter()
            .filter(|wait| wait.kind() == shikumi_trace::WaitKind::Held)
            .filter(|wait| wait.began_ns() <= late.at_ns && late.allowed_ns <= wait.ended_ns())
            .map(|wait| {
                format!(
                    "{:.3}-{:.3} ms on worker {:?} from {:?}",
                    ms(wait.began_ns()),
                    ms(wait.ended_ns()),
                    wait.thread(),
                    wait.site()
                )
            })
            .collect();
        let span = &finished.spans[late.span.index()];
        let said = |other: &shikumi_trace::Span| {
            format!(
                "{} of {:?} {:.3}-{:.3} ms, task {:?}, thread {:?}",
                other.step().as_str(),
                other.unit().map(|unit| unit.as_str()),
                ms(other.start_ns()),
                ms(other.end_ns()),
                other.task(),
                other.thread()
            )
        };
        let reasons: Vec<String> = span
            .released()
            .iter()
            .map(|release| match release {
                shikumi_trace::Release::After { span } => {
                    format!("after {}", said(&finished.spans[span.index()]))
                }
                other => format!("{other:?}"),
            })
            .collect();
        // what the step's own task recorded over the stretch. none means it awaited something
        // the trace doesn't name.
        let task_spans: Vec<String> = finished
            .spans
            .iter()
            .filter(|other| span.task().is_some() && other.task() == span.task())
            .filter(|other| over(other.end_ns()) || over(other.start_ns()))
            .map(said)
            .collect();
        out.push_str(&format!(
            "\n{} of {:?} on worker {:?}, allowed {:.3} ms, at {:.3} ms; its worker's wakes over \
             it: {wakes:?}; every worker's held polls over it: {held:?}; its reasons: {reasons:?}; its task {:?}'s \
             spans over it: {task_spans:?}",
            late.step.as_str(),
            late.unit.as_ref().map(|unit| unit.as_str()),
            late.worker,
            ms(late.allowed_ns),
            ms(late.at_ns),
            span.task()
        ));
    }
    out
}

// a build's steps run on several workers, so while one worker is held, every ready step not
// queued behind it starts on the others, and a fan's build finishes.
#[test]
fn work_holding_one_worker_keeps_no_ready_step_waiting() {
    let (_, record) = late_steps(WORKERS, Hold::One, std::time::Duration::ZERO);
    assert!(
        record.starts_with("the hold was on worker"),
        "no worker was held: {record}"
    );
}

// the wait rule is held where the gate runs. every worker held while a step's data is ready shows
// as that step starting late, named, in a real build's trace. the bound the test asks for is far
// above any scheduling noise.
#[test]
fn work_holding_every_worker_while_a_step_could_start_is_named_late() {
    let held = std::time::Duration::from_millis(100);
    let far = 50_000_000;
    let (late, _) = late_steps(WORKERS, Hold::Every, held);
    assert!(
        late.iter().any(|late| late.at_ns - late.allowed_ns >= far),
        "a build whose {WORKERS} workers were all held for {held:?} named no step late: {late:?}"
    );
}

// a build starts its units' blocking threads inside its set-up, and set-up's end lets its first
// unit start. a slow start of those threads is set-up's time, never a unit's lateness that
// nothing names.
#[test]
fn a_slow_start_of_the_blocking_pool_makes_no_unit_start_late() {
    let slow = std::time::Duration::from_millis(100);
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let came_up = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (starting, coming_up) = (Arc::clone(&armed), Arc::clone(&came_up));
    let runtime = shikumi_parallel::runtime(WORKERS, move |builder| {
        builder.on_thread_start(move || {
            if starting.load(std::sync::atomic::Ordering::Relaxed) {
                std::thread::sleep(slow);
                coming_up
                    .lock()
                    .unwrap()
                    .push(shikumi_parallel::monotonic_ns());
            }
        })
    })
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let trace = runtime.block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        armed.store(true, std::sync::atomic::Ordering::Relaxed);
        engine
            .build(
                Arc::new(Graph::chain(1)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        trace
    });
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let at = |ns: u64| finished.header.started_at_monotonic_ns + ns;
    let first_up = came_up.lock().unwrap().iter().copied().min();
    let set_up: Vec<&shikumi_trace::Span> = finished
        .spans
        .iter()
        .filter(|span| span.step() == shikumi_trace::Step::RunSetup)
        .collect();
    let [set_up] = set_up[..] else {
        panic!("the build didn't set its run up once: {set_up:?}");
    };
    assert!(
        first_up.is_some_and(|up| at(set_up.start_ns()) <= up && up <= at(set_up.end_ns())),
        "set-up ran from {} to {}, and the pool's first slow thread came up at {first_up:?}, \
         outside it",
        at(set_up.start_ns()),
        at(set_up.end_ns())
    );
    let early: Vec<&shikumi_trace::Span> = finished
        .spans
        .iter()
        .filter(|span| {
            span.step() == shikumi_trace::Step::Build && span.start_ns() < set_up.end_ns()
        })
        .collect();
    assert!(
        early.is_empty(),
        "a unit's build started before set-up ended, while the pool's threads came up: {early:?}"
    );
}

// a ready unit whose first act is admission is asked for by the run itself, in the poll that
// found it ready. the ask comes after its gathering and before its task is spawned, so no ask
// waits for a task to be made. every unit of this wave is of that kind, since the walk finds
// nothing for its action and it has no partner to wait on.
#[test]
fn a_wave_s_units_are_asked_for_by_the_run_before_their_tasks() {
    const WIDTH: usize = 3000;
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let runtime = shikumi_parallel::runtime(CORES, shikumi_trace::watch_wakes).unwrap();
    let built = runtime.spawn(async move {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                CORES,
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        let waking = trace.waking();
        // watched as the command's build is, so the run's polls are numbered on its units' lines.
        trace
            .watched(engine.build(
                Arc::new(Graph::wave(WIDTH)),
                &trace,
                shikumi_trace::Chain::start(),
            ))
            .await
            .unwrap();
        (trace, waking)
    });
    let (trace, waking) = runtime.block_on(built).unwrap();
    waking.settle();
    let finished = alone(trace, &runtime).finish().unwrap();
    // each unit's admission ask, as the span it released says it queued.
    let asks: std::collections::HashMap<&str, u64> = finished
        .spans
        .iter()
        .filter_map(|span| {
            let asked = span.released().iter().find_map(|release| match *release {
                shikumi_trace::Release::Queued {
                    resource: shikumi_trace::Resource::Admission,
                    asked_ns,
                    ..
                } => Some(asked_ns),
                _ => None,
            })?;
            Some((span.unit()?.as_str(), asked))
        })
        .collect();
    let misplaced: Vec<String> = finished
        .units
        .iter()
        .filter_map(|line| {
            let started = line.started?;
            let asked = asks.get(line.unit.as_str()).copied();
            let in_its_run = asked.is_some_and(|asked| {
                started.gathering.end_ns <= asked && asked <= started.spawning.start_ns
            });
            (!in_its_run).then(|| format!("{}: asked {asked:?}, started {started:?}", line.unit))
        })
        .collect();
    assert!(
        misplaced.is_empty(),
        "{} of {WIDTH} units' asks weren't made by the run between their gathering and their \
         task's spawn, the first: {:?}",
        misplaced.len(),
        misplaced.first()
    );
}

// a unit's `.drv` between its add and its build, and its output between its build and the read that
// re-addresses it, may be on a connection or in a process that has ended, so only the build's hold
// keeps them from a collection. without it the build fails with a missing derivation or output, as
// the conformance `windows` probe shows on a daemon. a store held in memory roots nothing on its
// own, so a collection at either point takes whatever the build's hold doesn't keep.
#[test]
fn a_collection_between_a_unit_s_steps_takes_nothing_the_unit_needs() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let built = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            ),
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
                Arc::new(Graph::chain(1)),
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
    let store = with_program(store);
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::new(slots).unwrap(),
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        engine
            .build(
                Arc::new(Graph::chain(3)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
    });
    (store.derivation_paths(), store.told())
}

/// what one build of a chain came to in a database of its own: each unit's origin, whether its
/// output's record says built, and what the build warned of.
struct Vouched {
    origins: Vec<shikumi_state::Origin>,
    built: Vec<bool>,
    warnings: Vec<String>,
}

/// a chain of two units built from `store`.
fn vouched(store: &Arc<MemoryStore>) -> Vouched {
    vouched_chain(store, 2)
}

fn vouched_chain(store: &Arc<MemoryStore>, length: usize) -> Vouched {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let plan = Arc::new(Graph::chain(length));
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database.clone(),
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        let outputs: Vec<StorePath> = built.units.iter().map(|unit| unit.output.clone()).collect();
        let drvs: Vec<StorePath> = (0..length)
            .map(|unit| {
                let action = plan.action(unit, &outputs[unit.saturating_sub(1)..unit]);
                let drv = action.unwrap().derivation(&StoreDir::default()).unwrap();
                drv.path().clone()
            })
            .collect();
        let (origins, records) = database
            .read(|read| Ok((read.origins(&drvs)?, read.outputs(&outputs)?)))
            .unwrap();
        Vouched {
            origins: drvs.iter().map(|drv| origins[drv]).collect(),
            built: outputs
                .iter()
                .map(|output| records[output].facts.provenance == shikumi_state::Provenance::Built)
                .collect(),
            warnings: built.warnings,
        }
    })
}

/// a word naming one difference, at `at`.
fn unlike(at: &str) -> String {
    shikumi_witness::line(&[(shikumi_witness::Unlike::Mount, at.to_owned())], &[])
}

// a unit the store built, whose build said it was sandboxed, is built here, and so is what's built
// from it.
#[test]
fn a_sandboxed_build_s_output_is_built_here() {
    use shikumi_state::Origin::Here;
    let vouched = vouched(&holding_program());
    assert_eq!(vouched.origins, [Here, Here]);
    assert_eq!(vouched.built, [true, true]);
    assert_eq!(vouched.warnings, Vec::<String>::new());
}

// a build that could see past its sandbox, one that said nothing or spoke a version this Shikumi
// doesn't read, and one the store never ran for this request each leave their outputs asserted. the
// build says so once, with the reason and what ends it.
#[test]
fn a_build_that_does_not_vouch_for_itself_leaves_its_output_asserted() {
    use shikumi_state::Origin::Asserted;
    let seeing = holding_program();
    seeing.says(Some(&unlike("/etc/planted")));
    let silent = holding_program();
    silent.says(None);
    let later = holding_program();
    later.says(Some(
        &shikumi_witness::line(&[], &[]).replace("\"minor\":0", "\"minor\":7"),
    ));
    let had = holding_program();
    vouched(&had);
    for (store, why) in [
        (
            &later,
            "in version 1.7, and this Shikumi reads 1.0. nothing here is wrong with them. to share \
             them, build with a toolchain and a Shikumi of one release",
        ),
        (&seeing, "/etc/planted was mounted in it"),
        (&silent, "its build said nothing of what it could see"),
        (&had, "the store had it already"),
    ] {
        let vouched = vouched(store);
        assert_eq!(vouched.origins, [Asserted, Asserted], "{why}");
        assert_eq!(vouched.built, [false, false], "{why}");
        assert!(
            matches!(&vouched.warnings[..], [one] if one.contains(why)
                && one.starts_with("the outputs of u0 and 1 other unit can't be shared yet")),
            "{:?}",
            vouched.warnings
        );
    }
}

// a unit whose own build vouches for it, over an output that can't be shared yet, can't be shared
// either, and is counted with it. where the build found that output, it's what the warning names.
#[test]
fn an_output_built_from_an_asserted_one_is_counted_too() {
    use shikumi_state::Origin::Asserted;
    let store = holding_program();
    vouched_chain(&store, 1);
    let vouched = vouched(&store);
    assert_eq!(vouched.origins, [Asserted, Asserted]);
    assert!(
        matches!(&vouched.warnings[..], [one]
            if one.starts_with("the outputs of u0 and 1 other unit can't be shared yet: the store")
                && one.ends_with("to share them, confirm each one a push names, which builds it again")),
        "{:?}",
        vouched.warnings
    );
}

/// a chain of three whose second unit is a node naming the first's output, so the third reads that
/// output only through it.
struct Through {
    graph: Graph,
    /// what the node was given to list.
    listed: std::sync::Mutex<Vec<StorePath>>,
}

impl Through {
    fn chain() -> Self {
        Self {
            graph: Graph::chain(3),
            listed: std::sync::Mutex::default(),
        }
    }
}

impl Plan for Through {
    fn units(&self) -> &[Unit] {
        self.graph.units()
    }

    fn node(&self, unit: usize, inputs: &[StorePath]) -> Result<Option<Node>, String> {
        if unit != 1 {
            return Ok(None);
        }
        self.listed.lock().unwrap().extend_from_slice(inputs);
        Ok(Some(Node {
            text: StoreDir::default().display(&inputs[0]),
            others: inputs.to_vec(),
            ..Node::default()
        }))
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.graph.action(unit, inputs)
    }
}

// a node counts as the outputs it lists. no action made it, so where one of those can't be shared,
// it's a unit reading the node that rests on it, in a build and in that unit's confirmation.
#[test]
fn a_unit_rests_on_what_the_nodes_it_reads_list() {
    use shikumi_state::{Confirmation, Provenance::Asserted, Provenance::Built};
    let build = |store: Arc<MemoryStore>| {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let plan = Arc::new(Through::chain());
        runtime().block_on(async {
            let config = config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            );
            let (engine, _) = Engine::new(store, database.clone(), config).await.unwrap();
            let trace = Arc::new(Trace::start());
            let built = engine
                .build(plan.clone(), &trace, shikumi_trace::Chain::start())
                .await
                .unwrap();
            let output = built.units[2].output.clone();
            let recorded = database
                .read(|read| read.outputs([&output]))
                .unwrap()
                .remove(&output);
            let action = plan.action(2, &[built.units[1].output.clone()]).unwrap();
            let (confirmed, _) = engine
                .confirm(&output, &action, &[], &trace, shikumi_trace::Chain::start())
                .await
                .unwrap();
            (recorded.unwrap().facts.provenance, confirmed)
        })
    };
    assert_eq!(
        build(holding_program()),
        (Built, Confirmation::AlreadyBuilt)
    );
    let had = holding_program();
    vouched_chain(&had, 1);
    let (recorded, confirmed) = build(had);
    assert_eq!(recorded, Asserted);
    assert!(
        matches!(&confirmed, Confirmation::Unvouched { why }
            if why == "something it was built from can't be shared yet itself"),
        "{confirmed:?}"
    );
}

// a node is given each output it lists at the address of the output's own bytes, never at the path
// the daemon built it at. what a node is worth is remembered on that, whatever rows change.
#[test]
fn a_node_lists_outputs_only_by_their_content_s_address() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let plan = Arc::new(Through::chain());
    let dir = StoreDir::default();
    let drv = plan.action(0, &[]).unwrap().derivation(&dir).unwrap();
    runtime().block_on(async {
        let config = config(
            dir.clone(),
            directory.path(),
            NonZeroUsize::MIN,
            Choice::Derivations,
        );
        let (engine, _) = Engine::new(holding_program(), database, config)
            .await
            .unwrap();
        let trace = Arc::new(Trace::start());
        engine
            .build(plan.clone(), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
    });
    // what the store holds for a derivation's output is the derivation's own path.
    let nar = shikumi_derivation::NarNode::regular(false, drv.path().to_string().into_bytes())
        .to_nar()
        .unwrap();
    let address = dir
        .source_address(
            &StoreName::new("u0").unwrap(),
            nar.hash,
            shikumi_derivation::References::default(),
        )
        .unwrap();
    let listed = plan.listed.lock().unwrap();
    assert!(
        !listed.is_empty() && listed.iter().all(|path| path == address.path()),
        "{listed:?} isn't {}",
        address.path()
    );
}

/// a graph whose units' program says when its tool ran.
struct Tooled(Graph);

impl Plan for Tooled {
    fn units(&self) -> &[Unit] {
        self.0.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.0.action(unit, inputs)
    }

    fn tool_ran(&self, line: &str) -> Option<shikumi_engine::ToolRun> {
        (line == "tool ran").then(|| shikumi_engine::ToolRun {
            start_ns: 1,
            end_ns: 2,
            steps: Vec::new(),
            release: None,
            finished: false,
        })
    }
}

// the line a unit's program prints to say when its tool ran is the engine's. a failed derivation's
// error quotes its log twice, and has it in neither place, as a build that succeeds doesn't show
// it.
#[test]
fn a_failed_derivation_s_error_leaves_out_when_its_tool_ran() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let plan = Arc::new(Tooled(Graph::chain(1)));
    let drv = plan.action(0, &[]).unwrap();
    let drv = drv.derivation(&StoreDir::default()).unwrap();
    store.prints(drv.path(), &["tool ran", "error: no such crate"]);
    store.fails(drv.path());
    let error = runtime().block_on(async {
        let config = config(
            StoreDir::default(),
            directory.path(),
            NonZeroUsize::MIN,
            Choice::Derivations,
        );
        let (engine, _) = Engine::new(store, database, config).await.unwrap();
        let trace = Arc::new(Trace::start());
        engine
            .build(plan, &trace, shikumi_trace::Chain::start())
            .await
            .unwrap_err()
            .to_string()
    });
    assert_eq!(error.matches("error: no such crate").count(), 2, "{error}");
    assert!(!error.contains("tool ran"), "{error}");
}

// only the first line is a build's word. a unit's program that prints the same words after a build
// that saw more than its sandbox changes nothing, and nor does one that prints them after nothing.
#[test]
fn a_program_that_prints_the_word_itself_vouches_for_nothing() {
    let sandboxed = shikumi_witness::line(&[], &[]);
    for word in [
        Some(unlike("/etc/planted")),
        Some("a program's own line".to_owned()),
    ] {
        let store = holding_program();
        store.says(word.as_deref());
        let action = Graph::chain(2).action(0, &[]).unwrap();
        let drv = action.derivation(&StoreDir::default()).unwrap();
        store.prints(drv.path(), &[sandboxed.trim_end()]);
        assert_eq!(vouched(&store).built, [false, false], "{word:?}");
    }
}

// what a derivation's builder printed, such as its compiler's warnings, comes back with the build
// that ran it, by its unit, as a unit's of the owned sandbox does. a build that finds the output
// runs nothing and has nothing to show.
#[test]
fn a_derivation_s_warnings_come_back_with_the_build_that_ran_it() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let plan = Arc::new(Graph::wave(2));
    let warned = plan
        .action(1, &[])
        .unwrap()
        .derivation(&StoreDir::default())
        .unwrap();
    store.prints(
        warned.path(),
        &["warning: unused variable", "", "  --> lib.rs"],
    );
    let built = |database| {
        let (store, plan) = (store.clone(), plan.clone());
        let config = config(
            StoreDir::default(),
            directory.path(),
            NonZeroUsize::MIN,
            Choice::Derivations,
        );
        runtime().block_on(async move {
            let (engine, _) = Engine::new(store, database, config).await.unwrap();
            engine
                .build(
                    plan,
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                )
                .await
                .unwrap()
                .printed
        })
    };
    assert_eq!(
        built(database.clone()),
        [(1, "warning: unused variable\n\n  --> lib.rs\n".to_owned())]
    );
    assert_eq!(built(database), []);
}

// a derivation's path is its identity in the action index and in every binary cache, so it has to
// be the same on every machine. the cores a build may use differ with what it's given and its
// slots, and reach the builder only through what the store is told beside the build. two engines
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
// with those options, and its trace still finishes. nothing in it waits on a span another trace
// holds.
#[test]
fn a_second_build_on_one_engine_reads_no_span_of_the_first_s_trace() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let (first, second) = (Arc::new(Trace::start()), Arc::new(Trace::start()));
    runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            ),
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
        // the second chain's first unit is the first's, reused. its second is built.
        for (length, trace) in [(1, &first), (2, &second)] {
            engine
                .build(
                    Arc::new(Graph::chain(length)),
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

/// a plan whose unit `gated` is synthesized only once `open` is said, so it's made ready while the
/// rest of the build is under way.
struct Gated {
    graph: Graph,
    gated: usize,
    open: Began,
}

impl Plan for Gated {
    fn units(&self) -> &[Unit] {
        self.graph.units()
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        if unit == self.gated {
            self.open.wait()?;
        }
        self.graph.action(unit, inputs)
    }
}

// a unit made ready while the slots are taken and shorter units wait for one gets the next slot
// freed. nothing a unit holds while it waits for a slot keeps a taller one from asking. the
// taller unit is a chain's first, made ready only once a short unit holds the one slot.
#[test]
fn a_taller_unit_made_ready_while_shorter_ones_wait_gets_the_next_freed_slot() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let units = std::iter::once(Unit {
        name: "g".to_owned(),
        inputs: Vec::new(),
    })
    .chain((1..=4).map(|i| Unit {
        name: format!("t{}", i - 1),
        inputs: vec![if i == 1 { 0 } else { i - 1 }],
    }))
    .chain((0..4).map(|i| Unit {
        name: format!("s{i}"),
        inputs: vec![0],
    }))
    .collect();
    let plan = Arc::new(Gated {
        graph: Graph { units },
        gated: 1,
        open: Began::default(),
    });
    let trace = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let first = store.pause(Operation::Build);
        let trace = Arc::new(Trace::start());
        let watching = async {
            first.entered.notified().await;
            // a pause holds the next build only, so this one holds the first short unit's.
            let building = store.pause(Operation::Build);
            first.release.notify_one();
            building.entered.notified().await;
            // the other three short units wait, each for admission or for the slot.
            engine.asks_waiting(3).await;
            plan.open.say();
            // the chain's first, made ready, waits beside them: for the slot when nothing a short
            // unit holds keeps it from asking, and for admission when something does.
            engine.asks_waiting(4).await;
            building.release.notify_one();
        };
        let (built, ()) = tokio::join!(
            engine.build(plan.clone(), &trace, shikumi_trace::Chain::start()),
            watching
        );
        built.unwrap();
        trace
    });
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let mut builds: Vec<(u64, String)> = finished
        .spans
        .iter()
        .filter(|span| span.step() == Step::Build)
        .filter_map(|span| Some((span.start_ns(), span.unit()?.as_str().to_owned())))
        .collect();
    builds.sort();
    let order: Vec<String> = builds.into_iter().map(|(_, unit)| unit).collect();
    assert!(
        order.first().map(String::as_str) == Some("g")
            && order.get(1).is_some_and(|unit| unit.starts_with('s'))
            && order.get(2).map(String::as_str) == Some("t0"),
        "the units took the slot in the order {order:?}"
    );
}

// a confirmation is a derivation build like a unit's, told the same share of the machine's cores,
// so it takes a build slot as a unit does. on one slot, a second confirmation waits while the
// first builds, rather than building beside it on cores nothing counted.
#[test]
fn confirmations_side_by_side_take_a_build_slot_each() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let plan = Arc::new(Graph::chain(1));
    let beside = runtime().block_on(async {
        let (engine, _) = Engine::new(
            store.clone(),
            database,
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::MIN,
                Choice::Derivations,
            ),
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
            let second = store.pause(Operation::Build);
            // the second confirmation either waits for the slot or builds beside the first, which
            // it may have started before the pause was set.
            if store.calls(Operation::Build) - before < 2 {
                tokio::select! {
                    () = engine.asks_waiting(1) => {}
                    () = second.entered.notified() => {}
                }
            }
            let beside = store.calls(Operation::Build) - before;
            building.release.notify_one();
            second.release.notify_one();
            beside
        };
        let (first, second, beside) = tokio::join!(
            engine.confirm(&output, &action, &[], &trace, shikumi_trace::Chain::start()),
            engine.confirm(&output, &action, &[], &trace, shikumi_trace::Chain::start()),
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
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::new(2).unwrap(),
                Choice::Derivations,
            ),
        )
        .await
        .unwrap();
        let trace = Arc::new(Trace::start());
        engine
            .build(
                Arc::new(Graph::chain(3)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        trace.build(shikumi_trace::BuildLine::default());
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

// a build names only what the store lacked before it. whoever deletes what a job added mustn't
// take a path the store already held. a second build with a state database of its own makes
// every unit again, but its derivations, outputs and their content-addressed copies are there.
#[test]
fn a_path_the_store_already_held_isnt_named_as_added() {
    let store = holding_program();
    let first = added_by(&store);
    assert!(!first.is_empty(), "the first build added nothing");
    assert_eq!(added_by(&store), Vec::<String>::new());
}

// a derivation whose two builds give different bytes, its first output collected in between, is
// marked by the second, and that build's trace says on the unit's line why it got no cutoff, as the
// build's result does. the unit after it rebuilds, since what it reads changed.
#[test]
fn a_unit_whose_rebuild_gave_other_bytes_says_why_it_got_no_cutoff() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
    let store = holding_program();
    let plan = Arc::new(Graph::chain(2));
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
            config(
                StoreDir::default(),
                directory.path(),
                NonZeroUsize::new(4).unwrap(),
                Choice::Derivations,
            ),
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
