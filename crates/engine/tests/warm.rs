//! the owned sandbox's warm state, against a store held in memory that keeps its paths on disk: a
//! unit is seeded from its worktree's own session first and the store's snapshot after, never from
//! one that changed since it was kept or published, never across keys, and concurrent builds of one
//! unit each publish a whole snapshot or none.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{NarNode, References, Sha256, StoreName, StorePath};
use shikumi_engine::{
    Asked, Built, Choice, Config, Engine, Guard, Pair, Plan, Rooting, Unit, Warm,
};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_testing::{running, runtime};
use shikumi_trace::Trace;
use shikumi_transport::{MemoryHold, MemoryStore, Operation, StoreTransport};
use tokio::io::AsyncReadExt;

mod common;

/// where the unit finds its warm directory.
/// the name the engine lends a run its directory under, inside its output.
const IN_OUTPUT: &str = ".session";
/// where a test's program finds its directory: `w`, set before anything moves `$out`.
const AT: &str = "$w";
/// inside the warm directory, the session before the one a finished run leaves, which the next
/// run removes, as rustc 1.99.0 deletes every finished session but its own and the most recent
/// other.
const PREVIOUS: &str = "previous";

/// one unit that writes what its warm directory held when it started, then leaves `tag` there,
/// replacing the file by a rename rather than writing it in place, as rustc finishes a session,
/// with a reads file saying it finished, as the Rust builder's sessions do. its output is
/// `{name}` alone unless `seen` says to write the seed into it.
struct Warmed {
    units: Vec<Unit>,
    tag: String,
    key: Sha256,
    store: common::Store,
    /// whether the output names the seed; a unit whose output mustn't change writes a constant.
    seen: bool,
    /// whether what an earlier run read suits this one's environment, as a changed variable the
    /// crate read doesn't.
    fits: bool,
    /// whether the program fails after writing its directory, as a compile of a broken edit does.
    fails: bool,
    /// whether the program leaves a directory where its reads file goes, so reading it fails with
    /// an error other than its absence, whoever the test runs as.
    unreadable: bool,
    /// whether the program keeps a work product in a session of its own, linked from the newest
    /// earlier session where there is one, as rustc does with a codegen unit it reuses.
    product: bool,
    /// whether it removes and leaves an older session holding a hard link to a work product it
    /// keeps.
    linked: bool,
}

impl Warmed {
    fn new(store: &common::Store, tag: &str, key: u8, seen: bool) -> Self {
        Self {
            units: vec![Unit {
                name: "warmed".to_owned(),
                inputs: vec![],
            }],
            tag: tag.to_owned(),
            key: Sha256::from_bytes([key; 32]),
            store: store.clone(),
            seen,
            fits: true,
            fails: false,
            unreadable: false,
            product: false,
            linked: false,
        }
    }
}

/// `script` in its output's directory, with `w` naming the directory its run was lent.
fn lent(store: &common::Store, script: &str) -> String {
    format!("w=$out/{IN_OUTPUT}; {}", store.in_directory(script))
}

impl Plan for Warmed {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, _unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let output = if self.seen {
            format!("{{ {bb} cat {AT}/state 2>/dev/null || echo none; }} > $out")
        } else {
            "echo constant > $out".to_owned()
        };
        let end = if self.fails {
            // a failed compile works in a session of its own beside the one it was given, as
            // rustc 1.99.0 does (`rustc_incremental/src/persist/fs.rs`), and finishes none of it.
            format!(
                "{bb} mkdir {AT}/s-working; echo {tag} > {AT}/s-working/state; exit 1",
                tag = self.tag
            )
        } else if self.unreadable {
            format!(
                "echo {tag} > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; \
                 {bb} mkdir {AT}/reads",
                tag = self.tag
            )
        } else {
            // with `linked`, the run removes the older session it was lent, as rustc deletes all
            // but the most recent other, and leaves one in its place: each holds a hard link to a
            // work product every run keeps, as a replaced rustc session's work products are links
            // to the ones the newer session reused, so the removal changes a kept file's ctime
            // inside the run.
            let previous = if self.linked {
                format!(
                    "{bb} rm -rf {AT}/{PREVIOUS}; {{ {bb} test -e {AT}/work || echo w > {AT}/work; }}; \
                     {bb} mkdir {AT}/{PREVIOUS}; {bb} ln {AT}/work {AT}/{PREVIOUS}/link; "
                )
            } else {
                String::new()
            };
            format!(
                "echo {tag} > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; \
                 {previous}echo finished > {AT}/reads",
                tag = self.tag
            )
        };
        // as rustc does, each run works in a session of its own and links the work product from
        // the newest earlier one into it, under the new session's name, leaving that one beside.
        let product = if self.product {
            format!(
                "last=none; for s in {AT}/s-*; do last=$s; done; {bb} mkdir {AT}/s-{tag}; \
                 if [ -e $last/product.o ]; then {bb} ln $last/product.o {AT}/s-{tag}/product.o; \
                 else echo {tag} > {AT}/s-{tag}/product.o; fi; ",
                tag = self.tag
            )
        } else {
            String::new()
        };
        let script = format!("{bb} rm -f {AT}/reads; {product}{output}; {end}");
        Ok(Action::new(
            StoreName::new("warmed".to_owned()).map_err(|e| e.to_string())?,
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
        .arg(Template::text(lent(&self.store, &script))))
    }

    fn warm(
        &self,
        _unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        Some(Warm {
            key: self.key,
            in_output: PathBuf::from(IN_OUTPUT),
            reads: PathBuf::from("reads"),
            env: env.clone(),
        })
    }

    fn suits(&self, _env: &BTreeMap<String, String>, _reads: &str) -> Result<(), String> {
        if self.fits {
            Ok(())
        } else {
            Err("`SHK_READ` isn't what the session's compile read".to_owned())
        }
    }
}

struct World {
    directory: tempfile::TempDir,
    store: common::Store,
    database: Database,
}

