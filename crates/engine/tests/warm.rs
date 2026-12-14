//! the owned sandbox's warm state, against a store held in memory that keeps its paths on disk: a
//! unit is seeded from its worktree's own session first and the store's snapshot after, never from
//! one that changed since it was kept or published, never across keys, and concurrent builds of one
//! unit each publish a whole snapshot or none.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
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
#[path = "common/late.rs"]
mod late;

/// where the engine binds a run's warm directory in its sandbox.
const BOUND_AT: &str = "/build/incremental";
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
    /// MiB the program writes into a session of its crate's it hasn't finished, before anything
    /// else, as rustc writes its session's files, failing if the write does.
    fills: Option<u32>,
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
            fills: None,
        }
    }
}

/// `script` in its output's directory, with `w` naming the session its run was given.
fn in_session(store: &common::Store, script: &str) -> String {
    format!("w={BOUND_AT}; {}", store.in_directory(script))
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
        let fills = match self.fills {
            Some(mib) => format!(
                "{bb} mkdir -p {AT}/c/s-fill-working; \
                 {bb} dd if=/dev/zero of={AT}/c/s-fill-working/fill bs=1M count={mib} || exit 1; "
            ),
            None => String::new(),
        };
        let script = format!("{bb} rm -f {AT}/reads; {fills}{product}{output}; {end}");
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
        .arg(Template::text(in_session(&self.store, &script))))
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
            bound_at: PathBuf::from(BOUND_AT),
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
        self.engine_reading(sessions, None).await
    }

    /// [`World::engine`], reading the machine's memory from `machine`, a file of the test's own
    /// written as `/proc/meminfo`, where there's one.
    async fn engine_reading(
        &self,
        sessions: Option<PathBuf>,
        machine: Option<&Path>,
    ) -> Engine<MemoryStore> {
        let work = tempfile::tempdir_in(self.directory.path()).unwrap().keep();
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace::on_disk(work),
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                cache: shikumi_engine::Cache {
                    dir: shikumi_state::CacheDir::new(self.directory.path().join("cache")),
                    handed: shikumi_engine::WorkPlace::on_disk(
                        self.directory.path().join("handed"),
                    ),
                },
                sessions: sessions.map(shikumi_engine::Sessions::on_disk),
                machine: machine.map(shikumi_state::memory::Machine::at),
                cores: NonZeroUsize::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        engine
    }

    /// an engine placed in the namespace's memory root as a build of the worktree whose sessions
    /// directory is `sessions` is, reading the machine's memory from `meminfo`: its runs work in
    /// memory, with the same directories on disk to go on in, and on its worktree's sessions in
    /// the root's directory for them. the root, to write back what it leaves there, and the
    /// placement, whose build lock goes with it.
    async fn placed(
        &self,
        sessions: &Path,
        meminfo: &Path,
    ) -> (
        Engine<MemoryStore>,
        shikumi_state::memory::Root,
        shikumi_state::memory::Placed,
    ) {
        use shikumi_state::memory::{Machine, Root, Work};
        let root = Root::find_at(Path::new(shikumi_testing::MEMORY), Machine::at(meminfo))
            .expect("the namespace mounts a memory filesystem");
        let state = shikumi_state::StateDir::new(self.directory.path().join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let placed = shikumi_state::memory::place(
            (Some(&root), root.building().unwrap()),
            &state,
            sessions,
            |_| {},
        )
        .unwrap();
        let Work::InMemory { memory, disk } = &placed.work else {
            panic!("the build wasn't placed in memory: {:?}", placed.work);
        };
        let (engine, fallback) = Engine::new(
            self.store.shared(),
            self.database.clone(),
            Config {
                dir: self.store.dir().clone(),
                work_dir: shikumi_engine::WorkPlace {
                    dir: memory.engine.clone(),
                    disk: Some(disk.engine.clone()),
                },
                slots: NonZeroUsize::new(2).unwrap(),
                choice: Choice::Edit,
                cache: shikumi_engine::Cache {
                    dir: shikumi_state::CacheDir::new(self.directory.path().join("cache")),
                    handed: shikumi_engine::WorkPlace {
                        dir: memory.handed.clone(),
                        disk: Some(disk.handed.clone()),
                    },
                },
                sessions: Some(shikumi_engine::Sessions {
                    dir: sessions.to_owned(),
                    live: placed.live.clone(),
                }),
                machine: Some(shikumi_state::memory::Machine::at(meminfo)),
                cores: NonZeroUsize::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        (engine, root, placed)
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

    /// the world's cache.
    fn cache(&self) -> shikumi_state::CacheDir {
        shikumi_state::CacheDir::new(self.directory.path().join("cache"))
    }

    /// `path`'s NAR where its home keeps it: the cache's copy, read under a lease so the owner
    /// can't release it meanwhile, a snapshot's file there being its NAR already, or else the
    /// store.
    async fn nar(&self, path: &StorePath) -> Vec<u8> {
        let cache = self.cache();
        let reading = shikumi_engine::Leasing::new(cache.clone());
        let rows = reading
            .read(&self.database, std::slice::from_ref(path))
            .unwrap();
        if let Some(row) = rows.get(path) {
            let copy = row.copy(&cache);
            return match row.kind {
                shikumi_state::CachedKind::Snapshot => std::fs::read(copy).unwrap(),
                shikumi_state::CachedKind::Output => shikumi_derivation::dump(&copy).unwrap(),
            };
        }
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
        let mut counts = Vec::new();
        let mut published = Vec::new();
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
            let lines = trace_lines(trace);
            counts.push(
                lines
                    .iter()
                    .filter(|line| {
                        matches!(line, shikumi_trace::Line::Span(span)
                            if span.step() == shikumi_trace::Step::IncrementalState
                                && span.unit().is_some())
                    })
                    .count(),
            );
            published.push(publish_lines(&lines));
        }
        assert_eq!(
            counts,
            [3, 2],
            "the first build seeds, publishes and keeps; the second, from its own session, \
             seeds and keeps"
        );
        assert_eq!(
            published,
            [
                (
                    vec![(shikumi_trace::Seed::Empty, shikumi_trace::Publisher::Build)],
                    vec![(shikumi_trace::Publisher::Build, 1)]
                ),
                (Vec::new(), Vec::new())
            ],
            "the first build's publish and landing aren't each a line of their own, or the \
             second build, from its own session, says one"
        );
    });
}

/// a trace's publish lines by seed and publisher, and its landing lines by publisher and
/// snapshots.
type Published = (
    Vec<(shikumi_trace::Seed, shikumi_trace::Publisher)>,
    Vec<(shikumi_trace::Publisher, u32)>,
);

/// each publish line of `lines` by its seed and publisher, after checking its sync follows its
/// write, and each landing line by its publisher and snapshots.
fn publish_lines(lines: &[shikumi_trace::Line]) -> Published {
    let mut publishes = Vec::new();
    let mut landings = Vec::new();
    for line in lines {
        match line {
            shikumi_trace::Line::Publish(publish) => {
                assert!(
                    publish.write.start_ns <= publish.write.end_ns && publish.bytes > 0,
                    "{publish:?}"
                );
                publishes.push((publish.seed, publish.by));
            }
            shikumi_trace::Line::Landing(landing) => landings.push((landing.by, landing.snapshots)),
            _ => {}
        }
    }
    (publishes, landings)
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
        let rooting = Rooting {
            registered: shikumi_engine::Registered::done(),
            generations: generations.clone(),
            cached: false,
            owner: true,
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
            (
                generations.dir(),
                shikumi_state::CacheDir::new(world.directory.path().join("cache")),
            ),
            shikumi_transport::MemoryHold::default(),
        )
        .await
        .unwrap();
        let owned = Trace::start();
        let kept = owner.keep_runs(keeps, None, &owned).await;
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
            ["warmed", "warmed"],
            "the owner's trace hasn't a span of the run it kept and one of its publish"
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

// a seed reads a snapshot's file in the disk tier under a lease, so no eviction or landing
// releases the file from under the read. the file here is a pipe, so the read waits where it
// starts, and the lease has to name the snapshot while it waits.
#[test]
fn a_snapshot_a_seed_reads_is_leased_while_it_reads() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(None).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let snapshot = world.snapshot(1).expect("the first build published");
        let cache = world.cache();
        let row = world
            .database
            .read(|read| read.cached(std::iter::once(&snapshot)))
            .unwrap()
            .remove(&snapshot)
            .expect("the snapshot is the cache's");
        let file = row.copy(&cache);
        std::fs::remove_file(&file).unwrap();
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &file,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let (leases, name) = (cache.leases(), snapshot.base_name().to_owned());
        let probe = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let leased = loop {
                let named = std::fs::read_dir(&leases)
                    .into_iter()
                    .flatten()
                    .any(|entry| {
                        entry.is_ok_and(|entry| {
                            std::fs::read_to_string(entry.path())
                                .is_ok_and(|listed| listed.lines().any(|line| line == name))
                        })
                    });
                if named || std::time::Instant::now() > deadline {
                    break named;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            // the read waits for a writer; one that writes nothing lets it end, refused.
            drop(std::fs::OpenOptions::new().write(true).open(&file));
            leased
        });
        let (second, _) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert!(
            probe.join().unwrap(),
            "no lease named the snapshot while a seed read it"
        );
        assert_eq!(seeded_with(&second), "none");
    });
}

