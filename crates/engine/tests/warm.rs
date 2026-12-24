//! the owned sandbox's warm state, against a store held in memory that keeps its paths on disk.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_action::{Action, Family, Program, Template, Work, Writes};
use shikumi_derivation::{Sha256, StoreName, StorePath};
use shikumi_engine::{Asked, Choice, Config, Engine, Guard, Pair, Plan, Rooting, Unit, Warm};
use shikumi_outputs::Generations;
use shikumi_state::Database;
use shikumi_testing::{running, runtime};
use shikumi_trace::{Outcome, Run, Seed, Trace};
use shikumi_transport::{MemoryStore, Operation};

mod common;
#[path = "common/config.rs"]
mod config;
#[path = "common/locks.rs"]
mod locks;
#[path = "common/memory.rs"]
mod memory;
#[path = "common/programs.rs"]
mod programs;
#[path = "common/world.rs"]
mod world;

use world::{AT, BOUND_AT, Many, World, in_session, seeded_with, seeds_of};

/// inside the warm directory, the session before the one a finished run leaves, which the next
/// run removes, as rustc 1.99.0 deletes every finished session but its own and the most recent
/// other, and 1.100.0 every one but its own (compiler/rustc_incremental/src/persist/fs.rs,
/// `garbage_collect_session_directories`). either way, a session holding links to the kept one's
/// work products goes inside the run.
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
    /// whether the output names the seed. a unit whose output mustn't change writes a constant.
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
    /// how long saying whether a session suits the run takes, as a pass over a large crate's
    /// reads does.
    slow_suits: Option<std::time::Duration>,
    /// the threads saying whether a session suits the run ran on.
    suited_on: Arc<std::sync::Mutex<Vec<std::thread::ThreadId>>>,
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
            slow_suits: None,
            suited_on: Arc::default(),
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
            // a failed compile works in a session of its own beside the one it was given, as
            // rustc 1.99.0 and 1.100.0 do (`rustc_incremental/src/persist/fs.rs`), and finishes
            // none of it.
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
            // but the most recent other, and leaves one in its place. each holds a hard link to a
            // work product every run keeps, as a replaced rustc session's work products are links
            // to the ones the newer session reused. so the removal changes a kept file's ctime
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
            self.store.busybox.clone(),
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
            work: None,
            env: env.clone(),
        })
    }

    fn suits(&self, _env: &BTreeMap<String, String>, _reads: &str) -> Result<(), String> {
        self.suited_on
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        if let Some(slow) = self.slow_suits {
            std::thread::sleep(slow);
        }
        if self.fits {
            Ok(())
        } else {
            Err("`SHK_READ` isn't what the session's compile read".to_owned())
        }
    }
}

/// `key`'s keeping lock held shared, as a run looking at it holds it, by a thread that lets it go
/// after 300 ms and gives back when, on the monotonic clock.
fn looking_at_keeping_lock(
    sessions: &shikumi_engine::Sessions,
    key: &Sha256,
) -> std::thread::JoinHandle<u64> {
    std::fs::create_dir_all(&sessions.dir).unwrap();
    let look = std::fs::File::create(sessions.keeping_lock(key)).unwrap();
    look.lock_shared().unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        let let_go_ns = shikumi_parallel::monotonic_ns();
        drop(look);
        let_go_ns
    })
}

/// a rooting in `generations`, its registration done and nothing cached, handing its runs' keeps
/// to an owner where `owner` says.
fn rooting(generations: Generations, owner: bool) -> Rooting {
    Rooting {
        registered: shikumi_engine::Registered::done(),
        generations,
        cached: false,
        owner,
        interrupt: None,
    }
}

// the warm tests' own ways into the world beside the ones every warm test shares.
impl World {
    /// the owner of the worktree whose generations are `generations`, over the world's store and
    /// database.
    async fn owner(&self, generations: &Generations) -> shikumi_engine::Owner<MemoryStore> {
        shikumi_engine::Owner::hold(
            self.store.shared(),
            self.database.clone(),
            self.store.dir().clone(),
            generations.dir(),
            shikumi_transport::MemoryHold::default(),
        )
        .await
        .unwrap()
    }

    /// an engine placed in the namespace's memory root as a build of the worktree whose sessions
    /// are `sessions` is, reading the machine's memory from `meminfo`. its runs work in memory,
    /// with the same directories on disk to go on in, and on its worktree's sessions in the
    /// cache. it returns the root too, and the placement, whose build lock goes with it.
    async fn placed(
        &self,
        sessions: &shikumi_engine::Sessions,
        meminfo: &Path,
    ) -> (
        Engine<MemoryStore>,
        shikumi_state::memory::Root,
        shikumi_state::memory::Placed,
    ) {
        let locks = shikumi_state::locks::Locks::at(&self.directory.path().join("locks"));
        use shikumi_state::memory::{Machine, Root, Work};
        let root = Root::find_at(Path::new(shikumi_testing::MEMORY), Machine::at(meminfo))
            .expect("the namespace mounts a memory filesystem");
        let state = shikumi_state::StateDir::new(self.directory.path().join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let placed =
            shikumi_state::memory::place((Some(&root), locks.building().unwrap()), &state, |_| {})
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
                    dir: shikumi_cache::CacheDir::new(self.directory.path().join("cache")),
                    handed: shikumi_engine::WorkPlace {
                        dir: memory.handed.clone(),
                        disk: Some(disk.handed.clone()),
                    },
                    locks,
                    fetching: shikumi_engine::Fetching::on_disk(
                        self.directory.path().join("fetches"),
                    ),
                },
                sessions: Some(sessions.clone()),
                machine: Some(shikumi_state::memory::Machine::at(meminfo)),
                cores: NonZeroUsize::new(4).unwrap(),
            },
        )
        .await
        .unwrap();
        assert_eq!(fallback, None, "the owned sandbox can't start here");
        (engine, root, placed)
    }

    /// builds `plan` and returns its one output's contents and what its runs were seeded from.
    async fn build(
        &self,
        engine: &Engine<MemoryStore>,
        plan: Warmed,
    ) -> (String, shikumi_engine::Seeds) {
        let (text, built) = self.built(engine, plan).await;
        (text, built.seeds)
    }

    /// the session in `key`'s slot of the worktree whose sessions are `sessions`.
    fn session(sessions: &shikumi_engine::Sessions, key: u8) -> PathBuf {
        sessions
            .dir
            .join(Sha256::from_bytes([key; 32]).to_hex())
            .join("session")
    }

    /// the record of the session kept in `key`'s slot of the worktree whose sessions are
    /// `sessions`, if one is kept.
    fn kept(&self, sessions: &shikumi_engine::Sessions, key: u8) -> Option<Vec<u8>> {
        let (dir, key) = (sessions.dir.clone(), Sha256::from_bytes([key; 32]));
        self.database
            .read(move |read| read.kept_session(&dir, &key))
            .unwrap()
            .map(|kept| kept.record)
    }

    /// the world's database in a boot of its own, named `boot`. it's what a test that reboots the
    /// machine gives the builds after.
    fn in_boot(&self, boot: &str) -> Database {
        let id = self.directory.path().join(format!("boot-{boot}"));
        std::fs::write(&id, format!("{boot}\n")).unwrap();
        self.database
            .clone()
            .with_boot(shikumi_state::Boot::at(&id))
    }
}

