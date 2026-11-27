//! the build's schedule in the owned sandbox, against a store held in memory that keeps its paths
//! on disk: the order of a unit's steps and of the build's end, and how the trace names the waits
//! between them.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Plan, Rooting, Unit, Warm};
use shikumi_state::Database;
use shikumi_testing::{runtime, within};
use shikumi_trace::{Chain, Release, Resource, Step, Trace, monotonic_ns};
use shikumi_transport::MemoryStore;

mod common;
#[path = "common/programs.rs"]
mod programs;

use common::Store;

/// shell units, each reading the one before it: each runs its script with busybox, where `$out`
/// is its output directory, `{bb}` busybox and `{input}` the output of the unit before it.
struct Chained {
    units: Vec<Unit>,
    scripts: Vec<String>,
    store: Store,
    /// with a warm state, when the plan was asked for it, as a monotonic-clock reading, and how
    /// long it takes to answer.
    warm: Option<Asked>,
    /// a unit whose warm state the plan answers for only once the test lets it go.
    stall: Option<Stall>,
}

/// when a plan was asked for a unit's warm state, and the delay planted in its answer.
#[derive(Clone)]
struct Asked {
    at_ns: Arc<Mutex<Option<u64>>>,
    takes: Duration,
}

impl Chained {
    fn new(store: &Store, scripts: &[&str]) -> Self {
        Self {
            units: (0..scripts.len())
                .map(|unit| Unit {
                    name: format!("unit-{unit}"),
                    inputs: unit.checked_sub(1).into_iter().collect(),
                })
                .collect(),
            scripts: scripts.iter().map(|script| (*script).to_owned()).collect(),
            store: store.clone(),
            warm: None,
            stall: None,
        }
    }

    /// the same scripts, each unit reading nothing, so all of them may run at once.
    fn side_by_side(mut self) -> Self {
        for unit in &mut self.units {
            unit.inputs.clear();
        }
        self
    }

    /// the same units, the answer for `stall`'s unit held as it says.
    fn stalled(mut self, stall: Stall) -> Self {
        self.stall = Some(stall);
        self
    }

    /// the same units, each keeping a warm state whose answer takes `asked`'s planted delay.
    fn warm(mut self, asked: Asked) -> Self {
        self.warm = Some(asked);
        self
    }
}

impl Plan for Chained {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let dir = self.store.dir();
        let mut script = self.scripts[unit].replace("{bb}", &self.store.busybox_program());
        if let Some(input) = inputs.first() {
            script = script.replace("{input}", &dir.display(input));
        }
        let mut action = Action::new(
            StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            Writes::Directory,
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(self.store.in_directory(&script)));
        for input in inputs {
            action = action.input(input.clone());
        }
        Ok(action)
    }

    fn warm(
        &self,
        unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        if let Some(stall) = self.stall.as_ref().filter(|stall| stall.unit == unit) {
            stall.hold();
            return None;
        }
        let asked = self.warm.as_ref()?;
        *asked.at_ns.lock().unwrap() = Some(shikumi_trace::monotonic_ns());
        std::thread::sleep(asked.takes);
        Some(Warm {
            key: Sha256::from_bytes([7; 32]),
            in_output: PathBuf::from(".session"),
            reads: PathBuf::from("reads"),
            env: env.clone(),
        })
    }
}

/// a plan's answer for one unit's warm state, held: asked for it, the plan lets the program
/// carrying `token` go and answers only once the test lets the answer go, so that program runs to
/// its end while the engine works out the unit's warm state.
#[derive(Clone)]
struct Stall {
    unit: usize,
    token: String,
    released: Arc<(Mutex<bool>, Condvar)>,
}

impl Stall {
    fn new(unit: usize, token: String) -> Self {
        Self {
            unit,
            token,
            released: Arc::default(),
        }
    }