// a snapshot whose file in the cache's disk tier was changed before a seed reads it fails the
// seed's hash, taken as it's restored, so it's never seeded, and it's forgotten.
#[test]
fn a_snapshot_changed_in_the_disk_tier_before_a_seed_is_never_seeded() {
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
        // leased while it's changed, so the owner lands no other copy meanwhile.
        let cache = world.cache();
        let reading = shikumi_engine::Leasing::new(cache.clone());
        let file = reading
            .read(&world.database, std::slice::from_ref(&snapshot))
            .unwrap()[&snapshot]
            .copy(&cache);
        // the same size, so only the bytes say it changed.
        std::fs::write(&file, changed).unwrap();
        drop(reading);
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

// two builds of one key publish side by side: each snapshot is whole in the cache's disk tier
// before it's recorded, since it's written under a temporary name, synced and renamed to its
// stable name first, and whichever records last is the one found.
#[test]
fn concurrent_builds_each_publish_a_whole_snapshot() {
    let world = World::new();
    runtime().block_on(async {
        let (a, b) = (world.engine(None).await, world.engine(None).await);
        let ((_, first), (_, second)) = tokio::join!(
            world.build(&a, Warmed::new(&world.store, "first", 1, false)),
            world.build(&b, Warmed::new(&world.store, "second", 1, false)),
        );
        assert_ne!(first, second);
        let recorded = world.snapshot(1).expect("a snapshot was recorded");
        assert!(
            first.contains(&recorded) || second.contains(&recorded),
            "the snapshot recorded isn't either build's"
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

/// a world whose database marks what its publishes leave unsynced with the boot `boot_id` in its
/// directory names, with that file saying `boot`.
fn world_in_boot(boot: &str) -> (World, PathBuf) {
    let mut world = World::new();
    let file = world.directory.path().join("boot_id");
    std::fs::write(&file, format!("{boot}\n")).unwrap();
    world.database = world
        .database
        .clone()
        .with_boot(shikumi_state::Boot::at(&file));
    (world, file)
}

// a publish leaves its snapshot unsynced, marked with its boot, and a build that seeds from it in
// that boot neither waits for a sync nor makes one. after a reboot the next seed holds the copy to
// its row's hash and confirms it; a copy that doesn't hold is forgotten and the run goes unseeded.
#[test]
fn an_unsynced_snapshot_is_confirmed_at_its_seed_after_a_reboot_or_dropped_if_torn() {
    for torn in [false, true] {
        let (world, boot) = world_in_boot("boot-a");
        runtime().block_on(async {
            let first = world.engine(Some(world.sessions("a"))).await;
            world
                .build(&first, Warmed::new(&world.store, "first", 1, true))
                .await;
            let boot_of = |snapshot: &StorePath| {
                world
                    .database
                    .read(|read| read.unsynced_boot(snapshot))
                    .unwrap()
            };
            let first_snapshot = world
                .snapshot(1)
                .expect("the first build published no snapshot");
            assert_eq!(
                boot_of(&first_snapshot).as_deref(),
                Some("boot-a"),
                "the publish synced"
            );
            let same_boot = world.engine(Some(world.sessions("b"))).await;
            let (seeded, _) = world
                .build(&same_boot, Warmed::new(&world.store, "second", 1, true))
                .await;
            assert_eq!(seeded_with(&seeded), "first");
            assert_eq!(
                boot_of(&first_snapshot).as_deref(),
                Some("boot-a"),
                "a build synced a snapshot it seeded from"
            );
            // the build seeded from a snapshot publishes its own, which the next seed takes.
            let snapshot = world
                .snapshot(1)
                .expect("the second build published no snapshot");
            std::fs::write(&boot, "boot-b\n").unwrap();
            if torn {
                let copy = shikumi_state::CacheDir::new(world.directory.path().join("cache"))
                    .named(&snapshot);
                let length = std::fs::metadata(&copy).unwrap().len();
                std::fs::write(&copy, vec![0u8; usize::try_from(length).unwrap()]).unwrap();
            }
            let rebooted = world.engine(Some(world.sessions("c"))).await;
            let (seeded, _) = world
                .build(&rebooted, Warmed::new(&world.store, "own", 1, true))
                .await;
            if torn {
                assert_eq!(seeded_with(&seeded), "none", "a torn snapshot seeded a run");
                assert_ne!(
                    world.snapshot(1),
                    Some(snapshot.clone()),
                    "a torn snapshot wasn't forgotten"
                );
            } else {
                assert_eq!(
                    seeded_with(&seeded),
                    "second",
                    "a snapshot that held didn't seed"
                );
                assert_eq!(
                    boot_of(&snapshot),
                    None,
                    "a snapshot that held wasn't confirmed"
                );
            }
        });
    }
}

/// writes `meminfo` as `/proc/meminfo` gives a machine with `available` bytes of `MemAvailable`.
fn plant_meminfo(meminfo: &Path, available: u64) {
    std::fs::write(
        meminfo,
        format!(
            "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
            (64u64 << 30) >> 10,
            available >> 10
        ),
    )
    .unwrap();
}

/// the memory filesystem the namespace tests that place a build in memory mount: the reserve's
/// 2 GiB has to be free for a build to be placed there, and a size only caps what's written.
const ROOMY: u64 = 4 << 30;

/// how many slots in the sessions directory `dir` hold a session.
fn sessions_in(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|entry| entry.file_name().len() == 64 && entry.path().join("session").is_dir())
            .count()
    })
}

// a run in memory works on its key's session in the worktree's sessions directory in the memory
// root: a first build's session is there once it's done, and the sessions directory on disk holds
// none until the upkeep writes it back, which leaves none in memory. the next build's run seeds
// from it as its own, copied back into memory to work on.
#[test]
fn a_run_in_memory_works_on_its_session_there_until_the_upkeep_writes_it_back() {
    shikumi_testing::passes_with_memory(
        "a_run_in_memory_works_on_its_session_there_until_the_upkeep_writes_it_back_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_run_in_memory_works_on_its_session_there_until_the_upkeep_writes_it_back"]
fn a_run_in_memory_works_on_its_session_there_until_the_upkeep_writes_it_back_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let sessions = world.sessions("a");
    let meminfo = world.directory.path().join("meminfo");
    plant_meminfo(&meminfo, 16 << 30);
    runtime().block_on(async {
        let (engine, root, placed) = world.placed(&sessions, &meminfo).await;
        let live = placed
            .live
            .clone()
            .expect("a build in a root has a live directory");
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        assert_eq!(sessions_in(&live), 1, "the run's session isn't in memory");
        assert_eq!(
            sessions_in(&sessions),
            0,
            "the run's session went to disk before the write-back"
        );
        assert!(std::fs::symlink_metadata(&sessions).unwrap().is_dir());
        drop(placed);
        assert_eq!(
            shikumi_engine::upkeep_memory(Some(root.clone())),
            Vec::<String>::new()
        );
        assert_eq!(
            sessions_in(&live),
            0,
            "the write-back left the session in memory"
        );
        assert_eq!(
            sessions_in(&sessions),
            1,
            "the write-back didn't put the session at rest on disk"
        );
        let (next, built) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(
            seeded_with(&next),
            "first",
            "the next build didn't seed from the session at rest"
        );
        assert_eq!(built.seeds.own, 1);
        assert_eq!(
            sessions_in(&live),
            1,
            "the next run didn't work on its session in memory"
        );
    });
}

// a run placed once the machine's available memory has come near its reserve works on disk, on
// its key's slot there: what an earlier build left in memory is written back first, so the run
// seeds from it as its own, and its session is at rest on disk once it's kept, nothing new in
// memory. the next build seeds from it.
#[test]
fn a_drained_run_works_on_its_slot_on_disk_once_memory_s_is_written_back() {
    shikumi_testing::passes_with_memory(
        "a_drained_run_works_on_its_slot_on_disk_once_memory_s_is_written_back_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_drained_run_works_on_its_slot_on_disk_once_memory_s_is_written_back"]
fn a_drained_run_works_on_its_slot_on_disk_once_memory_s_is_written_back_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let sessions = world.sessions("a");
    let meminfo = world.directory.path().join("meminfo");
    plant_meminfo(&meminfo, 16 << 30);
    runtime().block_on(async {
        let (engine, _root, placed) = world.placed(&sessions, &meminfo).await;
        let live = placed
            .live
            .clone()
            .expect("a build in a root has a live directory");
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        assert_eq!(
            sessions_in(&live),
            1,
            "the first build's session isn't in memory"
        );
        plant_meminfo(&meminfo, shikumi_state::memory::RESERVE + (256 << 20));
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(
                Arc::new(Warmed::new(&world.store, "second", 1, true)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("a build placed near the machine's reserve failed");
        assert_eq!(
            built.drained,
            Some(shikumi_engine::Drained::Reserve),
            "the build doesn't say the reserve drained it"
        );
        let text = String::from_utf8_lossy(&world.nar(&built.units[0].output).await).into_owned();
        assert_eq!(
            seeded_with(&text),
            "first",
            "the drained run didn't seed from the session memory held"
        );
        drop(built);
        assert_eq!(
            sessions_in(&live),
            0,
            "the drained run's session is in memory"
        );
        assert_eq!(
            sessions_in(&sessions),
            1,
            "the drained run's session isn't at rest on disk"
        );
        let lines = trace_lines(trace);
        let unit = lines
            .iter()
            .find_map(|line| match line {
                shikumi_trace::Line::Unit(unit) => Some(unit),
                _ => None,
            })
            .expect("the build's trace has its unit's line");
        assert_eq!(unit.ran_out, None);
        plant_meminfo(&meminfo, 16 << 30);
        let (next, _) = world
            .build(&engine, Warmed::new(&world.store, "own", 1, true))
            .await;
        assert_eq!(
            seeded_with(&next),
            "second",
            "the next build didn't seed from the drained run's session"
        );
    });
}

// a run placed near the reserve whose worktree has no session for its key seeds from the store's
// snapshot, as a run in memory would: the restore writes only into its key's slot on disk, so
// nothing more goes to the memory filesystem.
#[test]
fn a_run_placed_near_the_reserve_without_a_worktree_session_seeds_from_the_snapshot() {
    shikumi_testing::passes_with_memory(
        "a_run_placed_near_the_reserve_without_a_worktree_session_seeds_from_the_snapshot_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_run_placed_near_the_reserve_without_a_worktree_session_seeds_from_the_snapshot"]
fn a_run_placed_near_the_reserve_without_a_worktree_session_seeds_from_the_snapshot_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let meminfo = world.directory.path().join("meminfo");
    runtime().block_on(async {
        let other = world.engine(Some(world.sessions("a"))).await;
        let (_, published) = world
            .build(&other, Warmed::new(&world.store, "first", 1, true))
            .await;
        assert_eq!(
            published.len(),
            1,
            "the other worktree published no snapshot"
        );
        plant_meminfo(&meminfo, 16 << 30);
        let (engine, _root, _placed) = world.placed(&world.sessions("b"), &meminfo).await;
        plant_meminfo(&meminfo, shikumi_state::memory::RESERVE + (256 << 20));
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(
                Arc::new(Warmed::new(&world.store, "near", 1, true)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .expect("a build placed near the machine's reserve failed");
        assert_eq!(
            built.drained,
            Some(shikumi_engine::Drained::Reserve),
            "the build doesn't say the reserve drained it"
        );
        let text = String::from_utf8_lossy(&world.nar(&built.units[0].output).await).into_owned();
        assert_eq!(
            seeded_with(&text),
            "first",
            "the run on disk wasn't seeded from the store's snapshot"
        );
    });
}

/// an edit's build, in a namespace of its own and placed in memory, after a first build kept key
/// 1's session there, drained by the reserve where `near` says: the keeps it handed its
/// worktree's owner, the snapshot recorded for key 1 before it, the generations its owner writes,
/// and where its worktree's sessions are in memory.
async fn an_edit_s_keeps(
    world: &World,
    meminfo: &Path,
    near: bool,
) -> (
    Vec<shikumi_engine::HandedKeep>,
    Option<StorePath>,
    Generations,
    PathBuf,
) {
    plant_meminfo(meminfo, 16 << 30);
    let (engine, _root, placed) = world.placed(&world.sessions("a"), meminfo).await;
    world
        .build(&engine, Warmed::new(&world.store, "first", 1, true))
        .await;
    let before = world.snapshot(1);
    if near {
        plant_meminfo(meminfo, shikumi_state::memory::RESERVE + (256 << 20));
    }
    let generations = Generations::for_worktree(
        &world.directory.path().join("a"),
        NonZeroUsize::new(2).unwrap(),
    );
    let mut edit = engine
        .build_rooted(
            Arc::new(Warmed::new(&world.store, "second", 1, true)),
            &Arc::new(Trace::start()),
            shikumi_trace::Chain::start(),
            &Rooting {
                registered: shikumi_engine::Registered::done(),
                generations: generations.clone(),
                cached: false,
                owner: true,
                interrupt: None,
            },
        )
        .await
        .expect("an edit's build failed");
    assert_eq!(
        edit.drained,
        near.then_some(shikumi_engine::Drained::Reserve),
        "the build says the reserve drained it, or doesn't, against the machine planted"
    );
    assert!(
        edit.snapshots.is_empty(),
        "the edit's build published on its own path: {:?}",
        edit.snapshots
    );
    let keeps = handed_keeps(&mut edit);
    let live = placed
        .live
        .clone()
        .expect("a build in a root has a live directory");
    (keeps, before, generations, live)
}

/// the worktree's owner of `generations`, keeping its runs in the world's cache.
async fn owner_of(world: &World, generations: &Generations) -> shikumi_engine::Owner<MemoryStore> {
    shikumi_engine::Owner::hold(
        world.store.shared(),
        world.database.clone(),
        world.store.dir().clone(),
        (
            generations.dir(),
            shikumi_state::CacheDir::new(world.directory.path().join("cache")),
        ),
        shikumi_transport::MemoryHold::default(),
    )
    .await
    .unwrap()
}

// an edit's run seeded from its worktree's own session publishes its fresh one all the same, in
// memory or drained: the build hands its keep to the worktree's owner, which publishes it after
// the build returns, in the upkeep lane, and keeps it in its slot.
#[test]
fn an_edit_s_session_is_published_by_its_owner_after_the_build() {
    shikumi_testing::passes_with_memory(
        "an_edit_s_session_is_published_by_its_owner_after_the_build_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by an_edit_s_session_is_published_by_its_owner_after_the_build"]
fn an_edit_s_session_is_published_by_its_owner_after_the_build_inside() {
    shikumi_testing::in_memory_of_its_own();
    for near in [false, true] {
        let world = World::new();
        let meminfo = world.directory.path().join("meminfo");
        runtime().block_on(async {
            let (keeps, before, generations, _) = an_edit_s_keeps(&world, &meminfo, near).await;
            assert_eq!(
                keeps.len(),
                1,
                "the edit's build handed its owner nothing of its run's session, near: {near}"
            );
            let mut owner = owner_of(&world, &generations).await;
            let kept = owner.keep_runs(keeps, None, &Trace::start()).await;
            assert_eq!(kept.warnings, Vec::<String>::new());
            assert_eq!(kept.unpublished, 0);
            let after = world.snapshot(1);
            assert!(
                after.is_some() && after != before,
                "the owner didn't publish the edit's session, near {near}: {before:?} then \
                 {after:?}"
            );
        });
    }
}

// an owner's publishes land as one batch: each session's snapshot is written and synced on its
// own, then the batch is named with one sync of the cache's names and recorded in one transaction,
// a span of the owner's after every publish's, where each publish once synced and recorded alone.
#[test]
fn an_owner_s_publishes_land_with_one_sync_and_one_transaction() {
    shikumi_testing::passes_with_memory(
        "an_owner_s_publishes_land_with_one_sync_and_one_transaction_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by an_owner_s_publishes_land_with_one_sync_and_one_transaction"]
fn an_owner_s_publishes_land_with_one_sync_and_one_transaction_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let meminfo = world.directory.path().join("meminfo");
    runtime().block_on(async {
        let (keeps, _, generations, _) = an_edit_s_keeps(&world, &meminfo, false).await;
        assert!(
            !keeps.is_empty(),
            "the edit's build handed its owner nothing"
        );
        let mut owner = owner_of(&world, &generations).await;
        let writes = world.database.writes();
        let trace = Trace::start();
        let kept = owner.keep_runs(keeps, None, &trace).await;
        assert_eq!(kept.warnings, Vec::<String>::new());
        assert_eq!(
            world.database.writes() - writes,
            1,
            "the owner's publishes weren't recorded in one transaction"
        );
        let finished = trace.finish().unwrap();
        let publishes_end = finished
            .spans
            .iter()
            .filter(|span| span.step() == shikumi_trace::Step::IncrementalState)
            .map(|span| span.end_ns())
            .max()
            .expect("the owner's trace has its keeps' and publishes' spans");
        let landings: Vec<_> = finished
            .spans
            .iter()
            .filter(|span| span.step() == shikumi_trace::Step::State)
            .collect();
        assert_eq!(
            landings.len(),
            1,
            "the owner's publishes didn't land as one batch: {} landing spans",
            landings.len()
        );
        assert!(
            landings[0].start_ns() >= publishes_end,
            "the batch landed before every publish was written"
        );
        let mut bytes = Vec::new();
        finished.write(&mut bytes).unwrap();
        let lines = shikumi_trace::read(std::str::from_utf8(&bytes).unwrap())
            .expect("an owner's trace validates against its contract");
        let (publishes, landed) = publish_lines(&lines);
        assert!(!publishes.is_empty(), "the owner's trace says no publish");
        assert!(
            publishes
                .iter()
                .all(|(_, by)| *by == shikumi_trace::Publisher::Owner),
            "{publishes:?}"
        );
        assert_eq!(
            landed,
            [(
                shikumi_trace::Publisher::Owner,
                u32::try_from(publishes.len()).unwrap()
            )],
            "the owner's landing line doesn't count its publishes"
        );
    });
}

// a build that starts before the owner's lane publishes an edit's session pre-empts it: the
// session stays kept in its slot, unpublished, and the owner counts it.
#[test]
fn an_edit_s_session_the_lane_doesnt_publish_stays_kept_and_counted() {
    shikumi_testing::passes_with_memory(
        "an_edit_s_session_the_lane_doesnt_publish_stays_kept_and_counted_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by an_edit_s_session_the_lane_doesnt_publish_stays_kept_and_counted"]
fn an_edit_s_session_the_lane_doesnt_publish_stays_kept_and_counted_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let meminfo = world.directory.path().join("meminfo");
    runtime().block_on(async {
        let (keeps, before, generations, live) = an_edit_s_keeps(&world, &meminfo, false).await;
        assert_eq!(
            keeps.len(),
            1,
            "the edit's build handed its owner nothing of its run's session"
        );
        let root = shikumi_state::memory::Root::find_at(
            Path::new(shikumi_testing::MEMORY),
            shikumi_state::memory::Machine::at(&meminfo),
        )
        .unwrap();
        let building = root.building().unwrap();
        let mut owner = owner_of(&world, &generations).await;
        let kept = owner
            .keep_runs(keeps, Some(root.clone()), &Trace::start())
            .await;
        drop(building);
        assert_eq!(kept.unpublished, 1, "the pre-empted session wasn't counted");
        assert_eq!(
            world.snapshot(1),
            before,
            "a pre-empted session was published"
        );
        assert_eq!(
            sessions_in(&live),
            1,
            "the pre-empted session didn't stay kept in its slot"
        );
    });
}

// a test meant to run only in the namespace `passes_with_memory` makes refuses to run any other
// way, as `--run-ignored all` runs it, and says why. it's run here not through that wrapper but
// in a namespace with a memory filesystem of its own all the same, so even a test that wouldn't
// refuse writes nothing of the machine's.
#[test]
fn an_inside_test_run_outside_its_namespace_refuses_and_says_why() {
    let mut command = shikumi_testing::rerun(
        "a_run_in_memory_works_on_its_session_there_until_the_upkeep_writes_it_back_inside",
    );
    shikumi_testing::in_namespace(&mut command, Some(8 << 20));
    let ran = command.output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr),
    );
    assert!(
        !ran.status.success() && !stdout.contains("1 passed"),
        "a namespace-only test ran outside its namespace:\n{stdout}\n{stderr}"
    );
    assert!(
        stderr.contains("runs only in a namespace with a memory filesystem of its own"),
        "the refusal doesn't say why:\n{stdout}\n{stderr}"
    );
}

/// a finished trace's lines, read back through its contract.
fn trace_lines(trace: Arc<Trace>) -> Vec<shikumi_trace::Line> {
    let finished = Arc::try_unwrap(trace).unwrap().finish().unwrap();
    let mut bytes = Vec::new();
    finished.write(&mut bytes).unwrap();
    shikumi_trace::read(std::str::from_utf8(&bytes).unwrap())
        .expect("a real build's trace validates against its contract")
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
        .arg(Template::text(in_session(&self.store, &script))))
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
            bound_at: PathBuf::from(BOUND_AT),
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
        .arg(Template::text(in_session(&self.store, &script))))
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
            bound_at: PathBuf::from(BOUND_AT),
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
        assert_eq!(late::far(&finished.spans), Vec::new());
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
                let names = span.after().any(|span| span.index() == setup);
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
                registered: shikumi_engine::Registered::done(),
                generations: Generations::for_worktree(
                    &world.directory.path().join("a"),
                    NonZeroUsize::new(2).unwrap(),
                ),
                cached: false,
                owner: true,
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
        let failing = Many {
            failing: Some(1),
            ..Many::new(&world.store, &[1, 9], "first")
        };
        let trace = Arc::new(Trace::start());
        let built = engine
            .build(Arc::new(failing), &trace, shikumi_trace::Chain::start())
            .await;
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
            registered: shikumi_engine::Registered::done(),
            generations: generations.clone(),
            cached,
            owner: false,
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

/// the runs' keeps `built` handed its worktree's owner, taken out of it.
fn handed_keeps<H>(built: &mut shikumi_engine::Built<H>) -> Vec<shikumi_engine::HandedKeep> {
    match std::mem::replace(&mut built.rooted_by, shikumi_engine::RootedBy::Nothing) {
        shikumi_engine::RootedBy::Owner { keeps, .. } => keeps,
        _ => Vec::new(),
    }
}

// the owner's publishes are steps of the user's upkeep lane: while a build of the user's runs, or
// another owner's upkeep holds the lane, none starts. the session stays kept in its slot, which
// the worktree's next build seeds from, and no snapshot is recorded or listed by the generation.
#[test]
fn a_publish_the_lane_doesnt_start_leaves_its_session_kept_and_its_snapshot_out() {
    for holder in ["a build", "another owner"] {
        let world = World::new();
        runtime().block_on(async {
            let generations = Generations::for_worktree(
                &world.directory.path().join("a"),
                NonZeroUsize::new(2).unwrap(),
            );
            let rooting = |owner: Option<PathBuf>| Rooting {
                registered: shikumi_engine::Registered::done(),
                generations: generations.clone(),
                cached: false,
                owner: owner.is_some(),
                interrupt: None,
            };
            let engine = world.engine(Some(world.sessions("a"))).await;
            let mut first = engine
                .build_rooted(
                    Arc::new(Warmed::new(&world.store, "first", 1, true)),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                    &rooting(Some(world.directory.path().join("pending"))),
                )
                .await
                .unwrap();
            let keeps = handed_keeps(&mut first);
            assert_eq!(
                keeps.len(),
                1,
                "the build handed its owner no keep, so the test can't fail"
            );
            drop(first);
            let cache = shikumi_state::CacheDir::new(world.directory.path().join("cache"));
            let locks = shikumi_state::memory::Locks::Cache(&cache);
            let building = (holder == "a build").then(|| locks.building().unwrap());
            let upkeeping = (holder == "another owner").then(|| {
                locks
                    .upkeep()
                    .unwrap()
                    .expect("nothing else holds the test's upkeep lock")
            });
            let mut owner = shikumi_engine::Owner::hold(
                world.store.shared(),
                world.database.clone(),
                world.store.dir().clone(),
                (generations.dir(), cache.clone()),
                shikumi_transport::MemoryHold::default(),
            )
            .await
            .unwrap();
            let kept = owner.keep_runs(keeps, None, &Trace::start()).await;
            drop((building, upkeeping));
            assert_eq!(
                kept.unpublished, 1,
                "with {holder} in the lane, a publish started"
            );
            drop(
                owner
                    .run(&Trace::start(), &mut shikumi_trace::Chain::start())
                    .await
                    .unwrap(),
            );
            assert_eq!(world.snapshot(1), None, "{holder}: a snapshot was recorded");
            assert!(
                generations.snapshots().is_empty(),
                "{holder}: the generation lists a snapshot"
            );
            let (_, next) = world
                .built(&engine, Warmed::new(&world.store, "second", 1, true))
                .await;
            assert_eq!(next.seeds.own, 1, "{holder}: the kept session went");
        });
    }
}

// a build that hands over hands each run's keep and publish to the worktree's owner with its
// key's lock: it publishes nothing itself, so no snapshot is recorded when it returns. the owner
// keeps the session and publishes it, so the snapshot is in the cache and recorded, the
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
        let rooting = |owner: Option<PathBuf>| Rooting {
            registered: shikumi_engine::Registered::done(),
            generations: generations.clone(),
            cached: false,
            owner: owner.is_some(),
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
            (
                generations.dir(),
                shikumi_state::CacheDir::new(world.directory.path().join("cache")),
            ),
            shikumi_transport::MemoryHold::default(),
        )
        .await
        .unwrap();
        let owned = Trace::start();
        let kept = owner.keep_runs(keeps, None, &owned).await;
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
        // the snapshot is the cache's, so the generation the owner wrote lists it as local, which
        // is what keeps eviction from it.
        let (_, local) = generations
            .newest_identity(world.store.dir())
            .expect("the owner wrote a generation");
        assert!(
            local.contains(&snapshot),
            "the generation the owner wrote doesn't list the snapshot it published"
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
        let row = world
            .database
            .read(|read| read.cached(std::iter::once(&snapshot)))
            .unwrap();
        assert!(
            row.contains_key(&snapshot),
            "the published snapshot isn't in the cache"
        );
    });
}