impl World {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let store = common::Store::new();
        Self {
            directory,
            store,
            database,
        }
    }

    /// a worktree's sessions directory, by name.
    fn sessions(&self, worktree: &str) -> PathBuf {
        self.directory.path().join(worktree).join("sessions")
    }

    /// an engine with a work directory of its own, as each command's is in practice: run
    /// directories and jobservers are numbered within a process.
    async fn engine(&self, sessions: Option<PathBuf>) -> Engine<MemoryStore> {
        let work = tempfile::tempdir_in(self.directory.path()).unwrap().keep();
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(work),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                queued: shikumi_engine::QUEUED,
                sessions,
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        engine
    }

    /// builds `plan` and returns its one output's contents and the snapshots it published.
    async fn build(
        &self,
        engine: &Engine<MemoryStore>,
        plan: Warmed,
    ) -> (String, BTreeSet<StorePath>) {
        let (text, built) = self.built(engine, plan).await;
        (text, built.snapshots)
    }

    /// builds `plan`, returning its first output's contents and the whole build.
    async fn built(
        &self,
        engine: &Engine<MemoryStore>,
        plan: impl Plan,
    ) -> (String, Built<MemoryHold>) {
        let built = engine
            .build(
                Arc::new(plan),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&self.nar(&built.units[0].output).await).into_owned();
        (text, built)
    }

    async fn nar(&self, path: &StorePath) -> Vec<u8> {
        let info = self
            .store
            .query_path_info(std::slice::from_ref(path))
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mut bytes = Vec::new();
        self.store
            .read_nar(&info)
            .read_to_end(&mut bytes)
            .await
            .unwrap();
        bytes
    }

    fn snapshot(&self, key: u8) -> Option<StorePath> {
        self.database
            .read(|read| read.snapshot(&Sha256::from_bytes([key; 32])))
            .unwrap()
            .map(|snapshot| snapshot.path)
    }
}

/// what a NAR of a unit's output says it was seeded with.
fn seeded_with(output: &str) -> &'static str {
    for tag in ["first", "second", "own", "tampered", "none"] {
        if output.contains(&format!("{tag}\n")) {
            return tag;
        }
    }
    panic!("the output names no seed: {output:?}")
}

// the worktree's own session seeds the next build of the same key, and a build in a worktree
// without one falls back to the store snapshot the first build published.
#[test]
fn a_build_seeds_from_its_worktrees_session_and_another_from_the_snapshot() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let (first, published) = world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        assert_eq!(seeded_with(&first), "none");
        assert_eq!(published.len(), 1, "an empty start publishes its session");
        let (second, published) = world
            .build(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(seeded_with(&second), "first");
        assert!(
            published.is_empty(),
            "a build from its own session publishes nothing"
        );
        let other = world.engine(Some(world.sessions("b"))).await;
        let (third, _) = world
            .build(&other, Warmed::new(&world.store, "third", 1, true))
            .await;
        assert_eq!(
            seeded_with(&third),
            "first",
            "another worktree falls back to the snapshot the first build published"
        );
    });
}

// a unit's warm work is traced as its seed, then its publish if it publishes, then its keep, each
// a span of its own, so a build's end can be told apart into publishing and keeping.
#[test]
fn a_unit_s_publish_and_keep_are_each_a_span_of_their_own() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let warm_spans = |trace: &Trace| -> usize {
            trace
                .finish()
                .unwrap()
                .spans
                .iter()
                .filter(|span| {
                    span.step() == shikumi_trace::Step::IncrementalState && span.unit().is_some()
                })
                .count()
        };
        let mut counts = Vec::new();
        for tag in ["first", "second"] {
            let trace = Arc::new(Trace::start());
            engine
                .build(
                    Arc::new(Warmed::new(&world.store, tag, 1, true)),
                    &trace,
                    shikumi_trace::Chain::start(),
                )
                .await
                .unwrap();
            counts.push(warm_spans(&trace));
        }
        assert_eq!(
            counts,
            [3, 2],
            "the first build seeds, publishes and keeps; the second, from its own session, \
             seeds and keeps"
        );
    });
}

// a run finds its session inside its output, where it writes its state, and the output the store
// gets holds what the program wrote there and nothing of the session; the next run finds that
// state in its own output.
#[test]
fn a_session_lent_to_an_output_is_taken_out_before_the_output_is_added() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let (text, _) = world
            .built(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        assert!(
            text.contains("none"),
            "the first run's output is what it wrote"
        );
        assert!(
            !text.contains(IN_OUTPUT) && !text.contains("first"),
            "the output the store got holds the session lent to it"
        );
        let (text, _) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert!(
            text.contains("first"),
            "the next run wasn't lent the kept session"
        );
        assert!(!text.contains(IN_OUTPUT));
    });
}