    fn hold(&self) {
        assert!(
            within(Duration::from_secs(60), || programs::program(&self.token)
                .is_some()),
            "the program the held answer lets go never ran"
        );
        programs::let_go(&self.token);
        let (released, changed) = &*self.released;
        let (released, _) = changed
            .wait_timeout_while(
                released.lock().unwrap(),
                Duration::from_secs(60),
                |released| !*released,
            )
            .unwrap();
        assert!(*released, "the test never let the held answer go");
    }
}

/// lets a [`Stall`]'s answer go as it's dropped, so a test that fails before letting it go
/// doesn't leave the runtime it drops waiting for the held job.
struct Releasing(Stall);

impl Drop for Releasing {
    fn drop(&mut self) {
        let (released, changed) = &*self.0.released;
        *released
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        changed.notify_all();
    }
}

/// every thread of the data-parallel pool, held by a planted job each until let go.
struct PoolHeld {
    held: Arc<(Mutex<(usize, bool)>, Condvar)>,
}

impl PoolHeld {
    /// plants a holder on each of the pool's threads and returns once every one holds its thread.
    fn hold() -> Self {
        let threads = shikumi_parallel::threads();
        let held: Arc<(Mutex<(usize, bool)>, Condvar)> = Arc::default();
        for _ in 0..threads {
            let held = held.clone();
            shikumi_parallel::rayon::spawn(move || {
                let (state, changed) = &*held;
                let mut state = state.lock().unwrap();
                state.0 += 1;
                changed.notify_all();
                while !state.1 {
                    state = changed.wait(state).unwrap();
                }
            });
        }
        assert!(
            within(Duration::from_secs(30), || held.0.lock().unwrap().0
                == threads),
            "the planted holders never held every thread of the pool"
        );
        Self { held }
    }
}

impl Drop for PoolHeld {
    fn drop(&mut self) {
        let (state, changed) = &*self.held;
        state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1 = true;
        changed.notify_all();
    }
}

struct World {
    directory: tempfile::TempDir,
    store: Store,
    database: Database,
}

impl World {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self {
            database: Database::open(&directory.path().join("state.sqlite")).unwrap(),
            store: Store::new(),
            directory,
        }
    }

    fn chained(&self, scripts: &[&str]) -> Chained {
        Chained::new(&self.store, scripts)
    }

    /// an engine in the owned sandbox whose builds may keep `queued` bytes of outputs waiting for
    /// the store, keeping warm sessions in the world's sessions directory if `sessions` says so.
    async fn engine(&self, queued: NonZeroUsize, sessions: bool) -> Engine<MemoryStore> {
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(self.directory.path().join("work")),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                queued,
                sessions: sessions.then(|| self.directory.path().join("sessions")),
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        engine
    }

    /// where a rooted build in the world roots, with a pending directory of the world's own to
    /// hand what it hasn't added to.
    fn handing(&self) -> Rooting {
        Rooting {
            generations: shikumi_outputs::Generations::for_worktree(
                &self.directory.path().join("worktree"),
                NonZeroUsize::new(2).unwrap(),
            ),
            cached: false,
            late: Some(shikumi_engine::Late {
                pending: shikumi_engine::WorkPlace::on_disk(self.directory.path().join("pending")),
            }),
            interrupt: None,
        }
    }
}

/// whether a taker is blocked on the lock at `path`, as the kernel's lock table lists one, so a
/// planted holder lets go only once the build waits for it, whatever the machine's load.
fn waited_on(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let inode = format!(":{} ", std::fs::metadata(path).unwrap().ino());
    std::fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .any(|line| line.contains("->") && line.contains(&inode))
}