/// the inode of the file `name` in the session at `session`.
fn inode_of(session: &Path, name: &str) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(session.join(name)).unwrap().ino()
}

/// a run that keeps a work product, linked from the newest earlier session in its slot, as rustc
/// keeps a codegen unit it reuses. it's what shows whether a seed shares its donor's files.
fn producing(store: &common::Store, tag: &str) -> Warmed {
    Warmed {
        product: true,
        ..Warmed::new(store, tag, 1, true)
    }
}

// a worktree with no session of a key seeds from the newest another worktree kept, by linking
// its files into its own slot, so the two share the work products rustc never writes again. the
// links move the donor's ctimes, and its record is taken again under its lock, so it still seeds
// its own worktree's next build.
#[test]
fn a_new_worktree_seeds_by_link_and_the_donor_still_validates() {
    let world = World::new();
    runtime().block_on(async {
        let (a, b) = (world.sessions("a"), world.sessions("b"));
        let engine = world.engine(Some(a.clone())).await;
        let (first, _) = world.build(&engine, producing(&world.store, "first")).await;
        assert_eq!(seeded_with(&first), "none");
        let other = world.engine(Some(b.clone())).await;
        let (second, seeds) = world.build(&other, producing(&world.store, "second")).await;
        assert_eq!(
            seeded_with(&second),
            "first",
            "the new worktree wasn't seeded"
        );
        assert_eq!(
            seeds.of(Seed::Linked),
            1,
            "the new worktree's seed wasn't linked"
        );
        assert_eq!(
            inode_of(&World::session(&a, 1), "s-first/product.o"),
            inode_of(&World::session(&b, 1), "s-first/product.o"),
            "the new worktree's seed shares no file with its donor's"
        );
        let (third, seeds) = world.build(&engine, producing(&world.store, "third")).await;
        assert_eq!(seeded_with(&third), "first");
        assert_eq!(
            seeds.of(Seed::Own),
            1,
            "the donor's session didn't check out once a link was made of it"
        );
    });
}

// a worktree that's gone leaves its slots in the cache, and the newest of a key's is adopted by
// the next worktree that has none. it's renamed into its slot whole, files and record, so nothing
// is copied and the gone worktree holds nothing of it after.
#[test]
fn a_gone_worktree_s_slot_is_adopted() {
    let world = World::new();
    runtime().block_on(async {
        let (a, b) = (world.sessions("a"), world.sessions("b"));
        let engine = world.engine(Some(a.clone())).await;
        world.build(&engine, producing(&world.store, "first")).await;
        let product = inode_of(&World::session(&a, 1), "s-first/product.o");
        shikumi_tree::remove_tree(&world.roots("a")).unwrap();
        let other = world.engine(Some(b.clone())).await;
        let (second, seeds) = world.build(&other, producing(&world.store, "second")).await;
        assert_eq!(
            seeded_with(&second),
            "first",
            "the new worktree wasn't seeded"
        );
        assert_eq!(
            seeds.of(Seed::Adopted),
            1,
            "the gone worktree's slot wasn't adopted"
        );
        assert_eq!(
            inode_of(&World::session(&b, 1), "s-first/product.o"),
            product,
            "the adopted session's files aren't the gone worktree's"
        );
        assert!(
            !World::session(&a, 1).exists(),
            "the gone worktree still holds the slot it gave up"
        );
    });
}

// after a reboot no kept stat vouches for its file, since an unclean end can leave a file torn
// with the stat it had. a slot whose every file still has its recorded bytes seeds the next
// build all the same, its record taken again once.
#[test]
fn a_sound_slot_after_a_reboot_seeds() {
    let world = World::new();
    runtime().block_on(async {
        let a = world.sessions("a");
        let engine = world.engine(Some(a.clone())).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let rebooted = world.engine_in(world.in_boot("after"), Some(a), None).await;
        let (second, seeds) = world
            .build(&rebooted, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(seeded_with(&second), "first");
        assert_eq!(
            seeds.of(Seed::Own),
            1,
            "a sound slot wasn't seeded after a reboot"
        );
    });
}

// a file torn by an unclean end, its bytes no longer those its keep recorded, makes its slot a
// miss after the reboot, with a reason, and nothing seeds the unit. no slot is left that holds.
#[test]
fn a_torn_file_after_a_reboot_is_a_miss_never_a_seed() {
    let world = World::new();
    runtime().block_on(async {
        let a = world.sessions("a");
        let engine = world.engine(Some(a.clone())).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        let state = World::session(&a, 1).join("state");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "first\n");
        std::fs::write(&state, "fxrst\n").unwrap();
        let rebooted = world.engine_in(world.in_boot("after"), Some(a), None).await;
        let (second, built) = world
            .built(&rebooted, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(
            seeded_with(&second),
            "none",
            "a torn slot, or anything else, seeded the build"
        );
        assert_eq!(built.seeds, shikumi_engine::Seeds::default());
        assert!(
            built
                .warnings
                .iter()
                .any(|warning| warning.contains("changed since it was kept")),
            "the miss wasn't told: {:?}",
            built.warnings
        );
    });
}

// a unit's warm work is traced as two spans, its seed and its keep, from an empty start and from
// its own session alike.
#[test]
fn a_unit_s_seed_and_keep_are_each_a_span_of_their_own() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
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
        }
        assert_eq!(
            counts,
            [2, 2],
            "a build from an empty start or from its own session doesn't seed and keep, a span \
             each"
        );
    });
}

// a finished run leaves nothing for a remover. the sessions directory's set-aside holds only what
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
            !shikumi_engine::has_set_aside(&sessions.dir),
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
    let sessions = sessions.dir;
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
// kept work product, linked from the removed session, never reads as a change since the keep. each
// next build seeds from its worktree's own session.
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
                built.seeds.of(Seed::Own),
                1,
                "the kept session read as changed once rustc removed its older session, so the \
                 build seeded from the snapshot"
            );
        }
    });
}

// a seeded run's session counts as reused exactly the work products it kept from its seed, as
// rustc keeps a codegen unit it didn't need to build again. it counts none from an empty start,
// and in a seeded run neither the files it wrote again nor the ones it removed.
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
        assert_eq!((first.seeds.of(Seed::Own), first.reused), (0, 0));
        let (_, second) = world.built(&engine, plan("second")).await;
        assert_eq!(second.seeds.of(Seed::Own), 1);
        assert_eq!(second.reused, 1, "only the work product outlived its seed");
        let (_, unseeded) = world
            .built(&engine, Warmed::new(&world.store, "x", 2, true))
            .await;
        assert_eq!(
            unseeded.reused, 0,
            "a run with nothing to reuse reused nothing"
        );
        // the same seeded run handed to the worktree's owner. the build counts nothing it didn't
        // keep, and the owner, keeping it, counts what the build would have.
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = rooting(generations.clone(), true);
        let mut handing = engine
            .build_rooted(
                Arc::new(plan("third")),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        assert_eq!(handing.seeds.of(Seed::Own), 1);
        assert_eq!(handing.reused, 0, "the build counted a keep it handed over");
        let keeps = handed_keeps(&mut handing);
        assert_eq!(keeps.len(), 1, "the build handed its owner no keep");
        drop(handing);
        let mut owner = world.owner(&generations).await;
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
            "the owner's trace hasn't one span of the run it kept"
        );
    });
}