// a finished run leaves nothing for a remover: the sessions directory's set-aside holds only what
// a keep replaced, and the next build seeds from the session kept. what a crash leaves there, such
// as a tree a remover stopped part way through, a remover takes, and then the directory.
#[test]
fn a_finished_run_leaves_nothing_to_remove_and_a_remover_takes_a_torn_tree() {
    let world = World::new();
    let sessions = world.sessions("a");
    runtime().block_on(async {
        let engine = world.engine(Some(sessions.clone())).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        assert!(
            !shikumi_engine::has_set_aside(&sessions),
            "a finished run left something for a remover"
        );
        let (second, _) = world
            .build(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(
            seeded_with(&second),
            "first",
            "the kept session didn't check out"
        );
    });
    let aside = sessions.join(".set-aside");
    let torn = aside.join("12-0");
    std::fs::create_dir_all(torn.join("old")).unwrap();
    std::fs::write(torn.join("old/kept"), "left").unwrap();
    assert!(shikumi_engine::has_set_aside(&sessions));
    shikumi_engine::remove_set_aside(&sessions).unwrap();
    assert!(!aside.exists() && !shikumi_engine::has_set_aside(&sessions));
    assert_eq!(shikumi_engine::remove_set_aside(&sessions).unwrap(), 0);
}

// rustc removes the older of the sessions it was lent inside its own run, after the engine checked
// what it lent and before the keep records what it left, so the change that removal makes to a
// kept work product, linked from the removed session, never reads as a change since the keep: each
// next build seeds from its worktree's own session, never from the snapshot.
#[test]
fn a_session_rustc_collects_inside_its_run_stays_seedable() {
    let world = World::new();
    let sessions = world.sessions("a");
    runtime().block_on(async {
        let engine = world.engine(Some(sessions.clone())).await;
        let linked = |tag: &str| Warmed {
            linked: true,
            ..Warmed::new(&world.store, tag, 1, true)
        };
        world.build(&engine, linked("first")).await;
        for (tag, seed) in [("second", "first"), ("third", "second")] {
            let (run, built) = world.built(&engine, linked(tag)).await;
            assert_eq!(seeded_with(&run), seed);
            assert_eq!(
                built.seeds.own, 1,
                "the kept session read as changed once rustc removed its older session, so the \
                 build seeded from the snapshot"
            );
        }
    });
}

// a seeded run's session counts as reused exactly the work products it kept from its seed, as
// rustc keeps a codegen unit it didn't need to build again: none from an empty start, and in a
// seeded run neither the files it wrote again nor the ones it removed.
#[test]
fn a_seeded_build_counts_the_work_products_it_kept_from_its_seed() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        // linked, the run also keeps an older session beside, sharing an inode with the seed under
        // the seed's own name, which kept nothing new.
        let plan = |tag: &str| Warmed {
            product: true,
            linked: true,
            ..Warmed::new(&world.store, tag, 1, true)
        };
        let (_, first) = world.built(&engine, plan("first")).await;
        assert_eq!((first.seeds.own, first.reused), (0, 0));
        let (_, second) = world.built(&engine, plan("second")).await;
        assert_eq!(second.seeds.own, 1);
        assert_eq!(second.reused, 1, "only the work product outlived its seed");
        let (_, unseeded) = world
            .built(&engine, Warmed::new(&world.store, "x", 2, true))
            .await;
        assert_eq!(
            unseeded.reused, 0,
            "a run with nothing to reuse reused nothing"
        );
        // the same seeded run handed to the worktree's owner: the build counts nothing it didn't
        // keep, and the owner, keeping it, counts what the build would have.
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let pending = world.directory.path().join("pending");
        let rooting = Rooting {
            generations: generations.clone(),
            cached: false,
            late: Some(shikumi_engine::Late {
                pending: shikumi_engine::WorkPlace::on_disk(pending.clone()),
            }),
            interrupt: None,
        };
        let mut handing = engine
            .build_rooted(
                Arc::new(plan("third")),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert_eq!(handing.seeds.own, 1);
        assert_eq!(handing.reused, 0, "the build counted a keep it handed over");
        let keeps = handed_keeps(&mut handing);
        assert_eq!(keeps.len(), 1, "the build handed its owner no keep");
        drop(handing);
        let mut owner = shikumi_engine::Owner::hold(
            world.store.shared(),
            world.database.clone(),
            world.store.dir().clone(),
            generations.dir(),
            vec![pending],
        )
        .await
        .unwrap();
        let owned = Trace::start();
        let kept = owner.keep_runs(keeps, &owned).await;
        assert_eq!(kept.warnings, Vec::<String>::new());
        assert_eq!(
            kept.reused, 1,
            "the owner's keep counted other than the build's would have"
        );
        // the keep is a span of its run's in the owner's trace, so when its key's lock went
        // reads against the next build's seeds.
        let mut bytes = Vec::new();
        owned.finish().unwrap().write(&mut bytes).unwrap();
        let keeps: Vec<_> = shikumi_trace::read(std::str::from_utf8(&bytes).unwrap())
            .unwrap()
            .into_iter()
            .filter_map(|line| match line {
                shikumi_trace::Line::Span(span)
                    if span.step() == shikumi_trace::Step::IncrementalState =>
                {
                    span.unit().map(|unit| unit.as_str().to_owned())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            keeps,
            ["warmed"],
            "the owner's trace has no span of the run it kept"
        );
    });
}

// a handed run's keep lets its key go while the worktree's compilers run, so the next build seeds
// from the session in its key's slot rather than slowly in a directory of its own; only the publish
// the run owes waits for them. a stand-in compiler holds the worktree's compiling lock shared
// throughout: the key's lock comes free under it, and the owner is still waiting to publish.
#[test]
fn a_handed_run_s_key_goes_beside_a_compiler_and_only_its_publish_waits() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let pending = world.directory.path().join("pending");
        let rooting = Rooting {
            generations: generations.clone(),
            cached: false,
            late: Some(shikumi_engine::Late {
                pending: shikumi_engine::WorkPlace::on_disk(pending.clone()),
            }),
            interrupt: None,
        };
        // a first build seeds from nothing, so the run it hands over owes a publish.
        let mut handing = engine
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "first", 1, true)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        let keeps = handed_keeps(&mut handing);
        assert_eq!(keeps.len(), 1, "the build handed its owner no keep");
        drop(handing);
        let key = keeps[0].key_lock();
        let compiler =
            shikumi_state::turns::Turns::at(&shikumi_engine::compiling_lock(generations.dir()))
                .share()
                .unwrap();
        let mut owner = shikumi_engine::Owner::hold(
            world.store.shared(),
            world.database.clone(),
            world.store.dir().clone(),
            generations.dir(),
            vec![pending],
        )
        .await
        .unwrap();
        let owned = Arc::new(Trace::start());
        let keeping = tokio::spawn({
            let owned = Arc::clone(&owned);
            async move { owner.keep_runs(keeps, &owned).await }
        });
        // the key's lock, taken once the keep lets it go, which it has to while the compiler runs:
        // a key still held at the deadline fails here rather than hanging.
        let taken = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            tokio::task::spawn_blocking(move || shikumi_state::lock::take(&key, || {})),
        )
        .await;
        assert!(
            matches!(taken, Ok(Ok(Ok(_)))),
            "the handed run's key stayed locked while a compiler ran"
        );
        drop(taken);
        assert!(
            !keeping.is_finished(),
            "the owner published beside a running compiler"
        );
        drop(compiler);
        let kept = keeping.await.unwrap();
        assert_eq!(kept.warnings, Vec::<String>::new());
        // the keep, then the publish once the compiler let go: one span each, the run's.
        let mut bytes = Vec::new();
        owned.finish().unwrap().write(&mut bytes).unwrap();
        let spans: Vec<_> = shikumi_trace::read(std::str::from_utf8(&bytes).unwrap())
            .unwrap()
            .into_iter()
            .filter_map(|line| match line {
                shikumi_trace::Line::Span(span)
                    if span.step() == shikumi_trace::Step::IncrementalState =>
                {
                    span.unit().map(|unit| unit.as_str().to_owned())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            spans,
            ["warmed", "warmed"],
            "the owner didn't keep and then publish the run"
        );
    });
}

// a key that differs in anything is a miss, whatever is kept or published for another.
#[test]
fn a_session_is_never_seeded_across_keys() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let (other, _) = world
            .build(&engine, Warmed::new(&world.store, "second", 2, true))
            .await;
        assert_eq!(seeded_with(&other), "none");
    });
}

// a session whose run read an environment this build doesn't give, its own or the store's, is a
// miss.
#[test]
fn a_session_is_never_seeded_across_a_change_to_what_it_read() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let changed = Warmed {
            fits: false,
            ..Warmed::new(&world.store, "second", 1, true)
        };
        let (second, _) = world.build(&engine, changed).await;
        assert_eq!(seeded_with(&second), "none");
    });
}

// a worktree's session changed after it was kept no longer matches its digest, so it's a miss:
// the build falls back to the store's snapshot, never the changed bytes.
#[test]
fn a_session_changed_since_it_was_kept_is_never_seeded() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let slot = sessions.join(Sha256::from_bytes([1; 32]).to_hex());
        std::fs::write(slot.join("session/state"), "tampered\n").unwrap();
        let (second, _) = world
            .build(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_ne!(
            seeded_with(&second),
            "tampered",
            "a changed session was seeded"
        );
        assert_eq!(seeded_with(&second), "first");
    });
}