// a build whose hand-over waits for the worktree's ingest lock, which another build's owner
// holds, names that wait on the hand-over's own step as a queue for ingest, granted once the
// holder let go: the step starts when the lock is granted, not when the units were done.
#[test]
fn a_hand_over_held_up_by_another_s_ingest_lock_names_the_wait() {
    let world = World::new();
    let token = "handing-held-by-another-s-ingest-lock";
    let waiting = format!(
        "{}{{bb}} mkdir $out; {{bb}} cat {{input}}/lib > $out/bin",
        programs::waiting(token)
    );
    let plan = Arc::new(world.chained(&["{bb} mkdir $out; echo lib > $out/lib", &waiting]));
    let rooting = world.handing();
    std::fs::create_dir_all(rooting.generations.dir()).unwrap();
    let lock = rooting.generations.dir().join("ingest.lock");
    let trace = Arc::new(Trace::start());
    let (built, let_go_ns) = std::thread::scope(|scope| {
        let holding = scope.spawn(|| {
            assert!(
                within(Duration::from_secs(60), || programs::program(token)
                    .is_some()),
                "the waiting unit never ran"
            );
            let holder = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock)
                .unwrap();
            holder.lock().unwrap();
            programs::let_go(token);
            let waited = within(Duration::from_secs(60), || waited_on(&lock));
            let let_go_ns = monotonic_ns();
            drop(holder);
            assert!(
                waited,
                "the build never waited for the planted holder's lock"
            );
            let_go_ns
        });
        let built = runtime().block_on(async {
            let engine = world.engine(shikumi_engine::QUEUED, false).await;
            engine
                .build_rooted(plan, &trace, Chain::start(), &rooting)
                .await
                .unwrap()
        });
        (built, holding.join().unwrap())
    });
    assert_eq!(
        built.pending.len(),
        2,
        "the build didn't hand its outputs over, so the test can't fail"
    );
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let start = finished.header.started_at_monotonic_ns;
    let granted: Vec<u64> = finished
        .spans
        .iter()
        .filter(|span| span.step() == Step::State && span.unit().is_none())
        .flat_map(|span| {
            span.released()
                .iter()
                .filter_map(move |release| match *release {
                    Release::Queued {
                        resource: Resource::Ingest,
                        granted_ns,
                        ..
                    } if span.start_ns() >= granted_ns => Some(granted_ns),
                    _ => None,
                })
        })
        .collect();
    assert_eq!(
        granted.len(),
        1,
        "the hand-over's step named no wait for the worktree's ingest lock"
    );
    assert!(
        start + granted[0] >= let_go_ns,
        "the hand-over named an ingest grant before the planted holder let go"
    );
}

// a build's hand-over runs beside the free of its spent warm directories and the give-back of its
// leftovers: with every thread of the data-parallel pool, which the free runs on, held by planted
// jobs from before the units are done, the hand-over still starts, and waits for the worktree's
// ingest lock another holds.
#[test]
fn a_held_up_free_doesnt_hold_up_the_hand_over() {
    let world = World::new();
    let token = format!("shikumi-handing-beside-a-held-free-{}", std::process::id());
    let waiting = format!(
        "{}{{bb}} mkdir $out; {{bb}} cat {{input}}/lib > $out/bin",
        programs::waiting(&token)
    );
    let plan = Arc::new(world.chained(&["{bb} mkdir $out; echo lib > $out/lib", &waiting]));
    let rooting = world.handing();
    std::fs::create_dir_all(rooting.generations.dir()).unwrap();
    let lock = rooting.generations.dir().join("ingest.lock");
    let trace = Arc::new(Trace::start());
    let built = std::thread::scope(|scope| {
        let holding = scope.spawn(|| {
            assert!(
                within(Duration::from_secs(60), || programs::program(&token)
                    .is_some()),
                "the waiting unit never ran"
            );
            let holder = std::fs::File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock)
                .unwrap();
            holder.lock().unwrap();
            let pool = PoolHeld::hold();
            programs::let_go(&token);
            let waited = within(Duration::from_secs(60), || waited_on(&lock));
            drop(pool);
            drop(holder);
            assert!(
                waited,
                "the hand-over didn't start while the free beside it couldn't run"
            );
        });
        let built = runtime().block_on(async {
            let engine = world.engine(shikumi_engine::QUEUED, false).await;
            engine
                .build_rooted(plan, &trace, Chain::start(), &rooting)
                .await
                .unwrap()
        });
        holding.join().unwrap();
        built
    });
    assert_eq!(
        built.pending.len(),
        2,
        "the build didn't hand its outputs over, so the test can't fail"
    );
}