/// how long a build that has nothing to wait for has to finish, far past what one takes here.
const NO_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

// a build whose key its own worktree's keep in flight holds seeds from that keep once it's made.
// it waits for that keep alone, as a step of its own its trace keeps by the trace's rules, and
// never goes unseeded for it. the keep is held past the time a build with nothing to wait for
// takes, and made only then.
#[test]
fn a_build_seeds_from_its_worktree_s_keep_in_flight() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = rooting(generations.clone(), true);
        let mut lead = engine
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "lead", 1, true)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        let keeps = handed_keeps(&mut lead);
        assert_eq!(keeps.len(), 1, "the lead handed its owner no keep");
        drop(lead);
        let trace = Arc::new(Trace::start());
        let timed = engine.build(
            Arc::new(Warmed::new(&world.store, "timed", 1, true)),
            &trace,
            shikumi_trace::Chain::start(),
        );
        tokio::pin!(timed);
        let unwaited = tokio::select! {
            built = &mut timed => Some(built),
            () = tokio::time::sleep(NO_WAIT) => None,
        };
        let mut owner = world.owner(&generations).await;
        let kept = owner.keep_runs(keeps, &Trace::start()).await;
        assert_eq!(kept.warnings, Vec::<String>::new());
        let built = match unwaited {
            Some(built) => built,
            None => timed.await,
        }
        .unwrap();
        assert_eq!(
            (built.seeds.of(Seed::Own), built.warnings.clone()),
            (1, Vec::<String>::new()),
            "the build didn't seed from its worktree's keep in flight"
        );
        drop(built);
        let finished = trace.finish();
        assert!(
            finished.is_ok(),
            "the build's trace broke its rules: {:?}",
            finished.err()
        );
    });
}

// a run looking at a keeping lock never stands in the way of a keep marking itself. with a look
// holding the lock as the lead hands its keep, the keep is still marked once the look lets go, and
// the next build waits for it and seeds from it.
#[test]
fn a_look_at_the_keeping_lock_never_leaves_a_handed_keep_unmarked() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = rooting(generations.clone(), true);
        let key = Sha256::from_bytes([1; 32]);
        let letting_go = looking_at_keeping_lock(&sessions, &key);
        let mut lead = engine
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "lead", 1, true)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        letting_go.join().unwrap();
        let keeps = handed_keeps(&mut lead);
        assert_eq!(keeps.len(), 1, "the lead handed its owner no keep");
        drop(lead);
        let timed = world.built(&engine, Warmed::new(&world.store, "timed", 1, true));
        tokio::pin!(timed);
        let unwaited = tokio::select! {
            built = &mut timed => Some(built),
            () = tokio::time::sleep(NO_WAIT) => None,
        };
        let mut owner = world.owner(&generations).await;
        let kept = owner.keep_runs(keeps, &Trace::start()).await;
        assert_eq!(kept.warnings, Vec::<String>::new());
        let (_, built) = match unwaited {
            Some(built) => built,
            None => timed.await,
        };
        assert_eq!(
            (built.seeds.of(Seed::Own), built.warnings.clone()),
            (1, Vec::<String>::new()),
            "a look at the keeping lock left the handed keep unmarked"
        );
    });
}

// a build's end waits on no keep's mark. each run marks its keep as it ends, while it still holds
// its key, so the end hands over marks already taken. with a look holding a keeping lock as the
// lead builds, the lead's run waits for it inside its own keep-mark step, which ends after the look
// let go, whatever either takes.
#[test]
fn a_build_s_end_waits_on_no_keep_s_mark() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = rooting(generations, true);
        let key = Sha256::from_bytes([1; 32]);
        let letting_go = looking_at_keeping_lock(&sessions, &key);
        let trace = Arc::new(Trace::start());
        let mut lead = engine
            .build_rooted(
                Arc::new(Warmed::new(&world.store, "lead", 1, true)),
                &trace,
                shikumi_trace::Chain::start(),
                &rooting,
            )
            .await
            .unwrap();
        let let_go_ns = letting_go.join().unwrap();
        assert_eq!(
            handed_keeps(&mut lead).len(),
            1,
            "the lead handed its owner no keep"
        );
        drop(lead);
        let finished = Arc::into_inner(trace).unwrap().finish().unwrap();
        let marked: Vec<u64> = finished
            .spans
            .iter()
            .filter(|span| span.step() == shikumi_trace::Step::KeepMark)
            .map(|span| finished.header.started_at_monotonic_ns + span.end_ns())
            .collect();
        assert!(
            marked.len() == 1 && marked[0] >= let_go_ns,
            "the lead's run didn't wait for the look inside its keep mark: marks ended at \
             {marked:?}, the look let go at {let_go_ns}"
        );
    });
}

// a key held by another run is never waited for, whatever lies beside it. with a keeping lock's
// file left there by an earlier keep and no one holding it, the build goes on unseeded, saying
// another run holds the key. the key stays held until the build has returned, so a build that
// waited for it would never return, and the test would hang to its deadline.
#[test]
fn a_key_another_run_holds_is_never_waited_for_beside_a_stale_keeping_file() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        let key = Sha256::from_bytes([1; 32]);
        std::fs::create_dir_all(&sessions.dir).unwrap();
        std::fs::write(sessions.keeping_lock(&key), "").unwrap();
        let held = shikumi_state::lock::try_take(&sessions.key_lock(&key))
            .unwrap()
            .expect("nothing else holds the key");
        let built = world
            .built(&engine, Warmed::new(&world.store, "next", 1, true))
            .await;
        drop(held);
        assert_eq!(built.1.seeds.of(Seed::Own), 0);
        assert!(
            built
                .1
                .warnings
                .iter()
                .any(|warning| warning.contains("another run of its key holds it")),
            "{:?}",
            built.1.warnings
        );
    });
}

// a key that differs in anything is a miss, whatever is kept for another.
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

// a session whose run read an environment this build doesn't give is a miss.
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

// a worktree's session changed after it was kept no longer matches its record, so it's a miss.
// the build starts empty, never from the changed bytes.
#[test]
fn a_session_changed_since_it_was_kept_is_never_seeded() {
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        world
            .build(&engine, Warmed::new(&world.store, "first", 1, true))
            .await;
        std::fs::write(World::session(&sessions, 1).join("state"), "tampered\n").unwrap();
        let (second, _) = world
            .build(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_ne!(
            seeded_with(&second),
            "tampered",
            "a changed session was seeded"
        );
        assert_eq!(seeded_with(&second), "none");
    });
}

