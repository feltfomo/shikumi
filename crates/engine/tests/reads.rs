//! the source-reads index through the engine, which finds a unit again by what it read after
//! something it was given but doesn't read changes.

use std::collections::BTreeSet;
use std::num::NonZeroUsize;
use std::panic::Location;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
use shikumi_engine::{Built, Choice, Engine, Pair, Plan, Unit};
use shikumi_state::{Database, Provenance, WallClock};
use shikumi_testing::runtime;
use shikumi_trace::{Outcome, Run, Trace};
use shikumi_transport::{MemoryHold, MemoryStore};

mod common;
#[path = "common/config.rs"]
mod config;

/// a unit that reads `read` and is given `exposed` beside it, which it never reads, as a compile
/// is given its package's whole source, and a dependent of it. the unit records what it read in
/// its output, as the Rust builder does.
struct Exposing {
    store: common::Store,
    units: Vec<Unit>,
    read: Mutex<String>,
    exposed: Mutex<String>,
    /// whether the unit's runs say what they read.
    say: bool,
}

impl Exposing {
    fn new(store: common::Store, say: bool) -> Self {
        Self {
            store,
            units: vec![
                Unit {
                    name: "exposing".to_owned(),
                    inputs: vec![],
                },
                Unit {
                    name: "dependent".to_owned(),
                    inputs: vec![0],
                },
            ],
            read: Mutex::new("one".to_owned()),
            exposed: Mutex::new("a".to_owned()),
            say,
        }
    }

    fn set(&self, read: &str, exposed: &str) {
        *self.read.lock().unwrap() = read.to_owned();
        *self.exposed.lock().unwrap() = exposed.to_owned();
    }

    fn script(&self, unit: usize, input: Option<&StorePath>) -> String {
        let bb = self.store.busybox_program();
        match unit {
            0 => {
                format!("{bb} mkdir $out; echo $READ > $out/data; echo \"read $READ\" > $out/reads")
            }
            _ => format!(
                "{bb} cat {}/data > $out",
                self.store
                    .dir()
                    .display(input.expect("the dependent reads the unit"))
            ),
        }
    }
}

impl Plan for Exposing {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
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
            self.store.busybox.clone(),
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(
            self.store.in_directory(&self.script(unit, inputs.first())),
        ));
        if unit == 0 {
            action = action
                .env("READ", Template::text(self.read.lock().unwrap().clone()))
                .map_err(|e| e.to_string())?
                .env(
                    "EXPOSED",
                    Template::text(self.exposed.lock().unwrap().clone()),
                )
                .map_err(|e| e.to_string())?;
        }
        for input in inputs {
            action = action.input(input.clone());
        }
        Ok(action)
    }

    // everything but what the unit is given and doesn't read, which here is its script.
    fn source_reads_key(&self, unit: usize, _: &[StorePath], _: &Action) -> Option<Sha256> {
        (unit == 0).then(|| Sha256::digest(self.script(0, None).as_bytes()))
    }

    fn source_reads_hold(&self, unit: usize, reads: &str) -> bool {
        unit == 0 && reads == format!("read {}\n", self.read.lock().unwrap())
    }

    fn source_reads_of(
        &self,
        unit: usize,
        _: &Action,
        output: &std::path::Path,
        _: &BTreeSet<StorePath>,
    ) -> Option<String> {
        (unit == 0 && self.say)
            .then(|| std::fs::read_to_string(output.join("reads")).ok())
            .flatten()
    }
}

struct World {
    _directory: tempfile::TempDir,
    engine: Engine<MemoryStore>,
    store: common::Store,
    database: Database,
}

impl World {
    async fn new() -> Self {
        Self::with(Choice::Edit).await
    }

    async fn with(choice: Choice) -> Self {
        Self::at(choice, WallClock::host()).await
    }

