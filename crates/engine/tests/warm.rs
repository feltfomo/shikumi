//! the owned sandbox's warm state, against a store held in memory that keeps its paths on disk: a
//! unit is seeded from its worktree's own session first and the store's snapshot after, never from
//! one that changed since it was kept or published, never across keys, and concurrent builds of one
//! unit each publish a whole snapshot or none.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Template, Work};
use shikumi_derivation::{NarNode, References, Sha256, StoreName, StorePath};
use shikumi_engine::{
    Asked, Built, Choice, Config, Engine, Guard, Pair, Plan, Rooting, Unit, Warm,
};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_testing::runtime;
use shikumi_trace::Trace;
use shikumi_transport::{MemoryHold, MemoryStore, Operation, StoreTransport};
use tokio::io::AsyncReadExt;

mod common;

/// where the unit finds its warm directory.
const AT: &str = "/build/warm";

/// one unit that writes what its warm directory held when it started, then leaves `tag` there,
/// replacing the file by a rename as rustc replaces a session's files rather than writing them,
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
    /// whether the program makes a work product only when its session lacks one, and otherwise
    /// leaves it as it was, as rustc does with a codegen unit it reuses.
    product: bool,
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
        }
    }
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
            // a failed compile writes into its session and finishes none of it.
            format!(
                "echo {tag} > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; exit 1",
                tag = self.tag
            )
        } else if self.unreadable {
            format!(
                "echo {tag} > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; \
                 {bb} mkdir {AT}/reads",
                tag = self.tag
            )
        } else {
            format!(
                "echo {tag} > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; \
                 echo finished > {AT}/reads",
                tag = self.tag
            )
        };
        let product = if self.product {
            format!(
                "{{ {bb} test -e {AT}/product.o || echo {tag} > {AT}/product.o; }}; ",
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
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script)))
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
            at: PathBuf::from(AT),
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
                work_dir: work,
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                queued: shikumi_engine::QUEUED,
                options: shikumi_transport::MemoryStore::OPTIONS,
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
            .build(Arc::new(plan), &Arc::new(Trace::start()))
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

// a seeded run's session counts as reused exactly the work products it kept from its seed, as
// rustc keeps a codegen unit it didn't need to build again: none from an empty start, and in a
// seeded run neither the files it wrote again nor the ones it removed.
#[test]
fn a_seeded_build_counts_the_work_products_it_kept_from_its_seed() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let plan = |tag: &str| Warmed {
            product: true,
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
        // the unit's output is in the store already, so the only add is the snapshot's.
        let dir = world.store.dir();
        let nar = NarNode::regular(false, b"constant\n".to_vec())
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
        let first = world.build(&a, Warmed::new(&world.store, "first", 1, false));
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
                .build(Arc::new(broken), &Arc::new(Trace::start()))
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
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script)))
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
            at: PathBuf::from(AT),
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
        let before = std::fs::read(slot.join("digest")).unwrap();
        let (seen, alone) = world.built(&engine, Paired::new(&world.store, "two")).await;
        assert_eq!(
            seeded_with(&seen),
            "first",
            "the lone metadata unit wasn't seeded"
        );
        assert_eq!(alone.seeds.own_copy, 1);
        assert!(alone.snapshots.is_empty(), "a lone metadata unit published");
        assert_eq!(std::fs::read(slot.join("digest")).unwrap(), before);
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
        } else {
            let wait = self
                .slow
                .map(|seconds| format!("{bb} sleep {seconds}; "))
                .unwrap_or_default();
            format!(
                "{bb} rm -f {AT}/reads; {{ {bb} cat {AT}/state 2>/dev/null || echo none; }} > $out; \
                 echo {tag} > {AT}/state.new; {bb} mv {AT}/state.new {AT}/state; {wait}\
                 echo finished > {AT}/reads",
                tag = self.tag
            )
        };
        Ok(Action::new(
            StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
            Family::new("test").map_err(|e| e.to_string())?,
            Work::Compile,
            "x86_64-linux",
            Program {
                package: self.store.busybox.clone(),
                path: "bin/busybox".to_owned(),
            },
        )
        .arg("sh")
        .arg("-c")
        .arg(Template::text(script)))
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
            at: PathBuf::from(AT),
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
                .build(Arc::new(broken), &Arc::new(Trace::start()))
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
        tokio::select! {
            _ = engine.build(plan, &trace) => panic!("the slow build finished"),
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

// a build that fails still finishes what its finished units left warm before it returns: a
// publish under way when the failure comes is recorded by the time the error is.
#[test]
fn a_failed_build_returns_once_its_warm_work_is_done() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(None).await;
        // the unit's output is in the store already, so the only add is its session's publish.
        let nar = NarNode::regular(false, b"none\n".to_vec())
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
        let build = engine.build(Arc::new(failing), &trace);
        let release = async {
            paused.entered.notified().await;
            // the failing unit fails while the publish waits.
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            paused.release.notify_one();
        };
        let (built, ()) = tokio::join!(build, release);
        assert!(built.is_err());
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
        };
        let build = |cached| {
            let plan = Arc::new(Warmed::new(&world.store, "first", 1, true));
            let rooting = rooting(cached);
            let engine = &engine;
            async move {
                engine
                    .build_rooted(plan, &Arc::new(Trace::start()), &rooting)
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
        let generation = built.generation.clone();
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
        assert_eq!(noop.generation, generation);
        drop(noop);
        let through = build(false).await;
        assert_eq!(through.asked, Asked::Store(Some(Guard::Plan)));
        assert_eq!(
            through.generation, generation,
            "a no-op through the store wrote a generation without the snapshot"
        );
    });
}