// two worktrees build one key side by side. each keeps its own session in its own slot, its
// record whole, and each worktree's next build seeds from its own.
#[test]
fn concurrent_builds_of_one_key_in_two_worktrees_each_keep_their_own() {
    let world = World::new();
    runtime().block_on(async {
        let (a, b) = (
            world.engine(Some(world.sessions("a"))).await,
            world.engine(Some(world.sessions("b"))).await,
        );
        tokio::join!(
            world.build(&a, Warmed::new(&world.store, "first", 1, true)),
            world.build(&b, Warmed::new(&world.store, "second", 1, true)),
        );
        let ((after_a, seeds_a), (after_b, seeds_b)) = tokio::join!(
            world.build(&a, Warmed::new(&world.store, "own", 1, true)),
            world.build(&b, Warmed::new(&world.store, "own", 1, true)),
        );
        assert_eq!((seeds_a.of(Seed::Own), seeds_b.of(Seed::Own)), (1, 1));
        assert_eq!(
            (seeded_with(&after_a), seeded_with(&after_b)),
            ("first", "second")
        );
    });
}

// a compile that fails finishes no session, so the worktree's latest stays its own. the next
// build seeds from it, not from nothing.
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
        assert_eq!(built.seeds.of(Seed::Own), 1);
    });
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

/// the memory filesystem the namespace tests that place a build in memory mount. it's past
/// `shikumi_state::memory::RESERVE`, which has to be free for a build to be placed there. a size
/// only caps what's written.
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

/// how many directories under `dir`, at any depth, are named as a key's slot is.
fn slots_under(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let here = name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
                let below = match entry.file_type() {
                    Ok(kind) if kind.is_dir() => slots_under(&entry.path()),
                    _ => 0,
                };
                usize::from(here) + below
            })
            .sum()
    })
}

// a build placed in memory, near the reserve or not, works on its sessions at rest in the cache,
// never on the memory filesystem. its key's slot is there once the build is done, and the
// session an edit's owner keeps after the build is the next worktree's to seed from.
#[test]
fn a_build_in_memory_keeps_its_sessions_at_rest_in_the_cache() {
    shikumi_testing::passes_with_memory(
        "a_build_in_memory_keeps_its_sessions_at_rest_in_the_cache_inside",
        ROOMY,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_build_in_memory_keeps_its_sessions_at_rest_in_the_cache"]
fn a_build_in_memory_keeps_its_sessions_at_rest_in_the_cache_inside() {
    shikumi_testing::in_memory_of_its_own();
    for near in [false, true] {
        let world = World::new();
        let sessions = world.sessions("a");
        let meminfo = world.directory.path().join("meminfo");
        plant_meminfo(&meminfo, 16 << 30);
        runtime().block_on(async {
            let (engine, root, _placed) = world.placed(&sessions, &meminfo).await;
            world
                .build(&engine, Warmed::new(&world.store, "first", 1, true))
                .await;
            assert_eq!(
                sessions_in(&sessions.dir),
                1,
                "the run's session isn't at rest in the cache"
            );
            assert_eq!(slots_under(root.dir()), 0, "a session went to memory");
            if near {
                plant_meminfo(&meminfo, shikumi_state::memory::RESERVE + (256 << 20));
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
                    &rooting(generations.clone(), true),
                )
                .await
                .expect("an edit's build failed");
            assert_eq!(
                edit.drained,
                near.then_some(shikumi_engine::Drained::Reserve),
                "the build says the reserve drained it, or doesn't, against the machine planted"
            );
            assert_eq!(
                edit.seeds.of(Seed::Own),
                1,
                "near {near}: the edit didn't seed its own"
            );
            let keeps = handed_keeps(&mut edit);
            assert_eq!(
                keeps.len(),
                1,
                "near {near}: the edit handed its owner no keep"
            );
            drop(edit);
            let mut owner = world.owner(&generations).await;
            let kept = owner.keep_runs(keeps, &Trace::start()).await;
            assert_eq!(kept.warnings, Vec::<String>::new());
            assert_eq!(
                slots_under(root.dir()),
                0,
                "near {near}: a session went to memory"
            );
            plant_meminfo(&meminfo, 16 << 30);
            let other = world.engine(Some(world.sessions("b"))).await;
            let (third, _) = world
                .build(&other, Warmed::new(&world.store, "third", 1, true))
                .await;
            assert_eq!(
                seeded_with(&third),
                "second",
                "near {near}: the session the owner kept wasn't the next worktree's seed"
            );
        });
    }
}

// a test meant to run only in the namespace `passes_with_memory` makes refuses to run any other
// way, as `--run-ignored all` runs it, and says why. it's run here not through that wrapper but
// in a namespace with a memory filesystem of its own all the same, so even a test that wouldn't
// refuse writes nothing of the machine's.
#[test]
fn an_inside_test_run_outside_its_namespace_refuses_and_says_why() {
    let mut command =
        shikumi_testing::rerun("a_build_in_memory_keeps_its_sessions_at_rest_in_the_cache_inside");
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
// session that read nothing. the run's seed goes back, and a slot whose reads file's place holds
// what no seed held there goes aside, so the next build starts empty rather than failing to read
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
        let (next, after) = world
            .built(&engine, Warmed::new(&world.store, "second", 1, true))
            .await;
        assert_eq!(seeded_with(&next), "none");
        assert_eq!(
            after.warnings,
            Vec::<String>::new(),
            "the slot the unreadable run gave back wasn't set aside"
        );
    });
}

/// a library's two units as one paired plan. the codegen unit writes the metadata from its warm
/// directory, says so, and leaves the directory. the metadata unit, run as its own process, writes
/// `alone` as its metadata, which no release of the codegen unit's ever holds. `tag` is in both
/// units' scripts, so changing it runs the pair again. `fills` says what the codegen unit fills
/// memory with.
struct Paired {
    units: Vec<Unit>,
    pairs: Vec<Pair>,
    tag: String,
    fills: Fills,
    store: common::Store,
}

/// what a [`Paired`] codegen unit fills a small memory filesystem with, which has no room for
/// 16 MiB, and the disk does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fills {
    /// nothing.
    Nothing,
    /// 16 MiB written into its output before it says its metadata is written.
    BeforeRelease,
    /// its tool writes a token of its own run into its work in the warm directory and releases
    /// the metadata from there, says it finished, and then places 16 MiB and the work. told to
    /// place, it places the work alone.
    Placing,
    /// its tool writes a token of its own run into the metadata and says it's written, waits for
    /// the test to let it go, carrying [`RELEASED_THEN_FILLS`], and then writes 16 MiB before its
    /// rlib holds the same token, all before it would say it finished.
    AfterRelease,
}

/// what an [`Fills::AfterRelease`] codegen unit's program waits carrying.
const RELEASED_THEN_FILLS: &str = "a-pair-released-then-filled";

/// a test unit's tool's run, read from the line it says it finished in.
fn finished_tool(line: &str) -> Option<shikumi_engine::ToolRun> {
    let now = shikumi_trace::monotonic_ns();
    (line == TOOL_FINISHED).then(|| shikumi_engine::ToolRun {
        start_ns: now - 1_000_000,
        end_ns: now,
        finished: true,
        ..shikumi_engine::ToolRun::default()
    })
}

/// the work a test unit keeps in its warm directory, and the variable that tells it to place.
fn test_work() -> shikumi_engine::WarmWork {
    shikumi_engine::WarmWork {
        path: PathBuf::from("work"),
        place: TEST_PLACE.to_owned(),
    }
}