// a snapshot whose bytes in the store no longer match what the store recorded fails the reader's
// check, so it's never seeded, and it's forgotten.
#[test]
fn a_snapshot_changed_in_the_store_is_never_seeded() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(None).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let snapshot = world.snapshot(1).expect("the first build published");
        let changed = String::from_utf8_lossy(&world.nar(&snapshot).await)
            .replace("first\n", "tampd\n")
            .into_bytes();
        world.store.tamper(&snapshot, changed);
        let (second, built) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(
            seeded_with(&second),
            "none",
            "a changed snapshot was seeded"
        );
        assert!(
            built
                .warnings
                .iter()
                .any(|warning| warning.contains("forgotten")),
            "a changed snapshot left no trace: {:?}",
            built.warnings
        );
        assert_ne!(
            world.snapshot(1),
            Some(snapshot),
            "the changed snapshot is still recorded"
        );
    });
}

// two builds of one key publish side by side: each snapshot is whole in the store before it's
// recorded, whichever records last is the one found, and a build stopped while it adds its
// snapshot records nothing.
#[test]
fn concurrent_builds_each_publish_a_whole_snapshot_or_none() {
    let world = World::new();
    runtime().block_on(async {
        // the unit's output, the directory an owned run writes, is in the store already, so the
        // only add is the snapshot's.
        let dir = world.store.dir();
        let nar = NarNode::directory_of([("out", b"constant\n".to_vec())])
            .to_nar()
            .unwrap();
        let output = dir
            .source_address(
                &StoreName::new("warmed".to_owned()).unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap();
        world
            .store
            .insert(output.path().clone(), BTreeSet::new(), nar.bytes);
        let (a, b) = (world.engine(None).await, world.engine(None).await);
        let paused = world.store.pause(Operation::AddSources);
        let first = async {
            let (text, built) = world
                .built(&a, Warmed::new(&world.store, "first", 1, false))
                .await;
            // the add paused is the snapshot's only while the store already has the output.
            assert_eq!(
                &built.units[0].output,
                output.path(),
                "the unit's output isn't the one the store was given, so the paused add was \
                 its output's"
            );
            (text, built.snapshots)
        };
        let second = async {
            paused.entered.notified().await;
            // the first build is inside its add: nothing is recorded for it yet.
            assert_eq!(
                world.snapshot(1),
                None,
                "a snapshot was recorded before it was added"
            );
            let plan = Warmed::new(&world.store, "second", 1, false);
            let (_, published) = world.build(&b, plan).await;
            let recorded = world.snapshot(1);
            assert_eq!(recorded.as_ref(), published.first());
            paused.release.notify_one();
            published
        };
        let ((_, first), second) = tokio::join!(first, second);
        assert_ne!(first, second);
        assert_eq!(
            world.snapshot(1).as_ref(),
            first.first(),
            "the snapshot recorded last isn't the one found"
        );
        for snapshot in first.iter().chain(&second) {
            let bytes = world.nar(snapshot).await;
            let restored = world.directory.path().join(snapshot.base_name());
            shikumi_derivation::restore(&mut bytes.as_slice(), &restored).unwrap();
            assert!(
                restored.join("state").is_file(),
                "a published snapshot isn't whole"
            );
        }
        // stopped inside its add, a build records nothing.
        let found = world.snapshot(1);
        let paused = world.store.pause(Operation::AddSources);
        let c = world.engine(None).await;
        let third = Warmed::new(&world.store, "third", 1, false);
        tokio::select! {
            _ = world.build(&c, third) => panic!("the add didn't pause"),
            () = paused.entered.notified() => {}
        }
        assert_eq!(
            world.snapshot(1),
            found,
            "a stopped build recorded a snapshot"
        );
    });
}

// a compile that fails finishes no session, so the worktree's latest stays its own: the next
// build seeds from it, not from an older snapshot or nothing.
#[test]
fn a_failed_compile_leaves_the_worktrees_session_to_the_next_build() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let (own, _) = world
            .build(&engine, Warmed::new(&world.store, "own", 1, true))
            .await;
        assert_eq!(seeded_with(&own), "first");
        let broken = Warmed {
            fails: true,
            ..Warmed::new(&world.store, "broken", 1, true)
        };
        assert!(
            engine
                .build(
                    Arc::new(broken),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start()
                )
                .await
                .is_err()
        );
        let (fixed, built) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(
            seeded_with(&fixed),
            "own",
            "the build after a failed one didn't seed from the worktree's latest session"
        );
        assert_eq!(built.seeds.own, 1);
    });
}

// a session whose reads file can't be read, for any reason but its absence, is a warning, not a
// session that read nothing: the run's seed goes back to the slot, and the next build seeds from
// it.
#[test]
fn a_reads_file_that_cant_be_read_warns_and_gives_the_seed_back() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let unreadable = Warmed {
            unreadable: true,
            ..Warmed::new(&world.store, "own", 1, true)
        };
        let (own, built) = world.built(&engine, unreadable).await;
        assert_eq!(seeded_with(&own), "first");
        assert!(
            built
                .warnings
                .iter()
                .any(|warning| warning.contains("reading what its session read")),
            "a reads file that couldn't be read was taken as absent: {:?}",
            built.warnings
        );
        let (next, _) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(
            seeded_with(&next),
            "first",
            "the seed of a run whose reads file couldn't be read wasn't given back"
        );
    });
}

/// a library's two units as one paired plan: the codegen unit writes the metadata, says so, and
/// leaves its warm directory; the metadata unit run alone writes the metadata and stops, as rustc
/// stopped at its `.rmeta` does. `tag` is in the metadata unit's script alone, so changing it runs
/// the metadata unit alone while the codegen unit's output is reused.
struct Paired {
    units: Vec<Unit>,
    pairs: Vec<Pair>,
    tag: String,
    store: common::Store,
}