    async fn at(choice: Choice, clock: WallClock) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite"))
            .unwrap()
            .with_clock(clock);
        let store = common::Store::new();
        let (engine, fallback) = Engine::new(
            store.shared(),
            database.clone(),
            config::config(
                store.dir().clone(),
                directory.path(),
                NonZeroUsize::new(2).unwrap(),
                choice,
            ),
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        Self {
            _directory: directory,
            engine,
            store,
            database,
        }
    }

    async fn build<P: Plan>(&self, plan: &Arc<P>) -> Built<MemoryHold> {
        self.engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap()
    }
}

fn ran(built: &Built<MemoryHold>) -> Vec<bool> {
    built
        .units
        .iter()
        .map(|unit| matches!(unit.outcome, Outcome::Ran { .. }))
        .collect()
}

// what the unit doesn't read changes its action, and with it its derivation, so the action index
// misses. what it read still holds, so the run that read it gives the output. the dependent, whose
// input is that same output, is found by its own derivation.
#[test]
fn a_change_to_what_a_unit_doesnt_read_reuses_it_by_what_it_read() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Exposing::new(world.store.clone(), true));
        let first = world.build(&plan).await;
        assert_eq!(ran(&first), [true, true]);
        drop(first);
        plan.set("one", "b");
        let second = world.build(&plan).await;
        assert_eq!(
            ran(&second),
            [false, false],
            "a change to what the unit doesn't read ran it again"
        );
        let output = second.units[0].output.clone();
        drop(second);
        plan.set("two", "b");
        let third = world.build(&plan).await;
        assert_eq!(
            ran(&third),
            [true, true],
            "a change to what it read was missed"
        );
        assert_ne!(third.units[0].output, output);
    });
}

// reusing a run's reads keeps them fresh, but a set recorded a moment ago is far from its bound,
// so the build that reuses it writes nothing. only a set older than its share of the bound is
// refreshed, once, when the build ends.
#[test]
fn reusing_freshly_recorded_reads_writes_nothing() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Exposing::new(world.store.clone(), true));
        drop(world.build(&plan).await);
        plan.set("one", "b");
        let before = world.database.writes();
        let second = world.build(&plan).await;
        assert_eq!(ran(&second), [false, false]);
        assert_eq!(
            world.database.writes(),
            before,
            "a build that reused fresh reads wrote to the database"
        );
    });
}

// reads go once nothing has used them for thirty days, however long ago their run was. each round
// here, eight days after the last, records a run of its own, which is when old reads go.
#[test]
fn reads_a_build_keeps_reusing_never_expire() {
    const DAY_MS: i64 = 24 * 60 * 60 * 1000;
    runtime().block_on(async {
        let day = Arc::new(AtomicI64::new(0));
        let clock = WallClock::reading({
            let day = Arc::clone(&day);
            move || day.load(Ordering::Relaxed) * DAY_MS
        });
        let world = World::at(Choice::Edit, clock).await;
        let plan = Arc::new(Exposing::new(world.store.clone(), true));
        drop(world.build(&plan).await);
        for round in 1..=6 {
            day.store(round * 8, Ordering::Relaxed);
            plan.set(&format!("round {round}"), "a");
            assert!(ran(&world.build(&plan).await)[0]);
            plan.set("one", &format!("round {round}"));
            assert!(
                !ran(&world.build(&plan).await)[0],
                "reads reused eight days before were gone on day {}",
                round * 8
            );
        }
    });
}

// a run that can't say what it read records nothing, so a unit like it runs again whenever its
// action changes. it's the control for the reuse above.
#[test]
fn a_run_that_says_nothing_of_its_reads_is_found_only_by_its_action() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Exposing::new(world.store.clone(), false));
        drop(world.build(&plan).await);
        plan.set("one", "b");
        let second = world.build(&plan).await;
        assert!(ran(&second)[0]);
    });
}