// a unit failing while another's warm state is still being worked out off the runtime's thread
// fails the build with its error: the build stops its units and returns, and the job working out
// the warm state, which goes on past its unit's stop, holds nothing the build's end takes apart.
// the plan answers for the first unit's warm state only after letting the second unit's program
// go and once the build has returned, so the job runs across the whole failure.
#[test]
fn a_unit_failing_while_another_s_warm_state_is_worked_out_fails_the_build() {
    let world = World::new();
    let stall = Stall::new(
        0,
        format!("shikumi-failing-beside-a-warm-job-{}", std::process::id()),
    );
    let failing = format!("{}exit 1", programs::waiting(&stall.token));
    let plan = Arc::new(
        world
            .chained(&["{bb} mkdir $out", &failing])
            .side_by_side()
            .stalled(stall.clone()),
    );
    let runtime = runtime();
    // dropped before the runtime, whose drop waits for the held job.
    let _released = Releasing(stall);
    let built = runtime.block_on(async {
        let engine = world.engine(shikumi_engine::QUEUED, false).await;
        engine
            .build(plan, &Arc::new(Trace::start()), Chain::start())
            .await
            .map(|_| ())
    });
    assert!(
        built.is_err(),
        "the build whose unit exited with 1 didn't fail"
    );
}

// a build that hands over and whose last unit's output finds the room full holds nothing back
// once nothing is left to compile: the room is given back, so the output waits for no add of the
// outputs ahead of it, and every output goes to the worktree's owner in the hand-over's one write.
// the room fits the first output under its high mark, so nothing is added while the second
// compiles, and not both.
#[test]
fn once_nothing_is_left_to_compile_a_wait_for_room_adds_nothing() {
    let world = World::new();
    let plan = Arc::new(world.chained(&[
        "{bb} mkdir $out; {bb} seq 1 300 > $out/lib",
        "{bb} mkdir $out; {bb} cat {input}/lib > /dev/null; {bb} seq 1 900 > $out/bin",
    ]));
    let rooting = world.handing();
    let trace = Arc::new(Trace::start());
    let built = runtime().block_on(async {
        let engine = world.engine(NonZeroUsize::new(4096).unwrap(), false).await;
        engine
            .build_rooted(plan, &trace, Chain::start(), &rooting)
            .await
            .unwrap()
    });
    let spans = Arc::into_inner(trace).unwrap().finish().unwrap().spans;
    assert!(
        spans
            .iter()
            .any(|span| span.step() == Step::OutputWait && span.unit().is_some()),
        "no output waited for room, so the test can't fail"
    );
    let outputs: Vec<_> = built.units.iter().map(|unit| unit.output.clone()).collect();
    assert!(
        outputs
            .iter()
            .all(|output| built.pending.contains_key(output)),
        "an output the room held back was added rather than handed over: {:?} of {outputs:?}",
        built.pending.keys().collect::<Vec<_>>()
    );
    assert!(
        !spans
            .iter()
            .any(|span| span.step() == Step::OutputAdd && span.unit().is_none()),
        "the adder added a batch after the units were done"
    );
}

// a unit's incremental-state step starts as its work does, before the backend is asked what its
// warm state is: the answer is that step's work, so the time it takes, here a planted delay, is
// named inside the step rather than left between the unit's spans.
#[test]
fn a_unit_s_seeding_starts_before_its_backend_says_what_its_warm_state_is() {
    let world = World::new();
    let asked = Asked {
        at_ns: Arc::new(Mutex::new(None)),
        takes: Duration::from_millis(200),
    };
    let plan = Arc::new(
        world
            .chained(&["{bb} mkdir $out; echo warmed > $out/warmed"])
            .warm(asked.clone()),
    );
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let engine = world.engine(shikumi_engine::QUEUED, true).await;
        engine.build(plan, &trace, Chain::start()).await.unwrap();
    });
    let asked_ns = asked
        .at_ns
        .lock()
        .unwrap()
        .expect("the plan was never asked for the unit's warm state");
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let seeding = finished
        .spans
        .iter()
        .filter(|span| {
            span.step() == Step::IncrementalState
                && span.unit().map(|unit| unit.as_str()) == Some("unit-0")
        })
        .map(|span| span.start_ns())
        .min()
        .expect("a unit with warm state has an incremental-state step");
    assert!(
        finished.header.started_at_monotonic_ns + seeding <= asked_ns,
        "the unit's incremental-state step started after the backend was asked for its warm state"
    );
}