/// a test unit's script that, told to place, places what `placed` copies of its work and stops.
/// otherwise its tool writes its work in the warm directory with `tool`, says it finished, and
/// then fills memory with 16 MiB before `placed_after` puts the work in its output.
fn tool_then_place(bb: &str, (placed, tool, placed_after): (&str, &str, &str)) -> String {
    format!(
        "if [ -n \"${{{TEST_PLACE}+x}}\" ]; then {bb} mkdir -p $out; {placed}; \
         {bb} rm -r {AT}/work; exit 0; fi; \
         {bb} rm -f {AT}/reads; {bb} rm -rf {AT}/work; {bb} mkdir -p {AT}/work; {tool}; \
         echo '{TOOL_FINISHED}' >&2; echo finished > {AT}/reads; {bb} mkdir -p $out; \
         {bb} dd if=/dev/zero of=$out/fill bs=1M count=16 || exit 1; {placed_after}; \
         {bb} rm -r {AT}/work"
    )
}

/// the line a test unit's tool says it finished in.
const TOOL_FINISHED: &str = "tool finished";

/// the variable that tells a test unit to place what its tool finished.
const TEST_PLACE: &str = "TEST_PLACE";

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
            fills: Fills::Nothing,
            store: store.clone(),
        }
    }

    fn filling(self, fills: Fills) -> Self {
        Self { fills, ..self }
    }
}

impl Plan for Paired {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn tool_ran(&self, line: &str) -> Option<shikumi_engine::ToolRun> {
        finished_tool(line)
    }

    fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    fn action(&self, unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let metadata = format!(
            "{bb} mkdir -p $out; {{ {bb} cat {AT}/state 2>/dev/null || echo none; }} > $out/lib.rmeta"
        );
        let tag = &self.tag;
        let script = if unit == 0 {
            format!("{bb} mkdir -p $out; echo alone > $out/lib.rmeta; : {tag}")
        } else if self.fills == Fills::Placing {
            let work = format!("{AT}/work");
            let placed = format!(
                "{bb} cp {work}/lib.rmeta $out/lib.rmeta; echo 'metadata written'; \
                 {bb} cp {work}/lib.rlib $out/lib.rlib"
            );
            let tool = format!(
                "token=token:$({bb} od -An -N8 -tx8 /dev/urandom | {bb} tr -d ' '); \
                 echo $token > {work}/lib.rmeta; echo $token > {work}/lib.rlib; : {tag}; \
                 {bb} mkdir -p $out; {bb} cp {work}/lib.rmeta $out/lib.rmeta; \
                 echo 'metadata written'"
            );
            let placed_after = format!("{bb} cp {work}/lib.rlib $out/lib.rlib");
            tool_then_place(&bb, (&placed, &tool, &placed_after))
        } else if self.fills == Fills::AfterRelease {
            let waits = programs::waiting(RELEASED_THEN_FILLS).replace("{bb}", &bb);
            format!(
                "token=token:$({bb} od -An -N8 -tx8 /dev/urandom | {bb} tr -d ' '); : {tag}; \
                 {bb} mkdir -p $out; echo $token > $out/lib.rmeta; echo 'metadata written'; \
                 {waits}{bb} dd if=/dev/zero of=$out/fill bs=1M count=16 || exit 1; \
                 echo $token > $out/lib.rlib"
            )
        } else {
            let fills = if self.fills == Fills::BeforeRelease {
                format!("{bb} dd if=/dev/zero of=$out/fill bs=1M count=16 || exit 1; ")
            } else {
                String::new()
            };
            format!(
                "{bb} rm -f {AT}/reads; {metadata}; {fills}echo 'metadata written'; : {tag}; \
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
            self.store.busybox.clone(),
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
            work: Some(test_work()),
            env: env.clone(),
        })
    }
}

/// one unit with no pair whose program works in `work` inside its warm directory, which it names
/// as its work, doing as its [`Doing`] says.
struct Leaves {
    units: Vec<Unit>,
    tag: String,
    doing: Doing,
    store: common::Store,
}

/// what a [`Leaves`] unit's program does.
#[derive(Clone, Copy)]
enum Doing {
    /// lists what it finds in its work into its output.
    Lists,
    /// stops part way, as a stopped compiler does, with a directory and a file left in its work,
    /// and fails.
    Stops,
    /// its tool writes its work, says it finished, and the program places 16 MiB and the work in
    /// its output. told to place, it places the work alone.
    Places,
}

impl Leaves {
    fn new(store: &common::Store, tag: &str, doing: Doing) -> Self {
        Self {
            units: vec![Unit {
                name: "l".to_owned(),
                inputs: vec![],
            }],
            tag: tag.to_owned(),
            doing,
            store: store.clone(),
        }
    }
}

impl Plan for Leaves {
    fn units(&self) -> &[Unit] {
        &self.units
    }

    fn action(&self, unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
        let bb = self.store.busybox_program();
        let tag = &self.tag;
        let script = match self.doing {
            Doing::Stops => format!(
                "{bb} rm -f {AT}/reads; {bb} mkdir -p {AT}/work/left; \
                 echo partial > {AT}/work/left/x; echo partial > {AT}/work/part; : {tag}; exit 1"
            ),
            Doing::Lists => format!(
                "{bb} rm -f {AT}/reads; {bb} mkdir -p $out; \
                 {{ {bb} ls -R {AT}/work 2>/dev/null; echo listed; }} > $out/listing; : {tag}; \
                 echo finished > {AT}/reads"
            ),
            Doing::Places => {
                let placed = format!("{bb} cp {AT}/work/lib $out/lib");
                let tool = format!("echo {tag} > {AT}/work/lib");
                tool_then_place(&bb, (&placed, &tool, &placed))
            }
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
            self.store.busybox.clone(),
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
            key: Sha256::from_bytes([9; 32]),
            bound_at: PathBuf::from(BOUND_AT),
            reads: PathBuf::from("reads"),
            work: Some(test_work()),
            env: env.clone(),
        })
    }

    fn tool_ran(&self, line: &str) -> Option<shikumi_engine::ToolRun> {
        finished_tool(line)
    }
}

// a seeded unit with no pair whose tool finished, and whose placing then failed in memory for want
// of room, runs again on disk placing that tool's work from the warm directory it kept, and runs
// no tool. its line says its run again placed, and its output is what the tool wrote.
#[test]
fn a_lone_unit_whose_placing_fills_memory_places_on_disk() {
    shikumi_testing::passes_with_memory(
        "a_lone_unit_whose_placing_fills_memory_places_on_disk_inside",
        8 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_lone_unit_whose_placing_fills_memory_places_on_disk"]
fn a_lone_unit_whose_placing_fills_memory_places_on_disk_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        world
            .built(&engine, Leaves::new(&world.store, "one", Doing::Places))
            .await;
        let in_memory = engine_in_memory(&world, sessions.clone()).await;
        let trace = Arc::new(Trace::start());
        let built = in_memory
            .build(
                Arc::new(Leaves::new(&world.store, "two", Doing::Places)),
                &trace,
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        assert!(
            built.filled,
            "the unit's placing didn't fill the memory filesystem"
        );
        assert!(
            matches!(
                built.units[0].outcome,
                Outcome::Ran {
                    run: Run::OwnedSandbox { seeded: true, .. },
                    ..
                }
            ),
            "the unit's run wasn't seeded: {:?}",
            built.units[0].outcome
        );
        let lines = trace.finish().unwrap();
        let line = lines
            .units
            .iter()
            .find(|line| line.unit.as_str() == "l")
            .unwrap();
        assert_eq!(
            (line.ran_out, line.again),
            (
                Some(shikumi_trace::RanOut::NoSpace),
                Some(shikumi_trace::Again::Placed)
            ),
            "the unit's run again"
        );
        let output = String::from_utf8_lossy(&world.nar(&built.units[0].output).await).into_owned();
        assert!(
            output.contains("two"),
            "the output isn't the tool's work: {output:?}"
        );
    });
}