/// a unit's action, busybox running `script`, given `env`, reading `inputs`.
fn shell(
    store: &common::Store,
    name: &str,
    script: String,
    env: &[(&str, String)],
    inputs: &[StorePath],
) -> Result<Action, String> {
    let mut action = Action::new(
        StoreName::new(name.to_owned()).map_err(|e| e.to_string())?,
        Family::new("test").map_err(|e| e.to_string())?,
        Work::Compile,
        Writes::Directory,
        "x86_64-linux",
        Program {
            package: store.busybox.clone(),
            path: "bin/busybox".to_owned(),
        },
        store.busybox.clone(),
    )
    .arg("sh")
    .arg("-c")
    .arg(Template::text(store.in_directory(&script)));
    for (variable, value) in env {
        action = action
            .env(*variable, Template::text(value.clone()))
            .map_err(|e| e.to_string())?;
    }
    for input in inputs {
        action = action.input(input.clone());
    }
    Ok(action)
}

const RELEASED: &str = "metadata written";

/// a library's two units as a backend pairs them, a dependent compiled against the metadata, and a
/// binary linking the codegen unit's output with the dependent's.
///
/// each of the pair is given `exposed`, which its program writes into the metadata both outputs
/// hold. rustc hashes what a crate makes of its source into its crate hash the same way (its HIR
/// at 1.99.0, its encoded metadata at 1.100.0). each is also given `notes`, which neither reads.
/// the metadata unit's runs say what they read. the codegen unit's do only where `codegen_reads`
/// says, as an rlib that names its source's store path doesn't.
struct Paired {
    store: common::Store,
    units: Vec<Unit>,
    pairs: Vec<Pair>,
    exposed: Mutex<String>,
    notes: Mutex<String>,
    codegen_reads: bool,
    /// whether each run writes a number of its own into the metadata, so two runs of one action
    /// give two outputs, as two seeded compiles of one crate can.
    salted: bool,
}

impl Paired {
    fn new(store: common::Store, codegen_reads: bool) -> Self {
        let unit = |name: &str, inputs: &[usize]| Unit {
            name: name.to_owned(),
            inputs: inputs.to_vec(),
        };
        Self {
            store,
            units: vec![
                unit("meta", &[]),
                unit("code", &[]),
                unit("dependent", &[0]),
                unit("binary", &[1, 2]),
            ],
            pairs: vec![Pair {
                metadata: 0,
                codegen: 1,
                line: RELEASED.to_owned(),
                files: vec!["lib.rmeta".to_owned(), "reads".to_owned()],
            }],
            exposed: Mutex::new("a".to_owned()),
            notes: Mutex::new("a".to_owned()),
            codegen_reads,
            salted: false,
        }
    }

    fn salted(self) -> Self {
        Self {
            salted: true,
            ..self
        }
    }
}

impl Plan for Paired {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let at = |input: usize| self.store.dir().display(&inputs[input]);
        let salt = if self.salted { " $RANDOM$RANDOM" } else { "" };
        let metadata = format!(
            "{bb} mkdir $out; echo $EXPOSED{salt} > $out/lib.rmeta; echo read > $out/reads"
        );
        let (script, env) = match unit {
            0 => (metadata, true),
            1 => (
                format!("{metadata}; echo '{RELEASED}'; echo code > $out/lib.rlib"),
                true,
            ),
            2 => (format!("{bb} cat {}/lib.rmeta > $out", at(0)), false),
            _ => (
                format!("{bb} cat {}/lib.rmeta {}/out > $out", at(0), at(1)),
                false,
            ),
        };
        let exposed = self.exposed.lock().unwrap().clone();
        let notes = self.notes.lock().unwrap().clone();
        let env = if env {
            vec![("EXPOSED", exposed), ("NOTES", notes)]
        } else {
            Vec::new()
        };
        shell(&self.store, &self.units[unit].name, script, &env, inputs)
    }

    fn source_reads_key(&self, unit: usize, _: &[StorePath], _: &Action) -> Option<Sha256> {
        (unit < 2).then(|| Sha256::digest(format!("unit {unit}").as_bytes()))
    }

    fn source_reads_hold(&self, unit: usize, reads: &str) -> bool {
        unit < 2 && reads == "read\n"
    }

    fn source_reads_of(
        &self,
        unit: usize,
        _: &Action,
        output: &std::path::Path,
        _: &BTreeSet<StorePath>,
    ) -> Option<String> {
        (unit == 0 || unit == 1 && self.codegen_reads)
            .then(|| std::fs::read_to_string(output.join("reads")).ok())
            .flatten()
    }
}

