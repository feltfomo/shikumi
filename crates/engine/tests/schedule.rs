//! the build's schedule in the owned sandbox, against a store held in memory that keeps its paths
//! on disk: the order of a unit's steps and of the build's end, and how the trace names the waits
//! between them.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
use shikumi_engine::{Choice, Config, Engine, Input, Listed, Plan, Rooting, Unit, Warm};
use shikumi_state::Database;
use shikumi_testing::{runtime, within};
use shikumi_trace::{Chain, Release, Resource, Step, Trace, monotonic_ns};
use shikumi_transport::{MemoryStore, StoreTransport};

mod common;
#[path = "common/config.rs"]
mod config;
#[path = "common/locks.rs"]
mod locks;
#[path = "common/programs.rs"]
mod programs;

use config::config;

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
            bound_at: PathBuf::from("/build/incremental"),
            reads: PathBuf::from("reads"),
            work: None,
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

    /// an engine in the owned sandbox, keeping warm sessions in the world's sessions directory if
    /// `sessions` says so.
    async fn engine(&self, sessions: bool) -> Engine<MemoryStore> {
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                sessions: sessions.then(|| shikumi_engine::Sessions {
                    dir: self.directory.path().join("sessions"),
                    worktree: self.directory.path().join("roots"),
                }),
                ..config(
                    self.store.dir().clone(),
                    self.directory.path(),
                    NonZeroUsize::new(2).unwrap(),
                    Choice::Edit,
                )
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        engine
    }

    /// where a rooted build in the world roots, which may leave an owner its runs' keeps.
    fn handing(&self) -> Rooting {
        Rooting {
            registered: shikumi_engine::Registered::done(),
            generations: shikumi_outputs::Generations::for_worktree(
                &self.directory.path().join("worktree"),
                NonZeroUsize::new(2).unwrap(),
            ),
            cached: false,
            owner: true,
            interrupt: None,
        }
    }
}

// a build whose generation write waits for the worktree's ingest lock, which another build's
// owner holds, names that wait on the write's own step as a queue for ingest, granted once the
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
            let waited = within(Duration::from_secs(60), || locks::state(&lock).waited_on);
            let let_go_ns = monotonic_ns();
            drop(holder);
            assert!(
                waited,
                "the build never waited for the planted holder's lock"
            );
            let_go_ns
        });
        let built = runtime().block_on(async {
            let engine = world.engine(false).await;
            engine
                .build_rooted(plan, &trace, Chain::start(), &rooting)
                .await
                .unwrap()
        });
        (built, holding.join().unwrap())
    });
    assert_eq!(
        built.cached.len(),
        2,
        "the build didn't hand its outputs to the cache, so the test can't fail"
    );
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let start = finished.header.started_at_monotonic_ns;
    let granted: Vec<u64> = finished
        .spans
        .iter()
        .filter(|span| span.step() == Step::RootingFiles && span.unit().is_none())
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
        "the generation's write named no wait for the worktree's ingest lock"
    );
    assert!(
        start + granted[0] >= let_go_ns,
        "the generation's write named an ingest grant before the planted holder let go"
    );
}

// a build whose generation is files alone asks the store nothing for it, so its trace names no
// `rooting` step, which a reader counts as the daemon's: working out what the generation roots is
// the build's own work, and the write is `rooting-files`.
#[test]
fn a_generation_written_by_files_alone_names_no_store_rooting() {
    let world = World::new();
    let plan = Arc::new(world.chained(&[
        "{bb} mkdir $out; echo lib > $out/lib",
        "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin",
    ]));
    let rooting = world.handing();
    let trace = Arc::new(Trace::start());
    let built = runtime().block_on(async {
        let engine = world.engine(false).await;
        engine
            .build_rooted(plan, &trace, Chain::start(), &rooting)
            .await
            .unwrap()
    });
    assert_eq!(
        built.cached.len(),
        2,
        "the build didn't hand its outputs to the cache, so its store part isn't empty"
    );
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let steps = |step: Step| {
        finished
            .spans
            .iter()
            .filter(|span| span.step() == step && span.unit().is_none())
            .count()
    };
    assert_eq!(
        steps(Step::RootingFiles),
        1,
        "the build didn't write its generation by files alone, so the test can't fail"
    );
    assert_eq!(
        steps(Step::Rooting),
        0,
        "a build that asked the store nothing for its generation named a rooting step"
    );
}