// a run stopped part way leaves what it was writing in its warm directory's work, a directory
// among it, and a failed run gives its session back to the worktree. the next run seeded from
// that session finds its work empty. nothing the stopped run left reaches its output.
#[test]
fn what_a_stopped_run_left_in_its_work_is_gone_before_a_run_seeded_from_it() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        world
            .built(&engine, Leaves::new(&world.store, "one", Doing::Lists))
            .await;
        assert!(
            engine
                .build(
                    Arc::new(Leaves::new(&world.store, "two", Doing::Stops)),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start()
                )
                .await
                .is_err(),
            "the stopped run's build didn't fail"
        );
        let (listing, built) = world
            .built(&engine, Leaves::new(&world.store, "three", Doing::Lists))
            .await;
        assert_eq!(
            built.seeds.of(Seed::Own),
            1,
            "the run after the stopped one wasn't seeded from its session"
        );
        assert!(
            !listing.contains("left") && !listing.contains("part"),
            "what the stopped run left reached the next run: {listing:?}"
        );
    });
}

/// an engine whose runs work in the namespace's memory filesystem, with a directory on disk
/// beside it for a run that fills it to go on in, and the worktree's `sessions`.
async fn engine_in_memory(
    world: &World,
    sessions: shikumi_engine::Sessions,
) -> Engine<MemoryStore> {
    let memory = Path::new(shikumi_testing::MEMORY).join("work");
    let disk = tempfile::tempdir_in(world.directory.path()).unwrap().keep();
    memory::engine_in_memory(
        (&world.store, &world.database),
        (&memory, &disk, world.directory.path()),
        (Some(sessions), None),
    )
    .await
}

// a pair whose one process failed in memory for want of room before its release runs again on disk
// as one process. the metadata unit takes its output from the rerun's release, so what a dependent
// compiles against and what a link reads come from one compile. a metadata unit run as its own
// process would write `alone`.
#[test]
fn a_pair_that_fills_memory_runs_again_on_disk_as_one_process() {
    shikumi_testing::passes_with_memory(
        "a_pair_that_fills_memory_runs_again_on_disk_as_one_process_inside",
        8 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_pair_that_fills_memory_runs_again_on_disk_as_one_process"]
fn a_pair_that_fills_memory_runs_again_on_disk_as_one_process_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        world.built(&engine, Paired::new(&world.store, "one")).await;
        let in_memory = engine_in_memory(&world, sessions.clone()).await;
        let (metadata, built) = world
            .built(
                &in_memory,
                Paired::new(&world.store, "two").filling(Fills::BeforeRelease),
            )
            .await;
        assert!(
            built.filled,
            "the pair's process didn't fill the memory filesystem"
        );
        assert!(
            !metadata.contains("alone"),
            "the metadata unit ran as its own process rather than taking its pair's release"
        );
        for unit in [0, 1] {
            assert!(
                matches!(
                    built.units[unit].outcome,
                    Outcome::Ran {
                        run: Run::OwnedSandbox { fused: true, .. },
                        ..
                    }
                ),
                "unit {unit} didn't run in its pair's one process: {:?}",
                built.units[unit].outcome
            );
        }
    });
}

// a pair whose process released its metadata, which the metadata unit took, and then failed in
// memory for want of room before its tool finished runs its tool again on disk. the metadata a
// dependent compiled against and the rlib come from two runs, so the pair isn't recorded as one
// compile and runs again at the next build. the run again releases nothing, and no run's release
// line reaches what the codegen unit printed.
#[test]
fn a_pair_whose_run_fills_memory_after_its_release_is_not_recorded_as_one_compile() {
    shikumi_testing::passes_with_memory(
        "a_pair_whose_run_fills_memory_after_its_release_is_not_recorded_as_one_compile_inside",
        8 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_pair_whose_run_fills_memory_after_its_release_is_not_recorded_as_one_compile"]
fn a_pair_whose_run_fills_memory_after_its_release_is_not_recorded_as_one_compile_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    let released = |root: &Path| files_named(root, "lib.rmeta") >= 2;
    let (built, again) = std::thread::scope(|scope| {
        let letting = scope.spawn(|| {
            // the first run waits once the metadata unit has its release, its own output's copy
            // and the released one both in memory, then fills it. its run again on disk goes on.
            let first = shikumi_testing::within(std::time::Duration::from_secs(60), || {
                programs::program(RELEASED_THEN_FILLS).is_some()
                    && released(Path::new(shikumi_testing::MEMORY))
            });
            // each later run of the program, the run again and the next build's, is let go as
            // it starts. a next build that reuses the pair runs none.
            let mut pid = programs::program(RELEASED_THEN_FILLS);
            programs::let_go(RELEASED_THEN_FILLS);
            let mut later = 0;
            while shikumi_testing::within(std::time::Duration::from_secs(60), || {
                programs::program(RELEASED_THEN_FILLS).is_some_and(|now| Some(now) != pid)
            }) {
                pid = programs::program(RELEASED_THEN_FILLS);
                programs::let_go(RELEASED_THEN_FILLS);
                later += 1;
                if later == 2 {
                    break;
                }
            }
            (first, later)
        });
        let (built, again) = runtime().block_on(async {
            let sessions = world.sessions("a");
            let engine = world.engine(Some(sessions.clone())).await;
            world.built(&engine, Paired::new(&world.store, "one")).await;
            let in_memory = engine_in_memory(&world, sessions.clone()).await;
            let two = || Paired::new(&world.store, "two").filling(Fills::AfterRelease);
            let (_, built) = world.built(&in_memory, two()).await;
            let (_, again) = world.built(&engine, two()).await;
            (built, again)
        });
        let (first, later) = letting.join().unwrap();
        assert!(
            first && later >= 1,
            "the pair's first run never held after its release, or never ran again"
        );
        (built, again)
    });
    assert!(built.filled, "the pair's run didn't fill memory");
    let token = |nar: &str| {
        let at = nar.find("token:")?;
        Some(nar[at..].split_whitespace().next()?.to_owned())
    };
    let (metadata, codegen) = runtime().block_on(async {
        (
            String::from_utf8_lossy(&world.nar(&built.units[0].output).await).into_owned(),
            String::from_utf8_lossy(&world.nar(&built.units[1].output).await).into_owned(),
        )
    });
    assert_ne!(
        token(&metadata),
        token(&codegen),
        "the metadata and the rlib come from one run, so the test didn't make two"
    );
    assert!(
        !matches!(
            built.units[1].outcome,
            Outcome::Ran {
                run: Run::OwnedSandbox { fused: true, .. },
                ..
            }
        ),
        "the codegen unit says its pair ran as one process: {:?}",
        built.units[1].outcome
    );
    assert!(
        again
            .units
            .iter()
            .all(|unit| unit.outcome != Outcome::Reused),
        "the pair built by two runs was reused whole, as one compile"
    );
    assert!(
        built
            .printed
            .iter()
            .all(|(_, printed)| !printed.contains("metadata written")),
        "a release line reached what the units printed: {:?}",
        built.printed
    );
}

/// how many files named `name` are under `root`, a directory a build is writing.
fn files_named(root: &Path, name: &str) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => files_named(&entry.path(), name),
            Ok(_) => usize::from(entry.file_name() == name),
            Err(_) => 0,
        })
        .sum()
}