// the metadata unit's run recorded what it read and the codegen unit's didn't, so after a change
// to what neither reads, the metadata unit alone has a source-reads hit. reusing it beside a
// codegen unit run from the new action would give the binary a codegen output whose metadata
// differs from what the dependent was compiled against, as E0460 refuses for Rust. a pair is
// reused or run as one, so both run, fused, and agree.
#[test]
fn a_pair_whose_one_side_is_found_by_its_reads_runs_as_one() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Paired::new(world.store.clone(), false));
        let first = world.build(&plan).await;
        assert_eq!(ran(&first), [true; 4]);
        drop(first);
        *plan.exposed.lock().unwrap() = "b".to_owned();
        let second = world.build(&plan).await;
        assert_eq!(
            ran(&second),
            [true; 4],
            "the metadata unit was reused beside a codegen unit run from another action"
        );
        for unit in [0, 1] {
            assert!(
                matches!(
                    second.units[unit].outcome,
                    Outcome::Ran {
                        run: Run::OwnedSandbox { fused: true, .. },
                        ..
                    }
                ),
                "unit {unit} didn't run in its pair's one process"
            );
        }
    });
}

// a pair both of whose units are found by their reads after a change to what neither reads is
// reused whole, its codegen output's recorded partner being the metadata output found beside it.
#[test]
fn a_pair_both_of_whose_units_are_found_by_their_reads_is_reused() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Paired::new(world.store.clone(), true));
        let first = world.build(&plan).await;
        assert_eq!(ran(&first), [true; 4]);
        drop(first);
        *plan.notes.lock().unwrap() = "b".to_owned();
        let second = world.build(&plan).await;
        assert_eq!(
            ran(&second),
            [false; 4],
            "a pair found by its reads ran though its partner is recorded"
        );
    });
}

/// the derivation of each of the pair's units, which take no inputs.
fn pair_derivations(world: &World, plan: &Paired) -> [StorePath; 2] {
    [0, 1].map(|unit| {
        plan.action(unit, &[])
            .unwrap()
            .derivation(world.store.dir())
            .unwrap()
            .path()
            .clone()
    })
}

// two writers of one action's pair, as two worktrees building one crate at once can be. the
// action index ends up naming the second run's metadata output and the first run's codegen
// output, whose compile released other metadata, as two seeded compiles of one crate can give
// other crate hashes. the pair isn't reused on that, since a dependent built on the one and a
// link of the other would disagree, as E0460 refuses for Rust. it runs as one. the interleaving
// is written into the index, so nothing here races.
#[test]
fn a_pair_the_index_names_from_two_runs_runs_as_one() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Paired::new(world.store.clone(), false).salted());
        let [metadata, codegen] = pair_derivations(&world, &plan);
        let first = world.build(&plan).await;
        assert_eq!(ran(&first), [true; 4]);
        let (first_metadata, first_codegen) =
            (first.units[0].output.clone(), first.units[1].output.clone());
        drop(first);
        // the second writer runs the same action again, once its entries are gone.
        let forgotten = [
            (metadata.clone(), first_metadata.clone()),
            (codegen.clone(), first_codegen.clone()),
        ];
        world
            .database
            .write_blocking(move |write| write.forget_actions(&forgotten))
            .await
            .unwrap();
        let second = world.build(&plan).await;
        assert_eq!(ran(&second)[..2], [true, true]);
        assert_ne!(
            second.units[0].output, first_metadata,
            "the two runs gave one metadata output, so this test can't tell them apart"
        );
        drop(second);
        // the first writer's codegen entry lands last.
        let late = [shikumi_state::Binding {
            derivation: codegen,
            output: first_codegen,
            origin: shikumi_state::Origin::Asserted,
        }];
        world
            .database
            .write_blocking(move |write| write.record_actions(&late))
            .await
            .unwrap();
        let third = world.build(&plan).await;
        assert_eq!(
            ran(&third)[..2],
            [true, true],
            "the pair was reused with its two outputs from two runs"
        );
        for unit in [0, 1] {
            assert!(
                matches!(
                    third.units[unit].outcome,
                    Outcome::Ran {
                        run: Run::OwnedSandbox { fused: true, .. },
                        ..
                    }
                ),
                "unit {unit} didn't run in its pair's one process"
            );
        }
        drop(third);
        // the pair it ran as one is its own partner, so the next build reuses it whole.
        let fourth = world.build(&plan).await;
        assert_eq!(ran(&fourth), [false; 4]);
    });
}

