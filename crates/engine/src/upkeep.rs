//! the user's upkeep, an owner's last work: the memory root and Shikumi's cache kept, what serves
//! nothing removed, the cache's front-tier copies landed in its disk tier, and the cache's least
//! recently used outputs let go; or the removal alone for a caller that deletes worktrees no
//! owner follows. what of it holds the user's build lock, why the rest runs only while none of
//! the user's builds does, and what's left when it stops, is in docs/architecture/memory-root.md
//! and cache.md.

use std::io;
use std::path::{Path, PathBuf};

use shikumi_state::lane::{Halt, Lane, Quiet, Stop};
use shikumi_state::memory::{Locks, Root, Upkeeping};
use shikumi_state::{CacheDir, Database};
use shikumi_trace::{Chain, Step, Trace};

/// what a test sees of an upkeep's removals, one call before each.
pub(crate) trait Watch {
    fn removing(&self, _tree: &Path) {}
}

/// what every upkeep outside a test watches with: nothing.
pub(crate) struct Unwatched;

impl Watch for Unwatched {}

/// how long the upkeep waits for a gap in the user's builds each time it needs the build lock
/// whole, before it leaves its work to a later owner: each build holds the lock for its whole run,
/// so builds that overlap leave a worker that blocks no gap at all, and an owner kept waiting
/// keeps every wait for its worktree's owners waiting too.
const GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// a part of the upkeep, in the order it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Sweep,
    Land,
    SweepCache,
    Evict,
}

impl Part {
    const ALL: [Self; 4] = [Self::Sweep, Self::Land, Self::SweepCache, Self::Evict];

    fn what(self) -> &'static str {
        match self {
            Self::Sweep => "removing what nothing uses from the memory root",
            Self::Land => "landing the cache's outputs in its disk tier",
            Self::SweepCache => "removing what nothing uses from the cache",
            Self::Evict => "letting the cache's least recently used outputs go",
        }
    }

    /// the step its span in the owner's trace is.
    fn step(self) -> Step {
        match self {
            Self::Sweep => Step::MemorySweep,
            Self::Land => Step::Landing,
            Self::SweepCache => Step::CacheSweep,
            Self::Evict => Step::Eviction,
        }
    }
}

/// the cache an owner's upkeep lands, sweeps and evicts from: its directory, the database its
/// index is in, the front tier's directories, each build's handed copies in one of its own, and
/// what [`crate::cache::plan_eviction`] chose to let go.
#[derive(Debug, Clone, Copy)]
pub struct Caching<'a> {
    pub dir: &'a CacheDir,
    pub database: &'a Database,
    pub handed: &'a [PathBuf],
    pub evicting: &'a [crate::cache::Evicting],
}

/// what an owner's upkeep came to: what went wrong or was left for a later owner, which costs
/// memory or speed and fails nothing, the NAR bytes of the outputs it landed, and what it evicted.
#[derive(Debug, Default)]
pub struct Upkept {
    pub warnings: Vec<String>,
    pub landed_bytes: u64,
    pub evicted: crate::cache::Evicted,
}

/// what an upkeep came to: the parts that failed, each with why, and the part it stopped at for
/// a later owner, if it did.
#[derive(Debug, Default)]
struct Kept {
    failed: Vec<String>,
    stopped: Option<(Part, Stop)>,
    landed_bytes: u64,
    evicted: crate::cache::Evicted,
}

impl Kept {
    /// a line for each part that failed, and one for where it stopped.
    fn lines(self) -> Vec<String> {
        let mut lines = self.failed;
        if let Some((part, stop)) = self.stopped {
            let why = match stop {
                Stop::Shared => "a build of the user's is running",
                Stop::NoGap => "the user's builds left no gap to take the build lock in",
            };
            lines.push(format!(
                "{}: {why}; a later owner does the rest",
                part.what()
            ));
        }
        lines
    }
}