// a pair whose process released its metadata, which the metadata unit took, and whose tool then
// finished, but whose placing failed in memory for want of room, runs again on disk placing what
// that tool finished, from the warm directory the failed run kept. the rlib a link reads and the
// metadata a dependent compiled against come from one run of the tool, as the token each holds
// says. a run again that ran the tool again would write a new token into the rlib.
#[test]
fn a_pair_whose_placing_fills_memory_after_its_release_places_on_disk() {
    shikumi_testing::passes_with_memory(
        "a_pair_whose_placing_fills_memory_after_its_release_places_on_disk_inside",
        8 << 20,
    );
}

#[test]
#[ignore = "run in a namespace of its own by a_pair_whose_placing_fills_memory_after_its_release_places_on_disk"]
fn a_pair_whose_placing_fills_memory_after_its_release_places_on_disk_inside() {
    shikumi_testing::in_memory_of_its_own();
    let world = World::new();
    runtime().block_on(async {
        let sessions = world.sessions("a");
        let engine = world.engine(Some(sessions.clone())).await;
        world.built(&engine, Paired::new(&world.store, "one")).await;
        let in_memory = engine_in_memory(&world, sessions.clone()).await;
        let (metadata, built) = world
            .built(
                &in_memory,
                Paired::new(&world.store, "two").filling(Fills::Placing),
            )
            .await;
        assert!(
            built.filled,
            "the pair's placing didn't fill the memory filesystem"
        );
        let codegen =
            String::from_utf8_lossy(&world.nar(&built.units[1].output).await).into_owned();
        let token = |nar: &str| {
            let at = nar.find("token:")?;
            Some(nar[at..].split_whitespace().next()?.to_owned())
        };
        assert!(
            token(&metadata).is_some(),
            "the metadata holds no token: {metadata:?}"
        );
        assert_eq!(
            token(&metadata),
            token(&codegen),
            "the pair's metadata and rlib come from two runs of its tool"
        );
    });
}

// a unit that fails stops the units beside it mid-run, and each of those had taken its
// worktree's session. they all go back, so the next build seeds every unit from its own.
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
        assert_eq!(again.seeds.of(Seed::Own), 2);
    });
}

// while any of a build's compilers runs, Shikumi writes nothing of its own beside it. with one
// unit held open and the others run, none of their outputs is in the store, and no session is
// kept in its slot.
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
            // the other two units take a few milliseconds each. this is their whole run, many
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
                world.kept(&sessions, key),
                None,
                "a session was kept while a unit ran"
            );
        }
    });
    shikumi_testing::assert_all_gone(&marker);
}

// a run's warm work waits for the build's last unit to end, and its trace says so. each warm step
// of the quick units that starts once the failing unit, the last to end, has ended names its wait
// as a queue for the build's quiet, granted no earlier than that unit's end.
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
        let spans = &finished.spans;
        let of = |span: &shikumi_trace::Span, name: &str| {
            span.unit().is_some_and(|unit| unit.as_str() == name)
        };
        let last_end = spans
            .iter()
            .filter(|span| of(span, "many-2"))
            .map(|span| span.end_ns())
            .max()
            .expect("the failing unit recorded no step");
        let warm: Vec<usize> = spans
            .iter()
            .enumerate()
            .filter(|(_, span)| of(span, "many-1") || of(span, "many-3"))
            .filter(|(_, span)| span.step() == shikumi_trace::Step::IncrementalState)
            .filter(|(_, span)| span.start_ns() >= last_end)
            .map(|(at, _)| at)
            .collect();
        let unnamed: Vec<&shikumi_trace::Span> = warm
            .iter()
            .map(|&at| &spans[at])
            .filter(|span| {
                !span.released().iter().any(|release| {
                    matches!(
                        *release,
                        shikumi_trace::Release::Queued {
                            resource: shikumi_trace::Resource::Quiet,
                            granted_ns,
                            ..
                        } if granted_ns >= last_end
                    )
                })
            })
            .collect();
        assert!(
            !warm.is_empty() && unnamed.is_empty(),
            "of the warm steps after the last unit ended at {last_end} ns, {warm:?}, these don't \
             name it: {unnamed:?}"
        );
    });
}

// a failed build's steps that wait for its quiet asked for it as its units started, once the run
// was set up, and they name that setup, so no time before the units started is left unnamed
// between their data and their ask, however long setting up took and whatever else they wait
// for.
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