// a database from before partners were recorded names no pair's partner, so a pair whose outputs
// the index still names runs as one once, and is reused whole after.
#[test]
fn a_pair_with_no_recorded_partner_runs_as_one_once() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Paired::new(world.store.clone(), false));
        let first = world.build(&plan).await;
        assert_eq!(ran(&first), [true; 4]);
        let codegen = [first.units[1].output.clone()];
        drop(first);
        world
            .database
            .write_blocking(move |write| write.forget_partners(&codegen))
            .await
            .unwrap();
        let second = world.build(&plan).await;
        assert_eq!(
            ran(&second)[..2],
            [true, true],
            "a pair with no partner was reused"
        );
        drop(second);
        let third = world.build(&plan).await;
        assert_eq!(ran(&third), [false; 4]);
    });
}

/// a unit whose action exposes more than it reads, as [`Exposing`] is, and a dependent that's
/// given what the unit doesn't read as well, as an integration test is given its package's whole
/// source. a change to it rebuilds the dependent on top of the unit's found output. a derivation a
/// store held in memory builds holds only its own path, so the unit says what it read from its
/// action.
struct Resting {
    store: common::Store,
    units: Vec<Unit>,
    exposed: Mutex<String>,
}

impl Plan for Resting {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        let exposed = vec![("EXPOSED", self.exposed.lock().unwrap().clone())];
        shell(
            &self.store,
            &self.units[unit].name,
            format!("unit {unit}"),
            &exposed,
            inputs,
        )
    }

    fn source_reads_key(&self, unit: usize, _: &[StorePath], _: &Action) -> Option<Sha256> {
        (unit == 0).then(|| Sha256::digest(b"unit 0"))
    }

    fn source_reads_hold(&self, unit: usize, reads: &str) -> bool {
        unit == 0 && reads == "read one\n"
    }

    fn source_reads_of(
        &self,
        unit: usize,
        _: &Action,
        _: &std::path::Path,
        _: &BTreeSet<StorePath>,
    ) -> Option<String> {
        (unit == 0).then(|| "read one\n".to_owned())
    }
}

// under the executor whose outputs are built, an output found through the source-reads index
// stands for an action no sandbox ran, so the dependent a derivation builds on it is asserted. a
// cold build of the same inputs could give the unit, and the dependent, other bytes, and the push
// path refuses an asserted output.
#[test]
fn what_a_derivation_builds_on_an_output_found_by_its_reads_is_asserted() {
    runtime().block_on(async {
        let world = World::with(Choice::Derivations).await;
        let plan = Arc::new(Resting {
            store: world.store.clone(),
            units: vec![
                Unit {
                    name: "exposing".to_owned(),
                    inputs: vec![],
                },
                Unit {
                    name: "dependent".to_owned(),
                    inputs: vec![0],
                },
            ],
            exposed: Mutex::new("a".to_owned()),
        });
        let first = world.build(&plan).await;
        for unit in &first.units {
            assert_eq!(
                unit.outcome,
                Outcome::Ran {
                    run: Run::Derivation,
                    provenance: Provenance::Built,
                }
            );
        }
        drop(first);
        *plan.exposed.lock().unwrap() = "b".to_owned();
        let second = world.build(&plan).await;
        assert_eq!(second.units[0].outcome, Outcome::Reused);
        assert_eq!(
            second.units[1].outcome,
            Outcome::Ran {
                run: Run::Derivation,
                provenance: Provenance::Asserted,
            },
            "a derivation built on an output found by its reads was recorded built"
        );
    });
}