impl Paired {
    fn new(store: &common::Store, tag: &str) -> Self {
        Self {
            units: vec![
                Unit {
                    name: "m".to_owned(),
                    inputs: vec![],
                },
                Unit {
                    name: "c".to_owned(),
                    inputs: vec![],
                },
            ],
            pairs: vec![Pair {
                metadata: 0,
                codegen: 1,
                line: "metadata written".to_owned(),
                files: vec!["lib.rmeta".to_owned()],
            }],
            tag: tag.to_owned(),
            store: store.clone(),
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

    fn action(&self, unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let metadata = format!(
            "{bb} mkdir -p $out; {{ {bb} cat {AT}/state 2>/dev/null || echo none; }} > $out/lib.rmeta"
        );
        let script = if unit == 0 {
            format!("{metadata}; : {}", self.tag)
        } else {
            format!(
                "{bb} rm -f {AT}/reads; {metadata}; echo 'metadata written'; \
                 echo first > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; \
                 echo finished > {AT}/reads"
            )
        };
        Ok(Action::new(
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
        .arg(Template::text(lent(&self.store, &script))))
    }

    fn warm(
        &self,
        _unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        Some(Warm {
            key: Sha256::from_bytes([7; 32]),
            in_output: PathBuf::from(IN_OUTPUT),
            reads: PathBuf::from("reads"),
            env: env.clone(),
        })
    }
}

// a metadata unit run alone stops before it has a session to keep, so it seeds from a copy of
// its worktree's session, leaves that session as it was, and keeps and publishes nothing.
#[test]
fn a_lone_metadata_unit_seeds_from_a_copy_and_keeps_nothing() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        let (_, fused) = world.built(&engine, Paired::new(&world.store, "one")).await;
        assert_eq!(
            fused.snapshots.len(),
            1,
            "the fused pair's empty start publishes"
        );
        let slot = sessions.join(Sha256::from_bytes([7; 32]).to_hex());
        let before = std::fs::read(slot.join("stats.json")).unwrap();
        let (seen, alone) = world.built(&engine, Paired::new(&world.store, "two")).await;
        assert_eq!(
            seeded_with(&seen),
            "first",
            "the lone metadata unit wasn't seeded"
        );
        assert_eq!(alone.seeds.own_copy, 1);
        assert!(alone.snapshots.is_empty(), "a lone metadata unit published");
        assert_eq!(std::fs::read(slot.join("stats.json")).unwrap(), before);
        assert_eq!(
            std::fs::read_to_string(slot.join("session/state")).unwrap(),
            "first\n",
            "the worktree's session changed under a lone metadata unit"
        );
    });
}

/// units that each keep warm state of their own key, side by side: unit `n` writes the seed it
/// started from and leaves `tag`, as [`Warmed`] does. `slow` holds the units back before they
/// finish, and `failing` names a unit that fails at once, as a broken crate beside them does.
struct Many {
    units: Vec<Unit>,
    keys: Vec<u8>,
    tag: String,
    slow: Option<&'static str>,
    failing: Option<usize>,
    /// a unit that runs until it's killed, carrying the marker it's found by.
    held: Option<(usize, String)>,
    store: common::Store,
}

impl Many {
    fn new(store: &common::Store, keys: &[u8], tag: &str) -> Self {
        Self {
            units: keys
                .iter()
                .map(|key| Unit {
                    name: format!("many-{key}"),
                    inputs: vec![],
                })
                .collect(),
            keys: keys.to_vec(),
            tag: tag.to_owned(),
            slow: None,
            failing: None,
            held: None,
            store: store.clone(),
        }
    }
}

impl Plan for Many {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let script = if self.failing == Some(unit) {
            format!("{bb} sleep 0.2; exit 1")
        } else if let Some((_, marker)) = self.held.as_ref().filter(|(held, _)| *held == unit) {
            format!("{}={marker} {bb} sleep 1000", shikumi_testing::MARKER)
        } else {
            let wait = self
                .slow
                .map(|seconds| format!("{bb} sleep {seconds}; "))
                .unwrap_or_default();
            // it replaces its session's state only once its work is done, as rustc finalizes a
            // session only once it has finished compiling.
            format!(
                "{bb} rm -f {AT}/reads; {{ {bb} cat {AT}/state 2>/dev/null || echo none; }} > $out; \
                 echo {tag} > {AT}/state.new; {wait}{bb} mv {AT}/state.new {AT}/state; \
                 echo finished > {AT}/reads",
                tag = self.tag
            )
        };
        Ok(Action::new(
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
        .arg(Template::text(lent(&self.store, &script))))
    }

    fn warm(
        &self,
        unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> PathBuf,
    ) -> Option<Warm> {
        (self.failing != Some(unit)).then(|| Warm {
            key: Sha256::from_bytes([self.keys[unit]; 32]),
            in_output: PathBuf::from(IN_OUTPUT),
            reads: PathBuf::from("reads"),
            env: env.clone(),
        })
    }
}

/// what each unit of a finished build of `plan` was seeded with.
async fn seeds_of(world: &World, built: &Built<MemoryHold>) -> Vec<&'static str> {
    let mut seeds = Vec::new();
    for unit in &built.units {
        let text = String::from_utf8_lossy(&world.nar(&unit.output).await).into_owned();
        seeds.push(seeded_with(&text));
    }
    seeds
}

// a unit that fails stops the units beside it mid-run, and each of those had taken its
// worktree's session: they all go back, so the next build seeds every unit from its own.
#[test]
fn a_sibling_s_failure_leaves_every_seeded_unit_its_session() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .built(&engine, Many::new(&world.store, &[1, 2], "first"))
            .await;
        // the engine runs two units at once, so the slow unit and the failing one run together.
        let broken = Many {
            slow: Some("5"),
            failing: Some(1),
            ..Many::new(&world.store, &[1, 9], "second")
        };
        assert!(
            engine
                .build(
                    Arc::new(broken),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start()
                )
                .await
                .is_err()
        );
        let (_, again) = world
            .built(&engine, Many::new(&world.store, &[1, 2], "third"))
            .await;
        assert_eq!(
            seeds_of(&world, &again).await,
            ["first", "first"],
            "a sibling's failure cost a unit its session"
        );
        assert_eq!(again.seeds.own, 2);
    });
}

/// how many files named `name` are anywhere under `dir`.
fn files_named(dir: &std::path::Path, name: &str) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap())
        .map(|entry| match entry.file_type().unwrap().is_dir() {
            true => files_named(&entry.path(), name),
            false => usize::from(entry.file_name() == name),
        })
        .sum()
}

// while any of a build's compilers runs, Shikumi writes nothing of its own beside it: with one
// unit held open, the others have run, and none of their outputs is in the store, no snapshot is
// recorded, no session's stats are kept in its slot, no run directory has gone and every run
// still has the record of where its session was lent, which goes with the run.
#[test]
fn nothing_of_shikumi_s_own_is_written_while_a_unit_still_runs() {
    let world = World::new();
    let marker = format!("shikumi-engine-quiet-{}", std::process::id());
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        let plan = Many {
            held: Some((1, marker.clone())),
            ..Many::new(&world.store, &[1, 2, 3], "first")
        };
        let trace = Arc::new(Trace::start());
        let build = engine.build(Arc::new(plan), &trace, shikumi_trace::Chain::start());
        tokio::pin!(build);
        let quiet = async {
            while running(&marker).is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // the other two units take a few milliseconds each; this is their whole run, many
            // times over.
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        };
        tokio::select! {
            _ = &mut build => panic!("the build finished with a unit held open"),
            () = quiet => {}
        }
        assert_eq!(
            world.store.calls(Operation::AddSources),
            0,
            "an output was added while a unit still ran"
        );
        for key in [1u8, 3] {
            assert_eq!(
                world.snapshot(key),
                None,
                "a snapshot was recorded while a unit ran"
            );
            assert!(
                !sessions
                    .join(Sha256::from_bytes([key; 32]).to_hex())
                    .join("stats.json")
                    .exists(),
                "a session was kept while a unit ran"
            );
        }
        let lent = files_named(world.directory.path(), shikumi_engine::layout::SESSION_LENT);
        assert_eq!(lent, 3, "a run's lent record was removed while a unit ran");
    });
    shikumi_testing::assert_all_gone(&marker);
}