/// whether every one of `keys` was given back in `sessions` within five seconds, waited for on the
/// runtime, which drops a dropped build's cancelled units as it runs. each key's lock is taken and
/// let go at once, as a run giving back holds it until its slot is back.
async fn given_back(sessions: &shikumi_engine::Sessions, keys: &[Sha256]) -> bool {
    for _ in 0..500 {
        if keys.iter().all(|key| {
            shikumi_state::lock::try_take(&sessions.key_lock(key))
                .unwrap()
                .is_some()
        }) {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    false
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
        let keys = [1u8, 2].map(|key| Sha256::from_bytes([key; 32]));
        // dropped once its units hold both keys, as the kernel's lock table shows them.
        let both_held = async {
            while !keys
                .iter()
                .all(|key| locks::state(&sessions.key_lock(key)).held)
            {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            _ = building => panic!("the slow build finished"),
            () = both_held => {}
        }
        // a dropped build gives back on the blocking pool, as it goes.
        assert!(
            given_back(&sessions, &keys).await,
            "a dropped build didn't give its units' sessions back"
        );
        let (_, again) = world
            .built(&engine, Many::new(&world.store, &[1, 2], "third"))
            .await;
        assert_eq!(seeds_of(&world, &again).await, ["first", "first"]);
    });
}

// a build that hands its runs' keeps to its owner, an owner killed before it keeps them, or whose
// sessions went with the machine's memory, leaves each slot as a killed run's keep does. the next
// build seeds no run from a session its keep never recorded, starting it from nothing instead, and
// keeps what that run leaves, so the build after seeds from it.
#[test]
fn a_handed_keep_its_owner_never_made_costs_a_seed_never_an_unchecked_session() {
    for lost in [false, true] {
        let world = World::new();
        runtime().block_on(async {
            let sessions = world.sessions("a");
            let engine = world.engine(Some(sessions.clone())).await;
            let rooting = rooting(
                Generations::for_worktree(
                    &world.directory.path().join("a"),
                    NonZeroUsize::new(2).unwrap(),
                ),
                true,
            );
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
            // the owner dies holding them. their locks go, and no keep is made.
            drop(keeps);
            drop(first);
            if lost {
                shikumi_tree::remove_tree(&sessions.dir).unwrap();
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

// a build that fails still finishes what its finished units left warm before it returns. a
// publish under way when the failure comes is recorded by the time the error is.
#[test]
fn a_failed_build_returns_once_its_warm_work_is_done() {
    let world = World::new();
    let sessions = world.sessions("a");
    runtime().block_on(async {
        let engine = world.engine(Some(sessions.clone())).await;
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
            world.kept(&sessions, 1).is_some(),
            "the failed build returned before its keep was recorded"
        );
    });
}

// a worktree that builds a large selection and a small one in turn keeps the large one's
// sessions through the small builds. the bound doesn't come from any one build's size.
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
            large.seeds.of(Seed::Own),
            5,
            "a small selection's build evicted a large selection's sessions"
        );
    });
}

// the no-op straight after a build with warm state roots what that build rooted. its guards
// hold, so it asks the store nothing, and one sent to the store by a guard writes no new
// generation.
#[test]
fn a_no_op_after_a_build_roots_what_that_build_rooted() {
    let world = World::new();
    runtime().block_on(async {
        let engine = world.engine(Some(world.sessions("a"))).await;
        let generations = Generations::for_worktree(
            &world.directory.path().join("a"),
            NonZeroUsize::new(2).unwrap(),
        );
        let rooting = |cached| Rooting {
            cached,
            ..rooting(generations.clone(), false)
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
            "the no-op after a build wasn't guarded"
        );
        assert_eq!(asked(), before, "a guarded no-op asked the store");
        assert_eq!(noop.rooted_by.written(), generation.as_ref());
        drop(noop);
        let through = build(false).await;
        assert_eq!(through.asked, Asked::Store(Some(Guard::Plan)));
        assert_eq!(
            through.rooted_by.written(),
            generation.as_ref(),
            "a no-op through the store wrote a new generation"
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

// every session a build's run leaves is recorded as it's kept, by the build or by the owner it
// hands the keep to, whatever runs after. with a build of the user's running, or another owner's
// upkeep holding its lane, as the owner keeps, a build in another worktree seeds from the newest
// session kept, never an older one, and its trace reads back.
#[test]
fn every_kept_session_is_a_new_worktree_s_seed_whatever_runs_after_its_keep() {
    for holder in ["a build", "another owner"] {
        let world = World::new();
        runtime().block_on(async {
            let generations = Generations::for_worktree(
                &world.directory.path().join("a"),
                NonZeroUsize::new(2).unwrap(),
            );
            let rooting = |owner: Option<PathBuf>| rooting(generations.clone(), owner.is_some());
            let engine = world.engine(Some(world.sessions("a"))).await;
            world
                .build(&engine, Warmed::new(&world.store, "first", 1, true))
                .await;
            let mut second = engine
                .build_rooted(
                    Arc::new(Warmed::new(&world.store, "second", 1, true)),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                    &rooting(Some(world.directory.path().join("pending"))),
                )
                .await
                .unwrap();
            let keeps = handed_keeps(&mut second);
            assert_eq!(
                keeps.len(),
                1,
                "the build handed its owner no keep, so the test can't fail"
            );
            drop(second);
            let locks = shikumi_state::locks::Locks::at(&world.directory.path().join("locks"));
            let building = (holder == "a build").then(|| locks.building().unwrap());
            let upkeeping = (holder == "another owner").then(|| {
                locks
                    .upkeep()
                    .unwrap()
                    .expect("nothing else holds the test's upkeep lock")
            });
            let mut owner = world.owner(&generations).await;
            let kept = owner.keep_runs(keeps, &Trace::start()).await;
            assert_eq!(kept.warnings, Vec::<String>::new(), "{holder}");
            drop(
                owner
                    .run(&Trace::start(), &mut shikumi_trace::Chain::start())
                    .await
                    .unwrap(),
            );
            let other = world.engine(Some(world.sessions("b"))).await;
            let trace = Arc::new(Trace::start());
            let third = other
                .build_rooted(
                    Arc::new(Warmed::new(&world.store, "third", 1, true)),
                    &trace,
                    shikumi_trace::Chain::start(),
                    &rooting(None),
                )
                .await
                .unwrap();
            drop((building, upkeeping));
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
            let text =
                String::from_utf8_lossy(&world.nar(&third.units[0].output).await).into_owned();
            assert_eq!(
                seeded_with(&text),
                "second",
                "{holder}: a new worktree didn't seed from the newest session kept"
            );
        });
    }
}

// whether a session suits a run is a pass over everything its compile read, which grows with the
// crate, so no poll of a unit's task makes it. here it takes 100 ms, and the build that seeds from
// the session its build before kept spends it inside its seed, on a thread that isn't one of the
// runtime's workers.
#[test]
fn checking_a_session_against_its_run_holds_no_worker() {
    let world = World::new();
    let slow = std::time::Duration::from_millis(100);
    // a worker's park hook runs on that worker alone, so every worker that ever parks is here.
    let workers: Arc<std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>> =
        Arc::default();
    let parking = Arc::clone(&workers);
    let runtime = shikumi_parallel::runtime(NonZeroUsize::new(4).unwrap(), move |builder| {
        shikumi_trace::watch_wakes_then(
            builder,
            move || {
                parking.lock().unwrap().insert(std::thread::current().id());
            },
            || {},
        )
    })
    .unwrap();
    let checked = Warmed {
        slow_suits: Some(slow),
        ..Warmed::new(&world.store, "second", 1, true)
    };
    let suited_on = Arc::clone(&checked.suited_on);
    // the build runs as a task on the runtime's workers, where its trace's guard is made. the
    // guard makes the trace the one every worker's poll hooks record into.
    let built = runtime.spawn(async move {
        let engine = world.engine(Some(world.sessions("a"))).await;
        engine
            .build(
                Arc::new(Warmed::new(&world.store, "first", 1, true)),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .unwrap();
        let trace = Arc::new(Trace::start());
        let waking = trace.waking();
        engine
            .build(Arc::new(checked), &trace, shikumi_trace::Chain::start())
            .await
            .unwrap();
        drop(engine);
        drop(world);
        (trace, waking)
    });
    let (trace, waking) = runtime.block_on(built).unwrap();
    waking.settle();
    let finished = Arc::try_unwrap(trace).unwrap().finish().unwrap();
    let seeded = finished
        .spans
        .iter()
        .filter(|span| {
            span.step() == shikumi_trace::Step::IncrementalState && span.unit().is_some()
        })
        .map(|span| span.end_ns() - span.start_ns())
        .max()
        .unwrap_or(0);
    assert!(
        u128::from(seeded) >= slow.as_nanos(),
        "the second build's seed took {seeded} ns, so it never checked the session it seeded from"
    );
    let suited_on = suited_on.lock().unwrap().clone();
    let workers = workers.lock().unwrap().clone();
    assert!(
        !suited_on.is_empty() && suited_on.iter().all(|thread| !workers.contains(thread)),
        "checking a session ran on {suited_on:?}, among the runtime's workers {workers:?}"
    );
}