// the build's passes over every unit and output at its end run off the runtime's thread: what every
// made output's run released, the hand-over's made outputs, where each lands in the cache and their
// records, and then what the units released, their results and the outputs the cache is home to.
// each is a job from its own call, and a build's trace has at most one job from each.
#[test]
fn a_build_s_passes_over_every_unit_at_its_end_are_a_job_off_the_runtime_s_thread() {
    let world = World::new();
    let plan = Arc::new(world.chained(&[
        "{bb} mkdir $out; echo lib > $out/lib",
        "{bb} mkdir $out; {bb} cat {input}/lib > $out/bin",
    ]));
    let rooting = world.handing();
    let trace = Arc::new(Trace::start());
    runtime().block_on(trace.watched(async {
        let engine = world.engine(false).await;
        engine
            .build_rooted(plan, &trace, Chain::start(), &rooting)
            .await
            .unwrap()
    }));
    let waits = Arc::into_inner(trace).unwrap().finish().unwrap().waits;
    let found: Vec<(&str, usize)> = ["let joining =", "let gathering =", "let collecting ="]
        .into_iter()
        .map(|call| {
            let line = shikumi_testing::job_line_of(include_str!("../src/schedule.rs"), call);
            let jobs = waits
                .iter()
                .filter(|wait| {
                    wait.kind() == shikumi_trace::WaitKind::Job
                        && wait.site().is_some_and(|site| {
                            site.file.ends_with("crates/engine/src/schedule.rs")
                                && site.line.get() == line
                        })
                })
                .count();
            (call, jobs)
        })
        .collect();
    assert!(
        found.iter().all(|(_, jobs)| *jobs <= 1),
        "a pass at the build's end made more than one job from its own call: {found:?}"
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
        let engine = world.engine(false).await;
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
        let engine = world.engine(true).await;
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
        let engine = world.engine(false).await;
        engine.build(plan, &trace, Chain::start()).await.unwrap();
    });
    let spans = Arc::into_inner(trace).unwrap().finish().unwrap().spans;
    // made on the data-parallel pool or the blocking pool, or read by the sandbox's own processes,
    // so no step of these is the runtime thread's: a unit's derivation, key and lookup, its
    // process's start, run and the setup its sandbox times itself, and the build's checkpoint,
    // timed by its job on the blocking pool.
    let elsewhere = [
        (Step::DrvSynthesis, true),
        (Step::ReadsKey, true),
        (Step::State, true),
        (Step::ProcessStart, true),
        (Step::Compile, true),
        (Step::SandboxSetup, true),
        (Step::Checkpoint, false),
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
        let engine = world.engine(false).await;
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

// a build starts its runtime's blocking pool ahead for as many jobs as its units can have in
// flight at once before its units run, so none of its units' jobs finds no thread idle and makes
// one, which Tokio does holding the lock every job's start takes (tokio 1.54.1,
// runtime/blocking/pool.rs, `Spawner::spawn_task`): the trace says the pool had as many threads
// as the units' runs ended as they began, at least the engine's bound on its units' jobs in
// flight, six for each of the world's two slots. a runtime that starts no threads of its own, as
// the test's, would otherwise make them as the units' jobs come.
#[test]
fn a_build_s_blocking_pool_is_started_ahead_for_its_units_and_makes_no_thread_during_them() {
    let world = World::new();
    let scripts = [
        "{bb} mkdir $out; echo a > $out/a",
        "{bb} mkdir $out; {bb} cat {input}/a > $out/b",
        "{bb} mkdir $out; {bb} cat {input}/b > $out/c",
        "{bb} mkdir $out; {bb} cat {input}/c > $out/d",
    ];
    let plan = Arc::new(world.chained(&scripts));
    let trace = Arc::new(Trace::start());
    runtime().block_on(async {
        let engine = world.engine(false).await;
        engine.build(plan, &trace, Chain::start()).await.unwrap();
    });
    trace.build(shikumi_trace::BuildLine::default());
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let pool = match finished.end {
        Some(shikumi_trace::End::Built(line)) => line.blocking_pool,
        other => panic!("the build ended {other:?}"),
    };
    // the world's engine has two slots: four places for unit work, four admissions, and two
    // jobs in flight for each slot.
    let in_flight = 4 + 4 + 2 * 2;
    assert!(
        pool.is_some_and(|pool| pool.threads_at_start == pool.threads_at_end
            && pool.threads_at_start as usize >= in_flight),
        "the pool, {pool:?}, wasn't started ahead for {in_flight} jobs in flight"
    );
}

/// units around two sources a program may list, as a registry crate's unpacked source and a path
/// package's are: [`MAKER`] makes one, [`READER`] reads it and the plan's one input, the other,
/// `other` compiles beside them reading neither, and [`COPIER`], which compiles nothing, reads
/// nothing either.
struct Lists {
    units: Vec<Unit>,
    scripts: Vec<String>,
    inputs: Vec<Input>,
    store: Store,
}

const MAKER: usize = 0;
const READER: usize = 1;
const COPIER: usize = 3;

impl Lists {
    /// the units, `scripts` in that order, with the listed input made from the directory `source`.
    fn new(store: &Store, scripts: [String; 4], source: &std::path::Path) -> Self {
        let nar = shikumi_derivation::dump(source).unwrap();
        let address = store
            .dir()
            .source_address(
                &StoreName::new("listed-input").unwrap(),
                Sha256::digest(&nar),
                shikumi_derivation::References::default(),
            )
            .unwrap();
        let nar_size = u64::try_from(nar.len()).unwrap();
        let nar = Arc::new(nar);
        let input = Input::Added {
            address,
            nar_size,
            nar: Arc::new(move || {
                let nar = Arc::clone(&nar);
                shikumi_transport::produced(move |out| out.write_all(&nar))
            }),
            tree: None,
        };
        let unit = |name: &str, inputs: &[usize]| Unit {
            name: name.to_owned(),
            inputs: inputs.to_vec(),
        };
        Self {
            units: vec![
                unit("maker", &[]),
                unit("reader", &[MAKER]),
                unit("other", &[]),
                unit("copier", &[]),
            ],
            scripts: scripts.into(),
            inputs: vec![input],
            store: store.clone(),
        }
    }

    fn source(&self) -> &StorePath {
        match &self.inputs[0] {
            Input::Added { address, .. } => address.path(),
            Input::Fetched(_) => unreachable!("the plan's one input is added"),
        }
    }
}

impl Plan for Lists {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn inputs(&self) -> &[Input] {
        &self.inputs
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let dir = self.store.dir();
        let mut script = self.scripts[unit]
            .replace("{bb}", &self.store.busybox_program())
            .replace("{source}", &dir.display(self.source()));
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
        if unit == READER {
            action = action.input(self.source().clone());
        }
        Ok(action)
    }

    fn listed(&self) -> Listed {
        Listed {
            inputs: vec![0],
            units: vec![MAKER],
        }
    }

    fn compiles(&self, unit: usize) -> bool {
        unit != COPIER
    }
}

// a build script lists its source's directory, and only the store path lists as a derivation's
// does whatever filesystem the build works on. so the sources a program may list go into the
// store in one add before any compile starts, a unit's made source and an added input alike, and
// a unit reads the made one at its store path. a unit that compiles nothing isn't held back for
// it, and a compile beside them, reading neither, waits for the add as every compile does.
#[test]
fn listed_sources_land_in_one_add_before_the_first_compile_and_are_read_in_the_store() {
    use std::os::unix::fs::MetadataExt;
    let world = World::new();
    let source = world.directory.path().join("listed-input");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("x"), "listed input\n").unwrap();
    let (making, copying) = ("listed-source-held", "listed-copier-held");
    let plan = Arc::new(Lists::new(
        &world.store,
        [
            format!(
                "{}{{bb}} mkdir $out; echo a > $out/a",
                programs::waiting(making)
            ),
            "{bb} mkdir $out; {bb} stat -c %i {input} > $out/inode; {bb} cat {source}/x > $out/x"
                .to_owned(),
            "{bb} mkdir $out; echo other > $out/other".to_owned(),
            format!(
                "{}{{bb}} mkdir $out; echo copied > $out/copied",
                programs::waiting(copying)
            ),
        ],
        &source,
    ));
    let trace = Arc::new(Trace::start());
    let built = std::thread::scope(|scope| {
        let letting = scope.spawn(|| {
            // the copier runs while the maker is still held, so it waits for no batch.
            let both = within(Duration::from_secs(60), || {
                programs::program(making).is_some() && programs::program(copying).is_some()
            });
            programs::let_go(copying);
            programs::let_go(making);
            both
        });
        let built = runtime().block_on(async {
            let engine = world.engine(false).await;
            engine
                .build(plan.clone(), &trace, Chain::start())
                .await
                .unwrap()
        });
        assert!(
            letting.join().unwrap(),
            "the copier and the maker never ran at once: the copier waited for the batch"
        );
        built
    });
    let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
    let adds: Vec<u64> = finished
        .spans
        .iter()
        .filter(|span| span.step() == Step::SourceAdd && span.unit().is_none())
        .map(|span| span.end_ns())
        .collect();
    let [added] = adds[..] else {
        panic!(
            "the build added its sources in {} requests, not one",
            adds.len()
        );
    };
    for unit in ["reader", "other"] {
        let started = finished
            .spans
            .iter()
            .filter(|span| {
                span.step() == Step::Compile
                    && span.unit().map(|named| named.as_str()) == Some(unit)
            })
            .map(|span| span.start_ns())
            .min()
            .unwrap_or_else(|| panic!("{unit} never compiled"));
        assert!(
            started >= added,
            "{unit} compiled from {started} ns, before the listed sources' add ended at {added} ns"
        );
    }
    let listed = &built.units[MAKER].output;
    let valid = runtime().block_on(
        world
            .store
            .query_valid(&[listed.clone(), plan.source().clone()]),
    );
    assert_eq!(
        valid.unwrap().len(),
        2,
        "the store lacks a listed source after the build"
    );
    let cache = shikumi_state::CacheDir::new(world.directory.path().join("cache"));
    let read = built.cached[&built.units[READER].output].copy(&cache);
    let inode: u64 = std::fs::read_to_string(read.join("inode"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let in_store = std::fs::metadata(world.store.dir().display(listed))
        .unwrap()
        .ino();
    assert_eq!(
        inode, in_store,
        "the reader was shown another copy of the listed source than the store's"
    );
    assert_eq!(
        std::fs::read_to_string(read.join("x")).unwrap(),
        "listed input\n",
        "the reader read the listed input"
    );
}