// a run's warm work waits for the build's last unit to end, and its trace says so: no step of a
// build whose units end far apart starts later than its recorded reasons allow. the units end
// 200 ms apart, so the bound asked for is far above scheduling noise on a loaded machine, as the
// derivations tests' is, and far below the wait it catches.
#[test]
fn warm_work_that_waits_for_the_last_unit_says_why() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let plan = Many {
            failing: Some(1),
            ..Many::new(&world.store, &[1, 2, 3], "first")
        };
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(Arc::new(plan), &trace, shikumi_trace::Chain::start())
            .await;
        assert!(built.is_err(), "the failing unit's build succeeded");
        let finished = trace.finish().unwrap();
        let far: Vec<_> = shikumi_trace::late(&finished.spans)
            .into_iter()
            .filter(|late| late.at_ns - late.allowed_ns >= 50_000_000)
            .collect();
        assert_eq!(far, Vec::new());
    });
}

// a failed build's steps that wait for its quiet asked for it as its units started, once the run
// was set up, and they name that setup, so no time before the units started is left unnamed
// between their data and their ask, however long setting up took and whatever else they wait
// for. a loaded machine once stretched that time past half a second, when they waited for
// nothing later, and the steps read as asking late.
#[test]
fn a_failed_build_s_wait_for_its_quiet_names_the_run_s_setup() {
    use shikumi_trace::{Release, Resource, Step};
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let plan = Many {
            failing: Some(1),
            ..Many::new(&world.store, &[1, 2, 3], "first")
        };
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(Arc::new(plan), &trace, shikumi_trace::Chain::start())
            .await;
        assert!(built.is_err(), "the failing unit's build succeeded");
        let finished = trace.finish().unwrap();
        let spans = &finished.spans;
        let (setup, set_up) = spans
            .iter()
            .enumerate()
            .find(|(_, span)| span.step() == Step::RunSetup)
            .map(|(index, span)| (index, span.end_ns()))
            .expect("the build's run was set up");
        let mut asked = 0;
        for span in spans {
            let data = span
                .released()
                .iter()
                .filter_map(|release| match release {
                    Release::After { span } => Some(spans[span.index()].end_ns()),
                    Release::Partway { at_ns, .. } => Some(*at_ns),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            let from_the_start = span.released().iter().any(|release| {
                matches!(
                    *release,
                    Release::Queued {
                        resource: Resource::Quiet,
                        asked_ns,
                        ..
                    } if asked_ns == set_up
                )
            });
            if from_the_start {
                asked += 1;
                let names = span.released().iter().any(
                    |release| matches!(release, Release::After { span } if span.index() == setup),
                );
                assert!(
                    names && data >= set_up,
                    "a {:?} step asked for the quiet at the units' start without naming the run's setup",
                    span.step()
                );
            }
        }
        assert!(
            asked > 0,
            "no step of the failed build waited for its quiet from its start"
        );
    });
}

// a build dropped while its units run, as Ctrl-C drops one, gives back every session its units
// took, so the next build seeds from them.
#[test]
fn a_dropped_build_leaves_every_seeded_unit_its_session() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        world
            .built(&engine, Many::new(&world.store, &[1, 2], "first"))
            .await;
        let slow = Many {
            slow: Some("5"),
            ..Many::new(&world.store, &[1, 2], "second")
        };
        let plan = Arc::new(slow);
        let trace = Arc::new(Trace::start());
        let building = engine.build(plan, &trace, shikumi_trace::Chain::start());
        tokio::select! {
            _ = building => panic!("the slow build finished"),
            () = tokio::time::sleep(std::time::Duration::from_millis(1500)) => {}
        }
        // a dropped build gives back on the blocking pool, as it goes.
        let keys: Vec<PathBuf> = [1u8, 2]
            .iter()
            .map(|key| sessions.join(Sha256::from_bytes([*key; 32]).to_hex()))
            .collect();
        // waited for on the runtime, which drops the build's cancelled units as it runs.
        let mut back = false;
        for _ in 0..500 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if keys.iter().all(|slot| slot.exists()) {
                back = true;
                break;
            }
        }
        assert!(back, "a dropped build didn't give its units' sessions back");
        let (_, again) = world
            .built(&engine, Many::new(&world.store, &[1, 2], "third"))
            .await;
        assert_eq!(seeds_of(&world, &again).await, ["first", "first"]);
    });
}

// a build that hands its runs' keeps to its owner, an owner killed before it keeps them, or whose
// sessions went with the machine's memory, leaves each slot as a killed run's keep does: the next
// build seeds no run from a session its keep never recorded, starting it from nothing instead, and
// keeps what that run leaves, so the build after seeds from it.
#[test]
fn a_handed_keep_its_owner_never_made_costs_a_seed_never_an_unchecked_session() {
    for lost in [false, true] {
        let world = World::new();
        runtime().block_on(async {
            let sessions = world.sessions("a");
            let engine = world.engine(Some(sessions.clone())).await;
            let rooting = Rooting {
                generations: Generations::for_worktree(
                    &world.directory.path().join("a"),
                    NonZeroUsize::new(2).unwrap(),
                ),
                cached: false,
                late: Some(shikumi_engine::Late {
                    pending: shikumi_engine::WorkPlace::on_disk(
                        world.directory.path().join("pending"),
                    ),
                }),
                interrupt: None,
            };
            let mut first = engine
                .build_rooted(
                    Arc::new(Many::new(&world.store, &[1, 2], "first")),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                    &rooting,
                )
                .await
                .unwrap();
            let keeps = handed_keeps(&mut first);
            assert_eq!(
                keeps.len(),
                2,
                "the build handed its owner no keeps, so the test can't fail"
            );
            // the owner dies holding them: their locks go, and no keep is made.
            drop(keeps);
            drop(first);
            if lost {
                shikumi_tree::remove_tree(&sessions).unwrap();
            }
            let (_, next) = world
                .built(&engine, Many::new(&world.store, &[1, 2], "second"))
                .await;
            assert_eq!(
                seeds_of(&world, &next).await,
                ["none", "none"],
                "a run seeded from a session no keep recorded (lost: {lost})"
            );
            let (_, after) = world
                .built(&engine, Many::new(&world.store, &[1, 2], "third"))
                .await;
            assert_eq!(seeds_of(&world, &after).await, ["second", "second"]);
        });
    }
}