// a batch ready while the adder's last write holds the database's writer names that write as the
// holder of its wait, with when the hold began and ended. the writer is held from outside while
// that write runs, and let go only once `d` runs, which reads `c` and so starts only once `c`'s
// output has gone to the adder: in KiB against a room of 2048, whose high mark is 1024, `b`'s
// arrival takes `a` (700 of 1100) into a batch whose write waits for the held writer, and `c`
// (800), built meanwhile, fits the room and arrives while that write runs, taking what's held past
// the mark again. `d` waits until that batch's write is asked for, so the build still has a unit to
// run when the batch forms.
#[test]
fn a_batch_waiting_for_the_write_lock_names_the_write_that_held_it() {
    const KIB: u64 = 1 << 10;
    let world = World::new();
    let output =
        |kib: u32| format!("{{bb}} dd if=/dev/urandom of=$out bs={KIB} count={kib} 2>/dev/null");
    let id = std::process::id();
    let (b, d) = (
        format!("shikumi-write-holder-b-{id}"),
        format!("shikumi-write-holder-d-{id}"),
    );
    let plan = Arc::new(world.chained(&[
        &output(700),
        &format!("{}{}", programs::waiting(&b), output(400)),
        &output(800),
        &format!("{}echo d > $out", programs::waiting(&d)),
    ]));
    let database = world.database.clone();
    let holding = std::thread::spawn(move || {
        assert!(
            within(Duration::from_secs(60), || programs::program(&b).is_some()),
            "`b` never started"
        );
        let (writer, reader) = (database.clone(), d.clone());
        let held_from = database
            .write(move |_| {
                let held_from = writer.writes();
                programs::let_go(&b);
                assert!(
                    within(Duration::from_secs(60), || programs::program(&reader)
                        .is_some()),
                    "`d` never started while the writer was held"
                );
                Ok::<u64, shikumi_state::StateError>(held_from)
            })
            .unwrap();
        // the write held up and the one `c`'s arrival asked for.
        let asked = within(Duration::from_secs(60), || {
            database.writes() >= held_from + 2
        });
        programs::let_go(&d);
        assert!(
            asked,
            "the adder never wrote the batch `c`'s arrival formed"
        );
    });
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let engine = world
            .engine(NonZeroUsize::new((2 * 1024 * KIB) as usize).unwrap(), false)
            .await;
        engine.build(plan, &trace, Chain::start()).await.unwrap();
    });
    holding.join().unwrap();
    let spans = Arc::into_inner(trace).unwrap().finish().unwrap().spans;
    let named: Vec<(usize, u64, u64)> = spans
        .iter()
        .filter(|span| span.step() == Step::State && span.unit().is_none())
        .flat_map(|span| {
            span.released().iter().filter_map(|release| match *release {
                Release::HeldBy {
                    resource: Resource::WriteLock,
                    span,
                    start_ns,
                    end_ns,
                } => Some((span.index(), start_ns, end_ns)),
                _ => None,
            })
        })
        .collect();
    assert!(
        !named.is_empty(),
        "no batch that waited for the write lock named the write that held it"
    );
    for (holder, start_ns, end_ns) in named {
        let held = &spans[holder];
        assert!(
            held.step() == Step::State && held.unit().is_none(),
            "a wait for the write lock named {held:?}, which is no write of the adder's"
        );
        assert_eq!(
            (start_ns, end_ns),
            (held.start_ns(), held.end_ns()),
            "the hold named isn't the holding write's"
        );
    }
}