/// a unit and a dependent keyed by its reads, which notes each thread that makes its key, and
/// the pool job each of its actions and keys is made in, by the job's site.
struct Keyed {
    store: common::Store,
    units: Vec<Unit>,
    keyed_on: Mutex<Vec<std::thread::ThreadId>>,
    made_in: Mutex<Vec<(usize, Option<&'static Location<'static>>)>>,
}

impl Keyed {
    fn new(store: common::Store) -> Self {
        Self {
            store,
            units: vec![
                Unit {
                    name: "made".to_owned(),
                    inputs: vec![],
                },
                Unit {
                    name: "keyed".to_owned(),
                    inputs: vec![0],
                },
            ],
            keyed_on: Mutex::new(Vec::new()),
            made_in: Mutex::new(Vec::new()),
        }
    }

    fn made_in(&self, unit: usize) {
        self.made_in
            .lock()
            .unwrap()
            .push((unit, shikumi_parallel::site()));
    }
}

impl Plan for Keyed {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
        self.made_in(unit);
        let bb = self.store.busybox_program();
        let script = match unit {
            0 => format!("{bb} mkdir $out; echo made > $out/data"),
            _ => format!(
                "{bb} mkdir $out; {bb} cat {}/data > $out/data",
                self.store.dir().display(&inputs[0])
            ),
        };
        shell(&self.store, &self.units[unit].name, script, &[], inputs)
    }

    fn source_reads_key(&self, unit: usize, _: &[StorePath], _: &Action) -> Option<Sha256> {
        self.keyed_on
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        self.made_in(unit);
        (unit == 1).then(|| Sha256::digest(b"dependent"))
    }
}

// a unit whose input the build makes is looked up as its task starts, and its key, which hashes
// its whole action, is made then on the pool, as the walk makes the keys of the units it looks
// up. the runtime's one thread, here the test's, runs every unit's task and makes no key.
#[test]
fn a_unit_s_reads_key_is_made_off_the_runtime_s_thread() {
    let runtime_thread = std::thread::current().id();
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Keyed::new(world.store.clone()));
        let built = world.build(&plan).await;
        assert_eq!(ran(&built), [true, true]);
        let keyed_on = plan.keyed_on.lock().unwrap().clone();
        assert_eq!(keyed_on.len(), 2, "each unit's key was made once");
        assert!(
            !keyed_on.contains(&runtime_thread),
            "a unit's key was made on the runtime's thread"
        );
    });
}

// a unit the walk didn't look up makes its action and, once the index misses it, its key in one
// job of the pool. each job ends in a wake the runtime's thread is scheduled for, and a unit's
// decision hands back to it once. each site starts one job of a unit's decision, so the unit's
// sites count its jobs.
#[test]
fn a_unit_s_action_and_key_are_made_in_one_job_of_the_pool() {
    runtime().block_on(async {
        let world = World::new().await;
        let plan = Arc::new(Keyed::new(world.store.clone()));
        let built = world.build(&plan).await;
        assert_eq!(ran(&built), [true, true]);
        let made_in = plan.made_in.lock().unwrap().clone();
        let sites: Vec<_> = made_in.iter().filter(|(unit, _)| *unit == 1).collect();
        assert_eq!(
            sites.len(),
            2,
            "the unit's action and key were each made once"
        );
        assert!(
            sites.iter().all(|(_, site)| site.is_some()),
            "the unit's action or key was made outside a job of the pool: {sites:?}"
        );
        let jobs: BTreeSet<_> = sites
            .iter()
            .filter_map(|(_, site)| site.map(|site| (site.file(), site.line())))
            .collect();
        assert_eq!(
            jobs.len(),
            1,
            "the unit's action and key were made in more than one job, each handing back: {jobs:?}"
        );
    });
}