// a build that fails still finishes what its finished units left warm before it returns: a
// publish under way when the failure comes is recorded by the time the error is.
#[test]
fn a_failed_build_returns_once_its_warm_work_is_done() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(None).await;
        // the unit's output, the directory an owned run writes, is in the store already, so the
        // only add is its session's publish.
        let nar = NarNode::directory_of([("out", b"none\n".to_vec())])
            .to_nar()
            .unwrap();
        let output = world
            .store
            .dir()
            .source_address(
                &StoreName::new("many-1".to_owned()).unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap();
        world
            .store
            .insert(output.path().clone(), BTreeSet::new(), nar.bytes);
        let paused = world.store.pause(Operation::AddSources);
        let failing = Many {
            failing: Some(1),
            ..Many::new(&world.store, &[1, 9], "first")
        };
        let trace = Arc::new(Trace::start());
        let build = engine.build(Arc::new(failing), &trace, shikumi_trace::Chain::start());
        let release = async {
            paused.entered.notified().await;
            // the failing unit fails while the publish waits.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            paused.release.notify_one();
        };
        let (built, ()) = tokio::join!(build, release);
        assert!(built.is_err());
        assert_eq!(
            world.store.calls(Operation::AddSources),
            1,
            "the unit's output wasn't the one the store was given, so the paused add was its \
             output's rather than the publish's"
        );
        assert!(
            world.snapshot(1).is_some(),
            "the failed build returned before its publish was recorded"
        );
    });
}

// a worktree that builds a large selection and a small one in turn keeps the large one's
// sessions through the small builds: the bound doesn't come from any one build's size.
#[test]
fn alternating_selections_of_different_sizes_keep_each_other_s_sessions() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .built(&engine, Many::new(&world.store, &[1, 2, 3, 4, 5], "first"))
            .await;
        world
            .built(&engine, Many::new(&world.store, &[9], "first"))
            .await;
        let (_, large) = world
            .built(&engine, Many::new(&world.store, &[1, 2, 3, 4, 5], "second"))
            .await;
        assert_eq!(
            large.seeds.own, 5,
            "a small selection's build evicted a large selection's sessions"
        );
    });
}

// a build that published a snapshot roots it beside its outputs, and so does the no-op straight
// after it: that one's guards hold, so it asks the store nothing, and one sent to the store by a
// guard writes no generation without the snapshot.
#[test]
fn a_no_op_after_a_build_that_published_roots_what_that_build_rooted() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = |cached| Rooting {
            generations: generations.clone(),
            cached,
            late: None,
            interrupt: None,
        };
        let build = |cached| {
            let plan = Arc::new(Warmed::new(&world.store, "first", 1, true));
            let rooting = rooting(cached);
            let engine = &engine;
            async move {
                engine
                    .build_rooted(
                        plan,
                        &Arc::new(Trace::start()),
                        shikumi_trace::Chain::start(),
                        &rooting,
                    )
                    .await
                    .unwrap()
            }
        };
        let built = build(true).await;
        assert_eq!(
            built.snapshots.len(),
            1,
            "an empty start publishes its session"
        );
        let generation = built.rooted_by.written().cloned();
        drop(built);
        let store = world.store.shared();
        let asked = || {
            [Operation::Hold, Operation::QueryValid, Operation::AddRoots]
                .map(|operation| store.calls(operation))
        };
        let before = asked();
        let noop = build(true).await;
        assert_eq!(
            noop.asked,
            Asked::Guards,
            "the no-op after a publish wasn't guarded"
        );
        assert_eq!(asked(), before, "a guarded no-op asked the store");
        assert_eq!(noop.rooted_by.written(), generation.as_ref());
        drop(noop);
        let through = build(false).await;
        assert_eq!(through.asked, Asked::Store(Some(Guard::Plan)));
        assert_eq!(
            through.rooted_by.written(),
            generation.as_ref(),
            "a no-op through the store wrote a generation without the snapshot"
        );
    });
}

// a handing build whose run can't hand its keep over, here one that worked outside its key's slot
// because another process held the key, publishes in the build: it stages the snapshot the store
// lacks for its owner, as a pending row, rather than adding it on the build's path. a build in
// another worktree that seeds from that snapshot before the owner adds it adds it first and seeds
// from it, rather than starting empty, and its trace reads back.
#[test]
fn a_build_seeding_from_a_snapshot_a_handing_build_staged_adds_it_first() {
    let world = World::new();
    runtime().block_on(async {
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = |late: Option<PathBuf>| Rooting {
            generations: generations.clone(),
            cached: false,
            late: late.map(|pending| shikumi_engine::Late {
                pending: shikumi_engine::WorkPlace::on_disk(pending),
            }),
            interrupt: None,
        };
        let sessions = world.sessions("a");
        std::fs::create_dir_all(&sessions).unwrap();
        let key = Sha256::from_bytes([1; 32]).to_hex();
        let held = shikumi_state::lock::take(&sessions.join(format!("{key}.lock")), || {}).unwrap();
        let engine = world.engine(Some(sessions)).await;
        let mut first = engine
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "first", 1, true)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting(Some(world.directory.path().join("pending"))),
            )
            .await
            .unwrap();
        drop(held);
        assert_eq!(
            handed_keeps(&mut first).len(),
            0,
            "a run outside its slot handed its keep over"
        );
        assert_eq!(
            first.snapshots.len(),
            1,
            "an empty start publishes its session"
        );
        let snapshot = first.snapshots.first().unwrap().clone();
        assert!(
            first.pending.contains_key(&snapshot),
            "the snapshot wasn't staged for the owner, so the test can't fail"
        );
        assert_eq!(world.snapshot(1), None);
        drop(first);
        // another worktree's sessions, so the build seeds from the snapshot or from nothing.
        let other = world.engine(Some(world.sessions("b"))).await;
        let trace = Arc::new(Trace::start());
        let second = other
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "second", 1, true)),
                &trace,
                shikumi_trace::Chain::start(),
                &rooting(None),
            )
            .await
            .unwrap();
        let mut written = Vec::new();
        Arc::try_unwrap(trace)
            .unwrap()
            .finish()
            .expect("the seeding build's trace finishes")
            .write(&mut written)
            .unwrap();
        if let Err(error) = shikumi_trace::read(&String::from_utf8_lossy(&written)) {
            panic!("the seeding build's trace breaks its contract: {error}");
        }
        let text = String::from_utf8_lossy(&world.nar(&second.units[0].output).await).into_owned();
        assert_eq!(seeded_with(&text), "first");
        let valid = world
            .store
            .query_valid(std::slice::from_ref(&snapshot))
            .await
            .unwrap();
        assert!(valid.contains(&snapshot), "the seeding build didn't add it");
    });
}