// every step the build's runtime thread times itself carries that thread's scheduler counters at
// both its ends, which the late rule reads to take a wait for a CPU off a late start: a step
// timed by a bare clock reading on that thread would be judged as if it never waited for one.
#[test]
fn a_build_s_runtime_thread_steps_carry_its_counters() {
    let world = World::new();
    let plan = Arc::new(world.chained(&[
        "{bb} mkdir $out; echo lib > $out/lib",
        "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin",
    ]));
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let _waking = trace.waking();
        let engine = world.engine(shikumi_engine::QUEUED, false).await;
        engine.build(plan, &trace, Chain::start()).await.unwrap();
    });
    let spans = Arc::into_inner(trace).unwrap().finish().unwrap().spans;
    // made on the data-parallel pool, or read by the sandbox's own processes, so no step of these
    // is the runtime thread's: a unit's derivation, key and lookup, and its process's start, run
    // and the setup its sandbox times itself.
    let elsewhere = [
        (Step::DrvSynthesis, true),
        (Step::ReadsKey, true),
        (Step::State, true),
        (Step::ProcessStart, true),
        (Step::Compile, true),
        (Step::SandboxSetup, true),
    ];
    let uncounted: Vec<(Step, bool)> = spans
        .iter()
        .filter(|span| span.runtime_thread().is_none())
        .map(|span| (span.step(), span.unit().is_some()))
        .filter(|timed| !elsewhere.contains(timed))
        .collect();
    assert_eq!(
        uncounted,
        [],
        "steps the runtime thread timed carry none of its counters"
    );
    for unit in ["unit-0", "unit-1"] {
        assert!(
            spans.iter().any(|span| span.step() == Step::SandboxSetup
                && span.unit().map(|named| named.as_str()) == Some(unit)
                && span.runtime_thread().is_some()),
            "{unit}'s setup on the runtime thread carries none of its counters"
        );
    }
}

// a build's queues asked for and granted on its runtime thread carry that thread's counters
// there, which the late rule reads to take a wait for a CPU off a late ask or a late start after
// a grant: only a grant the data-parallel pool's thread makes, taking up a unit's job, has none.
#[test]
fn a_build_s_queues_on_its_runtime_thread_carry_its_counters() {
    let world = World::new();
    let plan = Arc::new(world.chained(&[
        "{bb} mkdir $out; echo lib > $out/lib",
        "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin",
    ]));
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let _waking = trace.waking();
        let engine = world.engine(shikumi_engine::QUEUED, false).await;
        engine.build(plan, &trace, Chain::start()).await.unwrap();
    });
    let spans = Arc::into_inner(trace).unwrap().finish().unwrap().spans;
    let mut queues: Vec<(Step, Resource, bool, bool)> = spans
        .iter()
        .flat_map(|span| {
            span.released()
                .iter()
                .filter_map(move |release| match *release {
                    Release::Queued {
                        resource,
                        asked_runtime_thread,
                        granted_runtime_thread,
                        ..
                    } => Some((
                        span.step(),
                        resource,
                        asked_runtime_thread.is_some(),
                        granted_runtime_thread.is_some(),
                    )),
                    _ => None,
                })
        })
        .collect();
    queues.sort_unstable_by_key(|&(step, resource, asked, granted)| {
        (step.as_str(), resource.as_str(), asked, granted)
    });
    queues.dedup();
    assert!(!queues.is_empty(), "the build queued for nothing");
    let unread: Vec<_> = queues
        .iter()
        .filter(|&&(step, resource, asked, granted)| {
            let pool =
                resource == Resource::Core && matches!(step, Step::DrvSynthesis | Step::ReadsKey);
            !(asked && (granted || pool))
        })
        .collect();
    assert_eq!(
        unread,
        Vec::<&(Step, Resource, bool, bool)>::new(),
        "queues the runtime thread asked for or was granted carry none of its counters"
    );
}