/// keeps the user's memory root `root`, and lands and sweeps `caching`'s cache, for an owner,
/// each part a span of `trace`'s. it blocks for [`GAP`] at most each time it needs the build lock
/// whole. an upkeep another owner is running does the work instead.
pub fn upkeep(root: Option<Root>, caching: Caching<'_>, trace: &Trace) -> Upkept {
    let mut kept = keep_in(root, Whose::Owner(Some(caching)), (&Unwatched, Some(trace)));
    let (landed_bytes, evicted) = (kept.landed_bytes, std::mem::take(&mut kept.evicted));
    Upkept {
        warnings: kept.lines(),
        landed_bytes,
        evicted,
    }
}

/// keeps the user's memory root alone, as [`upkeep`] does without a cache, for an owner that only
/// removes what builds set aside, each part a span of `trace`'s where it writes one.
pub fn upkeep_memory(root: Option<Root>, trace: Option<&Trace>) -> Vec<String> {
    keep_in(root, Whose::Owner(None), (&Unwatched, trace)).lines()
}

/// removes from the user's memory root what serves nothing, as an owner's upkeep starts by
/// doing, and returns what went wrong or was left: for whoever deleted worktrees or state
/// directories and won't leave their memory to the next owner, such as a measured job's end.
pub fn sweep_memory(root: Option<Root>) -> Vec<String> {
    keep_in(root, Whose::Sweep, (&Unwatched, None)).lines()
}

/// whose upkeep it is: an owner's, which keeps the whole root, or a sweep alone.
#[derive(Debug, Clone, Copy)]
enum Whose<'a> {
    /// an owner's, with the cache it keeps, if it keeps one.
    Owner(Option<Caching<'a>>),
    Sweep,
}

/// [`upkeep`] or [`sweep_memory`] in the user's memory root, if there is one, given, its removals
/// seen by `watch` and each part it ran a span of `trace`'s where there is one. with no root, it
/// lands, evicts and sweeps the cache alone, under the user's build lock and upkeep lock in the
/// cache, as [`shikumi_state::memory::Locks`] places them.
fn keep_in(
    root: Option<Root>,
    whose: Whose<'_>,
    (watch, trace): (&dyn Watch, Option<&Trace>),
) -> Kept {
    let mut kept = Kept::default();
    let caching = match whose {
        Whose::Owner(caching) => caching,
        Whose::Sweep => None,
    };
    let locks = match (&root, caching) {
        (Some(root), _) => Locks::Root(root),
        (None, Some(caching)) => Locks::Cache(caching.dir),
        (None, None) => return kept,
    };
    let held = match locks.upkeep() {
        Ok(Some(held)) => held,
        Ok(None) => return kept,
        Err(error) => {
            kept.failed
                .push(format!("taking the user's upkeep lock: {error}"));
            return kept;
        }
    };
    let lane = Lane::new(locks.building_turns());
    let quiet = match lane.quiet() {
        Ok(quiet) => quiet,
        Err(error) => {
            kept.failed
                .push(format!("opening the user's build lock: {error}"));
            return kept;
        }
    };
    let upkeep = Upkeep {
        root: root.as_ref(),
        held: &held,
        lane: &lane,
        quiet: &quiet,
        watch,
    };
    let mut chain = Chain::start();
    for part in Part::ALL {
        let start = trace.map(Trace::now);
        let ran = upkeep.run(part, whose, (&mut kept.landed_bytes, &mut kept.evicted));
        if let (Some(trace), Some(start)) = (trace, start) {
            trace.step(&mut chain, part.step(), None, start, trace.now());
        }
        match ran {
            Ok(()) => {}
            Err(Halt::Stopped(stop)) => {
                kept.stopped = Some((part, stop));
                break;
            }
            Err(Halt::Failed(error)) => kept.failed.push(format!("{}: {error}", part.what())),
        }
    }
    kept
}

/// one upkeep, under the user's upkeep lock it holds.
struct Upkeep<'a> {
    /// none where there's no memory root, which leaves it only the cache's work.
    root: Option<&'a Root>,
    held: &'a Upkeeping,
    lane: &'a Lane,
    /// the user's build lock, looked at before each step that doesn't hold it.
    quiet: &'a Quiet,
    watch: &'a dyn Watch,
}