/// the runs' keeps `built` handed its worktree's owner, taken out of it.
fn handed_keeps<H>(built: &mut shikumi_engine::Built<H>) -> Vec<shikumi_engine::HandedKeep> {
    match std::mem::replace(&mut built.rooted_by, shikumi_engine::RootedBy::Nothing) {
        shikumi_engine::RootedBy::Owner { keeps } => keeps,
        _ => Vec::new(),
    }
}

/// what `trace` names as added, once it ends.
fn named_added(trace: Trace) -> Vec<String> {
    trace.failed();
    trace
        .finish()
        .unwrap()
        .end
        .expect("a failed trace ends")
        .added()
        .to_vec()
}

// an owner's publish finds a snapshot the store already has, as identical session bytes from
// another worktree give, and records it, but it's someone else's path: the owner's trace must not
// name it added, or a cleanup that deletes what traces name takes the other worktree's snapshot.
// two worktrees keep the same session before either owner publishes; the first owner adds the
// snapshot and the second finds it.
#[test]
fn an_owner_never_names_added_a_snapshot_the_store_already_had() {
    let world = World::new();
    runtime().block_on(async {
        let pending = world.directory.path().join("pending");
        let mut handed = Vec::new();
        for worktree in ["a", "b"] {
            let generations = Generations::for_worktree(
                &world.directory.path().join(worktree),
                NonZeroUsize::new(2).unwrap(),
            );
            let rooting = Rooting {
                generations: generations.clone(),
                cached: false,
                late: Some(shikumi_engine::Late {
                    pending: shikumi_engine::WorkPlace::on_disk(pending.clone()),
                }),
                interrupt: None,
            };
            let engine = world.engine(Some(world.sessions(worktree))).await;
            let mut built = engine
                .build_rooted(
                    Arc::new(Warmed::new(&world.store, "first", 1, true)),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                    &rooting,
                )
                .await
                .unwrap();
            let keeps = handed_keeps(&mut built);
            assert_eq!(
                keeps.len(),
                1,
                "the build handed its owner no keep, so the test can't fail"
            );
            handed.push((generations, keeps));
        }
        let mut named = Vec::new();
        let mut snapshots = Vec::new();
        for (generations, keeps) in handed {
            let mut owner = shikumi_engine::Owner::hold(
                world.store.shared(),
                world.database.clone(),
                world.store.dir().clone(),
                generations.dir(),
                vec![pending.clone()],
            )
            .await
            .unwrap();
            let owned = Trace::start();
            let kept = owner.keep_runs(keeps, &owned).await;
            assert_eq!(kept.warnings, Vec::<String>::new());
            drop(owner);
            named.push(named_added(owned));
            snapshots.push(world.snapshot(1).expect("the session wasn't published"));
        }
        assert_eq!(
            snapshots[0], snapshots[1],
            "the two worktrees' sessions differ, so the test can't fail"
        );
        let shown = world.store.dir().display(&snapshots[0]).to_string();
        assert_eq!(
            named[0],
            vec![shown],
            "the owner that added it didn't name it"
        );
        assert_eq!(
            named[1],
            Vec::<String>::new(),
            "the owner that found the snapshot in the store named it added"
        );
    });
}

// a build that hands over hands each run's keep and publish to the worktree's owner with its
// key's lock: it publishes nothing itself, so no snapshot is recorded or pending when it returns.
// the owner keeps the session and publishes it, so the snapshot is in the store and recorded, the
// generation the owner writes roots it, and a build in another worktree seeds from it, with a
// trace that reads back.
#[test]
fn a_handing_build_s_owner_publishes_its_sessions_and_another_worktree_seeds_from_them() {
    let world = World::new();
    runtime().block_on(async {
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = |late: Option<PathBuf>| Rooting {
            generations: generations.clone(),
            cached: false,
            late: late.map(|pending| shikumi_engine::Late {
                pending: shikumi_engine::WorkPlace::on_disk(pending),
            }),
            interrupt: None,
        };
        let engine = world.engine(Some(world.sessions("a"))).await;
        let pending = world.directory.path().join("pending");
        let mut first = engine
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "first", 1, true)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting(Some(pending.clone())),
            )
            .await
            .unwrap();
        assert!(
            first.snapshots.is_empty(),
            "the build published a session itself"
        );
        let keeps = handed_keeps(&mut first);
        assert_eq!(
            keeps.len(),
            1,
            "the build handed its owner no keep, so the test can't fail"
        );
        assert_eq!(world.snapshot(1), None);
        drop(first);
        let mut owner = shikumi_engine::Owner::hold(
            world.store.shared(),
            world.database.clone(),
            world.store.dir().clone(),
            generations.dir(),
            vec![pending],
        )
        .await
        .unwrap();
        let owned = Trace::start();
        let kept = owner.keep_runs(keeps, &owned).await;
        assert_eq!(kept.warnings, Vec::<String>::new());
        let ingested = owner
            .run(&owned, &mut shikumi_trace::Chain::start())
            .await
            .unwrap();
        assert!(
            ingested.generation.is_some(),
            "the owner didn't write the generation the build named"
        );
        drop(ingested);
        let snapshot = world
            .snapshot(1)
            .expect("an empty start's session wasn't published");
        // nothing but the generation the owner wrote keeps the snapshot now. the units' program
        // is rooted, as a toolchain is, so the collection takes only what Shikumi kept.
        let toolchain = shikumi_transport::GcRoot {
            link: world.directory.path().join("toolchain"),
            path: world.store.busybox.clone(),
        };
        world.store.add_roots(&[toolchain]).await.unwrap();
        world.store.collect_garbage();
        assert!(
            world.store.holds(&snapshot),
            "the generation the owner wrote doesn't root the snapshot it published"
        );
        // another worktree's sessions, so the build seeds from the snapshot or from nothing.
        let other = world.engine(Some(world.sessions("b"))).await;
        let trace = Arc::new(Trace::start());
        let second = other
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "second", 1, true)),
                &trace,
                shikumi_trace::Chain::start(),
                &rooting(None),
            )
            .await
            .unwrap();
        let mut written = Vec::new();
        Arc::try_unwrap(trace)
            .unwrap()
            .finish()
            .expect("the seeding build's trace finishes")
            .write(&mut written)
            .unwrap();
        if let Err(error) = shikumi_trace::read(&String::from_utf8_lossy(&written)) {
            panic!("the seeding build's trace breaks its contract: {error}");
        }
        let text = String::from_utf8_lossy(&world.nar(&second.units[0].output).await).into_owned();
        assert_eq!(seeded_with(&text), "first");
        let valid = world
            .store
            .query_valid(std::slice::from_ref(&snapshot))
            .await
            .unwrap();
        assert!(
            valid.contains(&snapshot),
            "the published snapshot isn't in the store"
        );
    });
}