impl Upkeep<'_> {
    /// runs `part` for `whose` upkeep: a sweep alone keeps no cache. what a landing landed is
    /// added to `landed`, and what eviction let go to `evicted`.
    fn run(
        &self,
        part: Part,
        whose: Whose<'_>,
        (landed, evicted): (&mut u64, &mut crate::cache::Evicted),
    ) -> Result<(), Halt> {
        match (part, whose) {
            (Part::Sweep, _) => self.sweep(),
            (Part::Land, Whose::Owner(Some(caching))) => self.land(caching, landed),
            (Part::SweepCache, Whose::Owner(Some(caching))) => self.sweep_cache(caching),
            (Part::Evict, Whose::Owner(Some(caching))) => self.evict(caching, evicted),
            (Part::Land | Part::SweepCache | Part::Evict, Whose::Owner(None) | Whose::Sweep) => {
                Ok(())
            }
        }
    }

    /// lands each output the cache holds in its front tier in its disk tier, a batch a step, as
    /// [`crate::cache::land`] does, and removes each front-tier copy it landed; one a live build's
    /// lease names stays in the front tier for a later upkeep. a disk tier that's full leaves the
    /// rest in the front tier, said by name. what it landed is added to `landed`.
    fn land(&self, caching: Caching<'_>, landed: &mut u64) -> Result<(), Halt> {
        let rows = self.quiet.step(|| {
            caching
                .database
                .read(|read| read.cached_in_front())
                .map_err(io::Error::other)
        })?;
        // a batch per step, one copy for each of the pool's threads, so a build that starts
        // waits for no more than one batch's copies.
        for batch in rows.chunks(shikumi_parallel::threads()) {
            let paths: Vec<shikumi_derivation::StorePath> =
                batch.iter().map(|row| row.path.clone()).collect();
            let landings = self.quiet.step(|| {
                crate::cache::land(caching.dir, caching.database, &paths).map_err(io::Error::other)
            })?;
            for (row, landing) in batch.iter().zip(landings.each) {
                match landing {
                    crate::cache::Landing::Landed { front, .. } => {
                        *landed = landed.saturating_add(row.bytes);
                        self.remove(&front)?;
                    }
                    crate::cache::Landing::Full(at) => {
                        return Err(Halt::Failed(io::Error::other(format!(
                            "the filesystem holding {} has no room, so what's left stays in the front tier",
                            at.display()
                        ))));
                    }
                    crate::cache::Landing::Changed | crate::cache::Landing::Nothing => {}
                }
            }
        }
        Ok(())
    }

    /// lets each path `caching` chose go, one a step, as [`crate::cache::evict_one`] does, only
    /// while none of the user's builds runs; a path a live build leases stays for a later owner.
    /// what went is added to `evicted`.
    fn evict(&self, caching: Caching<'_>, evicted: &mut crate::cache::Evicted) -> Result<(), Halt> {
        for evicting in caching.evicting {
            let gone = self.quiet.step(|| {
                crate::cache::evict_one(caching.dir, caching.database, evicting)
                    .map_err(io::Error::other)
            })?;
            if gone {
                let path = evicting.copy.path.clone();
                if evicting.to_store {
                    evicted.to_store.push(path);
                } else {
                    evicted.forgotten.push(path);
                }
            }
        }
        Ok(())
    }

    /// removes from the cache what no row needs, as [`crate::cache::sweep`] does, and each
    /// build's directory in the front tier that holds no copy a row names.
    fn sweep_cache(&self, caching: Caching<'_>) -> Result<(), Halt> {
        self.quiet.step(|| {
            crate::cache::sweep(caching.dir, caching.database).map_err(io::Error::other)
        })?;
        let unnamed = self.quiet.step(|| {
            crate::cache::unnamed_builds((caching.dir, caching.handed), caching.database)
                .map_err(io::Error::other)
        })?;
        for build in unnamed {
            self.remove(&build)?;
        }
        Ok(())
    }

    /// runs `work` with the user's build lock held whole, if the user's builds leave a gap within
    /// [`GAP`].
    fn in_gap<R>(&self, work: impl FnOnce() -> io::Result<R>) -> Result<R, Halt> {
        self.lane.chunk_within(GAP, work)
    }

    /// removes the tree at `tree`, which no build can reach. what a stop leaves goes with a later
    /// sweep.
    fn remove(&self, tree: &Path) -> Result<(), Halt> {
        self.quiet.remove(tree, || self.watch.removing(tree))
    }

    /// takes what serves nothing out of use with the build lock held and removes it; then removes
    /// each ended engine's directory from the engine directories the root still serves, which a
    /// build that died left.
    fn sweep(&self) -> Result<(), Halt> {
        let Some(root) = self.root else {
            return Ok(());
        };
        let going = self.in_gap(|| root.orphans(self.held))?;
        for tree in &going {
            self.remove(tree)?;
        }
        let engines = self.quiet.step(|| root.engines(self.held))?;
        for engine in engines {
            // an ended engine's lock is held while its directory goes, so nothing claims its name;
            // a stop part way leaves the lock file, and a later sweep finds it ended again.
            let ended = crate::workdir::ended(&engine.join(crate::workdir::layout::ENGINES), None);
            for one in ended {
                self.remove(&one.dir)?;
                one.gone();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shikumi_state::StateDir;
    use shikumi_state::memory::{GOING, Work, place};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    /// how long a step of the upkeep the test waits for may take before the test fails naming it.
    const WAIT: Duration = Duration::from_secs(60);

    /// the size of the memory filesystem the namespace tests mount: the reserve's 2 GiB has to be
    /// free for a build to work in memory, and a size only caps what's written, so it costs no
    /// memory.
    const MEMORY: u64 = 4 << 30;

    /// a root in the namespace's memory filesystem holding the run directories of a state
    /// directory that's gone since, its engine directory a tree of `files` files: what the
    /// sweep takes out and removes.
    fn gone_state(files: usize) -> (tempfile::TempDir, Root) {
        let directory = tempfile::tempdir().unwrap();
        let root = Root::find().expect("the namespace mounts a memory filesystem");
        let state = StateDir::new(directory.path().join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let placed = place((Some(&root), root.building().unwrap()), &state, |_| {}).unwrap();
        let Work::InMemory { memory, .. } = &placed.work else {
            panic!(
                "a build didn't work in memory: the machine needs {} MiB available",
                shikumi_state::memory::RESERVE >> 20
            );
        };
        let run = memory.engine.join("run");
        std::fs::create_dir_all(&run).unwrap();
        for n in 0..files {
            std::fs::write(run.join(format!("f{n}")), [n as u8; 1024]).unwrap();
        }
        drop(placed);
        shikumi_tree::remove_tree(state.root()).unwrap();
        (directory, root)
    }

    /// how many directories under `root` a sweep took out and hasn't removed.
    fn going(root: &Root) -> usize {
        std::fs::read_dir(root.dir())
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(GOING)
            })
            .count()
    }

    // a removal step that stalls, as a removal can for as long as the filesystem takes, doesn't
    // hold a build that starts meanwhile: the step holds until the test lets it go, which it does
    // only once the build has the build lock. the removal then stops for the build, which holds
    // on until the upkeep returns.
    #[test]
    fn a_stalled_removal_step_doesn_t_hold_a_starting_build() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_stalled_removal_step_doesn_t_hold_a_starting_build_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_stalled_removal_step_doesn_t_hold_a_starting_build"]
    fn a_stalled_removal_step_doesn_t_hold_a_starting_build_inside() {
        shikumi_testing::in_memory_of_its_own();
        use std::sync::atomic::AtomicBool;
        #[derive(Debug, Default)]
        struct Stalls {
            stalling: AtomicBool,
            released: AtomicBool,
        }
        impl Watch for Stalls {
            fn removing(&self, _tree: &Path) {
                if !self.stalling.swap(true, Ordering::SeqCst) {
                    let released = || self.released.load(Ordering::SeqCst);
                    assert!(
                        shikumi_testing::within(WAIT, released),
                        "the test never let the stalled removal step go"
                    );
                }
            }
        }
        let stalls = Stalls::default();
        let got_in = AtomicBool::new(false);
        let (_directory, root) = gone_state(3);
        std::thread::scope(|scope| {
            let running =
                scope.spawn(|| keep_in(Some(root.clone()), Whose::Owner(None), (&stalls, None)));
            assert!(
                shikumi_testing::within(WAIT, || stalls.stalling.load(Ordering::SeqCst)),
                "the removal never reached a tree"
            );
            let building = scope.spawn(|| {
                let building = root.building().unwrap();
                got_in.store(true, Ordering::SeqCst);
                building
            });
            let in_time = shikumi_testing::within(WAIT, || got_in.load(Ordering::SeqCst));
            stalls.released.store(true, Ordering::SeqCst);
            let build = building.join().unwrap();
            let kept = running.join().unwrap();
            drop(build);
            assert!(
                in_time,
                "a starting build waited for a stalled removal step to end"
            );
            assert_eq!(kept.stopped, Some((Part::Sweep, Stop::Shared)), "{kept:?}");
        });
    }

    // an upkeep doesn't block behind builds that hold the build lock back to back, which leave a
    // blocking upkeep no gap: with a build holding it throughout, the upkeep returns, saying it
    // found no gap, and takes nothing out of use.
    #[test]
    fn an_upkeep_returns_while_a_build_holds_on_throughout() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::an_upkeep_returns_while_a_build_holds_on_throughout_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by an_upkeep_returns_while_a_build_holds_on_throughout"]
    fn an_upkeep_returns_while_a_build_holds_on_throughout_inside() {
        shikumi_testing::in_memory_of_its_own();
        let (_directory, root) = gone_state(3);
        let building = root.building().unwrap();
        std::thread::scope(|scope| {
            let running =
                scope.spawn(|| keep_in(Some(root.clone()), Whose::Owner(None), (&Unwatched, None)));
            let returned = shikumi_testing::within(WAIT, || running.is_finished());
            // let a blocked upkeep go, so the test ends either way.
            drop(building);
            let kept = running.join().unwrap();
            assert!(returned, "the upkeep blocked behind a build that held on");
            assert_eq!(kept.stopped, Some((Part::Sweep, Stop::NoGap)), "{kept:?}");
        });
        assert_eq!(
            going(&root),
            0,
            "the upkeep took a directory out without the lock"
        );
    }

    /// a build of the user's that starts during the upkeep's first removal step, and holds on
    /// until the test lets it go, with every removal step counted from the one it started during.
    #[derive(Debug)]
    struct StartsABuild {
        root: Root,
        build: std::sync::Mutex<Option<shikumi_state::memory::Building>>,
        beside_build: AtomicU64,
    }

    impl StartsABuild {
        fn new() -> Self {
            Self {
                root: Root::find().unwrap(),
                build: std::sync::Mutex::new(None),
                beside_build: AtomicU64::new(0),
            }
        }

        /// the steps counted, the build let go.
        fn end(&self) -> u64 {
            drop(self.build.lock().unwrap().take());
            self.beside_build.load(Ordering::SeqCst)
        }
    }

    impl Watch for StartsABuild {
        fn removing(&self, _tree: &Path) {
            let mut build = self.build.lock().unwrap();
            if build.is_none() {
                *build = Some(self.root.building().unwrap());
            }
            self.beside_build.fetch_add(1, Ordering::SeqCst);
        }
    }

    // a removal stops at the step after a build of the user's starts, so one removal step at most
    // runs beside its compilers; what's left of the trees goes with a later owner's upkeep, which
    // spans each part it ran in its trace.
    #[test]
    fn a_removal_stops_once_a_build_starts() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_removal_stops_once_a_build_starts_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_removal_stops_once_a_build_starts"]
    fn a_removal_stops_once_a_build_starts_inside() {
        shikumi_testing::in_memory_of_its_own();
        let (_directory, root) = gone_state(20);
        let starts = StartsABuild::new();
        let kept = keep_in(Some(root.clone()), Whose::Owner(None), (&starts, None));
        let left = going(&root);
        let beside_build = starts.end();
        assert!(beside_build > 0, "nothing was removed");
        assert!(
            beside_build <= 1,
            "{beside_build} removal steps ran while a build of the user's was running"
        );
        assert_eq!(
            left, 2,
            "the removal didn't stop for the build, or lost what it was removing"
        );
        assert_eq!(kept.stopped, Some((Part::Sweep, Stop::Shared)), "{kept:?}");
        assert_eq!(kept.failed, Vec::<String>::new());
        let trace = Trace::start();
        assert_eq!(
            upkeep_memory(Some(root.clone()), Some(&trace)),
            Vec::<String>::new()
        );
        assert_eq!(going(&root), 0, "a later owner didn't remove what was left");
        let steps: Vec<Step> = trace
            .finish()
            .unwrap()
            .spans
            .iter()
            .map(shikumi_trace::Span::step)
            .collect();
        let parts: Vec<Step> = Part::ALL.iter().map(|part| part.step()).collect();
        assert_eq!(steps, parts, "the upkeep's parts weren't each a span");
    }

    /// a cache in `at` with one output a build handed over: a copy in a build's directory under
    /// the front tier's `handed`, recorded there with its stats and hash, as a hand-over leaves it.
    struct Handed {
        cache: shikumi_state::CacheDir,
        database: shikumi_state::Database,
        handed: PathBuf,
        row: shikumi_state::Cached,
    }

    impl Handed {
        fn new(at: &Path) -> Self {
            let cache = shikumi_state::CacheDir::new(at.join("cache"));
            let database = shikumi_state::Database::open(&at.join("state.sqlite")).unwrap();
            let handed = at.join("handed");
            let front = handed.join("1-0").join("0");
            std::fs::create_dir_all(&front).unwrap();
            std::fs::write(front.join("lib.rlib"), "!<arch>\n").unwrap();
            let mut hashing = shikumi_derivation::Hashing::new(io::sink());
            shikumi_derivation::dump_into(&front, &mut hashing).unwrap();
            let row = shikumi_state::Cached {
                path: shikumi_derivation::StorePath::from_base_name(
                    "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-out",
                )
                .unwrap(),
                nar_hash: hashing.finish().0,
                bytes: 8,
                references: Vec::new(),
                stats: shikumi_state::CopyStats::of(&front).unwrap(),
                front: Some(front),
            };
            database
                .write({
                    let row = row.clone();
                    move |write| write.record_cached(std::slice::from_ref(&row))
                })
                .unwrap();
            Self {
                cache,
                database,
                handed,
                row,
            }
        }

        /// an owner's upkeep with no memory root.
        fn keep(&self) -> Kept {
            self.keep_evicting(&[])
        }

        /// an owner's upkeep with no memory root, letting `evicting` go.
        fn keep_evicting(&self, evicting: &[crate::cache::Evicting]) -> Kept {
            keep_in(
                None,
                Whose::Owner(Some(Caching {
                    dir: &self.cache,
                    database: &self.database,
                    handed: std::slice::from_ref(&self.handed),
                    evicting,
                })),
                (&Unwatched, None),
            )
        }

        /// what eviction with a bound of nothing chooses: every row, none of which the store
        /// holds.
        fn plan(&self) -> Vec<crate::cache::Evicting> {
            let store = shikumi_transport::MemoryStore::default();
            let (evicting, _) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(crate::cache::plan_eviction(
                    &store,
                    &self.database,
                    &self.cache,
                    Some(0),
                ))
                .unwrap();
            evicting
        }

        fn rows(&self) -> usize {
            self.database.read(|read| read.all_cached()).unwrap().len()
        }

        fn front(&self) -> Option<PathBuf> {
            self.database
                .read(|read| read.cached(std::iter::once(&self.row.path)))
                .unwrap()
                .remove(&self.row.path)
                .expect("the output keeps its row")
                .front
        }
    }

    // with no memory root an owner still lands what a build handed over in the disk tier, under
    // the user's build lock in the cache, and sweeps the build's directory from the front tier,
    // so the output ends at its stable name and nothing of it is left outside the disk tier.
    #[test]
    fn with_no_memory_root_a_handed_output_ends_in_the_disk_tier_alone() {
        let directory = tempfile::tempdir().unwrap();
        let handed = Handed::new(directory.path());
        let kept = handed.keep();
        assert!(kept.failed.is_empty(), "{:?}", kept.failed);
        assert_eq!(kept.landed_bytes, 8);
        assert_eq!(handed.front(), None, "the output wasn't landed");
        let named = handed.cache.named(&handed.row.path);
        assert_eq!(
            std::fs::read_to_string(named.join("lib.rlib")).unwrap(),
            "!<arch>\n"
        );
        let left: Vec<_> = std::fs::read_dir(&handed.handed)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert!(left.is_empty(), "the front tier kept {left:?}");
    }

    // the cache is per user, so an output nothing roots, which no registered worktree's kept
    // generations list, is evicted like any other: past a bound of nothing its row and its copy
    // go, as the owner's last work.
    #[test]
    fn an_output_nothing_roots_is_evicted_like_any_other() {
        let directory = tempfile::tempdir().unwrap();
        let handed = Handed::new(directory.path());
        handed.keep();
        let evicting = handed.plan();
        assert_eq!(evicting.len(), 1);
        let kept = handed.keep_evicting(&evicting);
        assert!(kept.failed.is_empty(), "{:?}", kept.failed);
        assert_eq!(kept.evicted.forgotten, vec![handed.row.path.clone()]);
        assert_eq!(handed.rows(), 0, "the evicted output's row stayed");
        assert!(
            !handed.cache.named(&handed.row.path).exists(),
            "the evicted output's copy stayed"
        );
    }

    // the disk tier's bound counts only what has landed there, and eviction chooses only from
    // that: a copy still in the front tier is memory's, so past a bound of nothing it stays until
    // it lands, and goes after.
    #[test]
    fn eviction_counts_and_chooses_only_what_has_landed() {
        let directory = tempfile::tempdir().unwrap();
        let handed = Handed::new(directory.path());
        assert!(
            handed.plan().is_empty(),
            "eviction chose an output still in the front tier"
        );
        let kept = handed.keep();
        assert!(kept.failed.is_empty(), "{:?}", kept.failed);
        assert_eq!(handed.front(), None, "the output wasn't landed");
        assert_eq!(handed.plan().len(), 1);
    }

    // eviction lets go only of what its plan saw: a path used again after the plan, as one
    // rebuilt or reused is, stays for a later owner to weigh again.
    #[test]
    fn an_output_used_since_the_plan_isnt_evicted() {
        let directory = tempfile::tempdir().unwrap();
        let handed = Handed::new(directory.path());
        handed.keep();
        let evicting = handed.plan();
        assert_eq!(
            evicting.len(),
            1,
            "nothing to evict, so the test can't fail"
        );
        let used = handed.row.path.clone();
        handed
            .database
            .write(move |write| write.touch_warm(std::slice::from_ref(&used), i64::MAX / 2))
            .unwrap();
        let kept = handed.keep_evicting(&evicting);
        assert!(kept.failed.is_empty(), "{:?}", kept.failed);
        assert!(
            kept.evicted.forgotten.is_empty() && kept.evicted.to_store.is_empty(),
            "an output used since the plan was evicted: {:?}",
            kept.evicted
        );
        assert_eq!(handed.rows(), 1);
    }

    // eviction runs in the upkeep's lane: while a build of the user's holds the build lock, it
    // lets nothing go, and leaves the rest to a later owner.
    #[test]
    fn with_a_build_running_eviction_lets_nothing_go() {
        let directory = tempfile::tempdir().unwrap();
        let handed = Handed::new(directory.path());
        handed.keep();
        let evicting = handed.plan();
        assert_eq!(
            evicting.len(),
            1,
            "nothing to evict, so the test can't fail"
        );
        let building = Locks::Cache(&handed.cache).building().unwrap();
        let kept = handed.keep_evicting(&evicting);
        assert!(kept.evicted.forgotten.is_empty(), "{:?}", kept.evicted);
        assert_eq!(
            handed.rows(),
            1,
            "an output was evicted beside a running build"
        );
        drop(building);
    }

    // one user's owners share one lane: an owner that finds another's upkeep lock held leaves the
    // landing to it, so two never copy at once, and the next one lands once the lock is free.
    #[test]
    fn an_owner_whose_upkeep_another_holds_copies_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let handed = Handed::new(directory.path());
        let other = Locks::Cache(&handed.cache)
            .upkeep()
            .unwrap()
            .expect("nothing else holds the test's upkeep lock");
        let kept = handed.keep();
        assert_eq!(kept.landed_bytes, 0);
        assert!(handed.front().is_some(), "an owner landed beside another");
        drop(other);
        let kept = handed.keep();
        assert_eq!(kept.landed_bytes, 8);
        assert_eq!(handed.front(), None);
    }

    // a build that dies leaves its run directories in its engine's directory in the root, beside
    // a state directory that's still there: any sweep of the root takes an ended engine's
    // directory, and leaves a running one's.
    #[test]
    fn a_dead_build_s_run_directories_go_at_the_next_sweep() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_dead_build_s_run_directories_go_at_the_next_sweep_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_dead_build_s_run_directories_go_at_the_next_sweep"]
    fn a_dead_build_s_run_directories_go_at_the_next_sweep_inside() {
        shikumi_testing::in_memory_of_its_own();
        let directory = tempfile::tempdir().unwrap();
        let meminfo = directory.path().join("meminfo");
        std::fs::write(
            &meminfo,
            "MemTotal:       33554432 kB\nMemAvailable:   16777216 kB\n",
        )
        .unwrap();
        let root = Root::find_at(
            Path::new(shikumi_testing::MEMORY),
            shikumi_state::memory::Machine::at(&meminfo),
        )
        .expect("the namespace mounts a memory filesystem");
        let state = StateDir::new(directory.path().join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let placed = place((Some(&root), root.building().unwrap()), &state, |_| {}).unwrap();
        let Work::InMemory { memory, .. } = &placed.work else {
            panic!("the build wasn't placed in memory: {:?}", placed.work);
        };
        let engine = memory.engine.clone();
        drop(placed);
        let running = crate::workdir::WorkDir::claim_in(&engine).unwrap();
        let running_dir = running.build_dir(0);
        std::fs::create_dir_all(&running_dir).unwrap();
        // an engine whose process died: its lock file is there, and nothing holds it.
        let engines = engine.join(crate::workdir::layout::ENGINES);
        let dead = engines.join("1-dead");
        std::fs::create_dir_all(dead.join("staging/0/out")).unwrap();
        std::fs::write(dead.join("staging/0/out/lib.rlib"), [0; 4096]).unwrap();
        std::fs::write(engines.join("1-dead.lock"), []).unwrap();
        assert_eq!(sweep_memory(Some(root)), Vec::<String>::new());
        assert!(
            !dead.exists(),
            "the dead build's run directories stayed in memory"
        );
        assert!(
            !engines.join("1-dead.lock").exists(),
            "the dead engine's lock stayed after its directory went"
        );
        assert!(
            running_dir.exists(),
            "the sweep took a running engine's directory"
        );
        drop(running);
    }
}
