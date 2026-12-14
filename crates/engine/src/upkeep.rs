//! the user's upkeep lane and what runs in it: an owner's snapshot publishes, as it starts, and as
//! its last work the memory root and Shikumi's cache kept: what serves nothing is removed, the
//! sessions builds left in memory are written back to their worktrees on disk, the cache's
//! front-tier copies are landed in its disk tier, and the cache's least recently used outputs are
//! let go; or the removal alone for a caller that deletes worktrees no owner follows. what of it
//! holds the user's build lock, why the rest runs only while none of the user's builds does, and
//! what's left when it stops, is in docs/architecture/memory-root.md and cache.md.

use std::io;
use std::path::{Path, PathBuf};

use shikumi_state::memory::{Live, Locks, Root, Upkeeping};
use shikumi_state::{CacheDir, Database};

use crate::slot_copy::{SlotCopy, Unwatched, Walk, Watch};
use crate::warm;
use shikumi_state::lane::{Halt, Lane, Quiet, Stop};

/// how long the upkeep waits for a gap in the user's builds each time it needs the build lock
/// whole, before it leaves its work to a later owner: each build holds the lock for its whole run,
/// so builds that overlap leave a worker that blocks no gap at all, and an owner kept waiting
/// keeps every wait for its worktree's owners waiting too.
const GAP: std::time::Duration = std::time::Duration::from_secs(1);

/// a part of the upkeep, in the order it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Sweep,
    WriteBack,
    Sync,
    Land,
    SweepCache,
    Evict,
}

impl Part {
    const ALL: [Self; 6] = [
        Self::Sweep,
        Self::WriteBack,
        Self::Sync,
        Self::Land,
        Self::SweepCache,
        Self::Evict,
    ];

    fn what(self) -> &'static str {
        match self {
            Self::Sweep => "removing what nothing uses from the memory root",
            Self::WriteBack => "writing the sessions builds left in memory back to disk",
            Self::Sync => "syncing the snapshots publishes left unsynced",
            Self::Land => "landing the cache's outputs in its disk tier",
            Self::SweepCache => "removing what nothing uses from the cache",
            Self::Evict => "letting the cache's least recently used outputs go",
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

/// keeps the user's memory root `root`, and lands and sweeps `caching`'s cache, for an owner. it
/// blocks for [`GAP`] at most each time it needs the build lock whole. an upkeep another owner is
/// running does the work instead.
pub fn upkeep(root: Option<Root>, caching: Caching<'_>) -> Upkept {
    let mut kept = keep_in(root, Whose::Owner(Some(caching)), &Unwatched);
    let (landed_bytes, evicted) = (kept.landed_bytes, std::mem::take(&mut kept.evicted));
    Upkept {
        warnings: kept.lines(),
        landed_bytes,
        evicted,
    }
}

/// keeps the user's memory root alone, as [`upkeep`] does without a cache, for an owner that only
/// removes what builds set aside.
pub fn upkeep_memory(root: Option<Root>) -> Vec<String> {
    keep_in(root, Whose::Owner(None), &Unwatched).lines()
}

/// removes from the user's memory root what serves nothing, as an owner's upkeep starts by
/// doing, and returns what went wrong or was left: for whoever deleted worktrees or state
/// directories and won't leave their memory to the next owner, such as a measured job's end.
pub fn sweep_memory(root: Option<Root>) -> Vec<String> {
    keep_in(root, Whose::Sweep, &Unwatched).lines()
}

/// what running work in the lane came to, item by item in the order given: its result, or none
/// where the lane didn't start it.
#[derive(Debug)]
pub(crate) struct InLane<R> {
    pub(crate) ran: Vec<Option<R>>,
    /// why some didn't start, once: another owner's upkeep held the lane, or a build of the
    /// user's was running.
    pub(crate) skipped: Option<String>,
}

/// runs `work` on each of `items` as steps of the user's upkeep lane, the lane of `root` where
/// there is one and of `cache` otherwise, as the owner's other upkeep runs: under the user's
/// upkeep lock, so one user's owners never do this at once, and each started only once a look at
/// the user's build lock finds no build running, so a build that starts stops the items not yet
/// started. the items run side by side on the pool; the looks run one at a time, since a look
/// takes the build lock's file for a moment. where another owner holds the lane, nothing starts.
pub(crate) fn publish_in_lane<T: Send, R: Send>(
    root: Option<&Root>,
    cache: &CacheDir,
    items: Vec<T>,
    work: impl Fn(T) -> R + Sync,
) -> InLane<R> {
    use shikumi_parallel::rayon::prelude::*;
    let none = |items: &Vec<T>, why: String| InLane {
        ran: (0..items.len()).map(|_| None).collect(),
        skipped: Some(why),
    };
    if items.is_empty() {
        return InLane {
            ran: Vec::new(),
            skipped: None,
        };
    }
    let locks = match root {
        Some(root) => Locks::Root(root),
        None => Locks::Cache(cache),
    };
    let held = match locks.upkeep() {
        Ok(Some(held)) => held,
        Ok(None) => return none(&items, "another owner's upkeep holds the lane".to_owned()),
        Err(error) => return none(&items, format!("taking the user's upkeep lock: {error}")),
    };
    let lane = Lane::new(locks.building_turns());
    let quiet = match lane.quiet() {
        Ok(quiet) => quiet,
        Err(error) => return none(&items, format!("opening the user's build lock: {error}")),
    };
    let looking = std::sync::Mutex::new(());
    let ran: Vec<Option<R>> = items
        .into_par_iter()
        .map(|item| {
            let looked = {
                let _one = looking.lock().expect("no panic holds the lane's look");
                quiet.step(|| Ok(()))
            };
            looked.ok().map(|()| work(item))
        })
        .collect();
    drop(held);
    let skipped = ran
        .iter()
        .any(Option::is_none)
        .then(|| "a build of the user's was running".to_owned());
    InLane { ran, skipped }
}

/// whose upkeep it is: an owner's, which keeps the whole root, or a sweep alone.
#[derive(Debug, Clone, Copy)]
enum Whose<'a> {
    /// an owner's, with the cache it keeps, if it keeps one.
    Owner(Option<Caching<'a>>),
    Sweep,
}

/// [`upkeep`] or [`sweep_memory`] in the user's memory root, if there is one, given, its copy and
/// removals seen by `watch`. with none, it lands, evicts and
/// sweeps the cache alone, under the user's build lock and upkeep lock in the cache, as
/// [`shikumi_state::memory::Locks`] places them.
fn keep_in(root: Option<Root>, whose: Whose<'_>, watch: &dyn Watch) -> Kept {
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
    for part in Part::ALL {
        match upkeep.run(part, whose, (&mut kept.landed_bytes, &mut kept.evicted)) {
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
    /// runs `part` for `whose` upkeep: a sweep alone writes nothing back and keeps no cache. what
    /// a landing landed is added to `landed`, and what eviction let go to `evicted`.
    fn run(
        &self,
        part: Part,
        whose: Whose<'_>,
        (landed, evicted): (&mut u64, &mut crate::cache::Evicted),
    ) -> Result<(), Halt> {
        match (part, whose) {
            (Part::Sweep, _) => self.sweep(),
            (Part::WriteBack, Whose::Owner(_)) => self.write_back(),
            (Part::Sync, Whose::Owner(Some(caching))) => self.sync(caching),
            (Part::Land, Whose::Owner(Some(caching))) => self.land(caching, landed),
            (Part::SweepCache, Whose::Owner(Some(caching))) => self.sweep_cache(caching),
            (Part::Evict, Whose::Owner(Some(caching))) => self.evict(caching, evicted),
            (Part::Sync | Part::Land | Part::SweepCache | Part::Evict, Whose::Owner(None))
            | (
                Part::WriteBack | Part::Sync | Part::Land | Part::SweepCache | Part::Evict,
                Whose::Sweep,
            ) => Ok(()),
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

    /// syncs each snapshot a publish of this boot left unsynced, a batch a step, as
    /// [`warm::sync_cached`] does, then confirms the batch synced. a row from a boot that's over
    /// stays for its next seed to check against its hash: what that boot didn't write out a sync
    /// now can't bring back. a boot that can't be read leaves every row as it is.
    fn sync(&self, caching: Caching<'_>) -> Result<(), Halt> {
        let Ok(boot) = caching.database.boot().id() else {
            return Ok(());
        };
        let rows = self.quiet.step(|| {
            caching
                .database
                .read(|read| read.unsynced_in(&boot))
                .map_err(io::Error::other)
        })?;
        // a batch per step, as the landing's are, so a build that starts waits for no more than
        // one batch's syncs.
        for batch in rows.chunks(shikumi_parallel::threads()) {
            self.quiet.step(|| {
                warm::sync_cached(caching.dir, batch)?;
                let synced = batch.to_vec();
                caching
                    .database
                    .write(move |write| write.mark_unsynced(&synced, None))
                    .map_err(io::Error::other)
            })?;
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

    /// writes every slot builds left in each worktree's sessions directory in the root back to
    /// the worktree's sessions directory on disk.
    fn write_back(&self) -> Result<(), Halt> {
        let Some(root) = self.root else {
            return Ok(());
        };
        for live in self.quiet.step(|| root.live(self.held))? {
            self.write_back_one(&live)?;
        }
        Ok(())
    }

    /// copies each slot of `live` to its worktree's sessions directory on disk, a file a step, and
    /// puts the copy in place of the slot there under the key's lock, which a run that holds the
    /// key leaves for a later owner. a slot a run took, kept or gave back while it was copied isn't
    /// put in place, and its copy goes; so does one whose session no longer reads as kept, where
    /// the slot on disk stays the key's.
    fn write_back_one(&self, live: &Live) -> Result<(), Halt> {
        let slots = self.quiet.step(|| slots_in(&live.dir))?;
        let clock = self.quiet.step(|| warm::clock_in(&live.sessions))?;
        for key in self.quiet.steps(slots.into_iter()) {
            let key = key?;
            let slot = live.dir.join(&key);
            let coming = crate::slot_copy::coming(&live.sessions, &key);
            let begun = self.quiet.step(|| {
                if std::fs::symlink_metadata(&coming).is_ok() {
                    shikumi_tree::remove_tree(&coming)?;
                }
                SlotCopy::begin(&slot, &coming)
            })?;
            let Some(mut copy) = begun else {
                continue;
            };
            for found in self.quiet.steps(Walk::new(&copy.session)) {
                let (path, entry) = found??;
                if !copy.step(&path, &entry, self.watch)? {
                    break;
                }
            }
            let began = match self.quiet.step(|| copy.land(&clock))? {
                Ok(began) => began,
                Err(dropped) => {
                    self.remove(&dropped)?;
                    // a slot that no run holds and that no longer reads as kept seeds no run, so
                    // it goes rather than holding memory; one a run took meanwhile is that run's.
                    self.quiet.step(|| {
                        if let Some(lock) = warm::try_key_lock(&live.sessions, &key)?
                            && std::fs::symlink_metadata(slot.join(warm::SEED)).is_err()
                        {
                            crate::aside::set_aside(&live.dir, &slot)?;
                            drop(lock);
                        }
                        Ok(())
                    })?;
                    continue;
                }
            };
            let put = self
                .quiet
                .step(|| match warm::try_key_lock(&live.sessions, &key)? {
                    Some(lock) => {
                        let put = crate::slot_copy::write_back(&slot, &live.sessions, &key, began);
                        drop(lock);
                        put.map(Some)
                    }
                    None => Ok(None),
                })?;
            if put.is_none() {
                self.remove(&coming)?;
            }
        }
        // what the write-back set aside, the slots in memory it wrote back among it, goes now,
        // so they take no memory once written back.
        for parent in [&live.dir, &live.sessions] {
            self.quiet
                .step(|| crate::aside::remove_set_aside(parent).map(drop))?;
        }
        Ok(())
    }
}

/// the names of the slots in the sessions directory `sessions`.
fn slots_in(sessions: &Path) -> io::Result<Vec<String>> {
    Ok(std::fs::read_dir(sessions)?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().into_string().ok()?;
            warm::is_slot(&name).then_some(name)
        })
        .collect())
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

    /// a key's name, as a slot is named.
    fn key(n: u8) -> String {
        format!("{n:064x}")
    }

    /// makes the slot of `key` in `sessions` hold a session of `files` files of a KiB each, and
    /// records its stats as a keep does.
    fn slot(sessions: &Path, key: &str, files: usize) {
        let slot = sessions.join(key);
        let session = slot.join(warm::SESSION).join("crate").join("s-1");
        std::fs::create_dir_all(&session).unwrap();
        for n in 0..files {
            std::fs::write(session.join(format!("f{n}")), [n as u8; 1024]).unwrap();
        }
        warm::record(&slot, &warm::clock_in(sessions).unwrap()).unwrap();
    }

    /// whether the slot of `key` in `sessions` holds what its stats say, as a seed checks it.
    fn checks_out(sessions: &Path, key: &str) -> bool {
        let slot = sessions.join(key);
        let session = slot.join(warm::SESSION);
        warm::files(&session)
            .and_then(|listed| warm::stats(&slot).holds(&session, &listed))
            .unwrap_or(false)
    }

    /// how many files the session in the slot of `key` in `sessions` holds.
    fn files_in(sessions: &Path, key: &str) -> usize {
        let session = sessions.join(key).join(warm::SESSION);
        warm::files(&session).map_or(0, |files| files.len())
    }

    /// two worktrees whose builds in the namespace's memory root left slots there, `old` and then
    /// `owner`, each with key 1's slot in memory of `files` files and key 2's of two, and an older
    /// session of key 1, of one file, at rest on disk.
    struct Two {
        _directory: tempfile::TempDir,
        root: Root,
        old: PathBuf,
        owner: PathBuf,
    }

    impl Two {
        fn new(files: usize) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = Root::find().expect("the namespace mounts a memory filesystem");
            let state = StateDir::new(directory.path().join("state"));
            // a state directory that's gone has its run directories swept.
            std::fs::create_dir_all(state.root()).unwrap();
            let worktree = |name: &str| directory.path().join(name).join(".shikumi/roots/sessions");
            let (old, owner) = (worktree("old"), worktree("owner"));
            for sessions in [&old, &owner] {
                let building = root.building().unwrap();
                let placed = place((Some(&root), building), &state, sessions, |_| {}).unwrap();
                assert!(
                    matches!(placed.work, Work::InMemory { .. }),
                    "a build didn't work in memory: the machine needs {} MiB available",
                    shikumi_state::memory::RESERVE >> 20
                );
                let live = root.live_of(sessions);
                slot(&live, &key(1), files);
                slot(&live, &key(2), 2);
                slot(sessions, &key(1), 1);
            }
            Self {
                _directory: directory,
                root,
                old,
                owner,
            }
        }

        /// the worktree's sessions directory in memory.
        fn live(&self, sessions: &Path) -> PathBuf {
            self.root.live_of(sessions)
        }

        /// whether `key`'s slot in memory of the worktree at `sessions`, of `files` files, is
        /// written back: gone from memory, and at rest on disk with what it held there, checking
        /// out.
        fn written_back(&self, sessions: &Path, key: &str, files: usize) -> bool {
            !self.live(sessions).join(key).exists()
                && checks_out(sessions, key)
                && files_in(sessions, key) == files
        }
    }

    // the write-back puts each slot builds left in memory at rest on disk in place of the older
    // one there, checking out, and frees the memory it took: nothing of it stays in the root,
    // set aside or not, for every worktree whoever's owner runs it.
    #[test]
    fn the_write_back_puts_what_builds_left_in_memory_at_rest_on_disk() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::the_write_back_puts_what_builds_left_in_memory_at_rest_on_disk_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by the_write_back_puts_what_builds_left_in_memory_at_rest_on_disk"]
    fn the_write_back_puts_what_builds_left_in_memory_at_rest_on_disk_inside() {
        shikumi_testing::in_memory_of_its_own();
        let two = Two::new(3);
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        for sessions in [&two.old, &two.owner] {
            assert!(
                two.written_back(sessions, &key(1), 3),
                "{}",
                sessions.display()
            );
            assert!(
                two.written_back(sessions, &key(2), 2),
                "{}",
                sessions.display()
            );
            assert!(
                !crate::aside::has_set_aside(&two.live(sessions)),
                "what the write-back set aside in memory stayed"
            );
        }
    }

    // a slot whose key a run holds is that run's: the write-back leaves it in memory and the
    // slot on disk as it was, and a later owner writes it back once the run has let it go.
    #[test]
    fn a_slot_whose_key_a_run_holds_is_written_back_by_a_later_owner() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_slot_whose_key_a_run_holds_is_written_back_by_a_later_owner_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_slot_whose_key_a_run_holds_is_written_back_by_a_later_owner"]
    fn a_slot_whose_key_a_run_holds_is_written_back_by_a_later_owner_inside() {
        shikumi_testing::in_memory_of_its_own();
        let two = Two::new(3);
        let held = warm::try_key_lock(&two.old, &key(1)).unwrap().unwrap();
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        assert!(
            two.live(&two.old).join(key(1)).is_dir(),
            "a held slot left memory"
        );
        assert_eq!(
            files_in(&two.old, &key(1)),
            1,
            "a held key's slot on disk changed"
        );
        assert!(two.written_back(&two.old, &key(2), 2));
        drop(held);
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        assert!(two.written_back(&two.old, &key(1), 3));
    }

    // a deleted worktree's sessions in memory go with any owner's upkeep after it, whatever they
    // held, and the worktree that's still there keeps its own.
    #[test]
    fn a_deleted_worktree_s_memory_goes_with_the_next_upkeep() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_deleted_worktree_s_memory_goes_with_the_next_upkeep_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_deleted_worktree_s_memory_goes_with_the_next_upkeep"]
    fn a_deleted_worktree_s_memory_goes_with_the_next_upkeep_inside() {
        shikumi_testing::in_memory_of_its_own();
        let two = Two::new(20);
        let home = two.live(&two.old);
        assert!(home.is_dir());
        let worktree = two.old.ancestors().nth(3).unwrap().to_owned();
        shikumi_tree::remove_tree(&worktree).unwrap();
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        assert!(
            !home.exists(),
            "the deleted worktree's sessions stayed in memory"
        );
        let going = std::fs::read_dir(two.root.dir())
            .unwrap()
            .filter(|entry| {
                entry
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(GOING)
            })
            .count();
        assert_eq!(going, 0, "what the sweep took out stayed");
        assert!(two.written_back(&two.owner, &key(1), 20));
    }

    /// the write-back of two worktrees' slots of `files` files, by an owner's upkeep, with `watch`
    /// seeing it: what the tests below drive.
    fn write_back(files: usize, watch: &dyn Watch) -> Two {
        let two = Two::new(files);
        assert_eq!(
            keep_in(Some(two.root.clone()), Whose::Owner(None), watch).lines(),
            Vec::<String>::new()
        );
        two
    }

    // the write-back's copy never holds the user's build lock: no copy step runs while the
    // upkeep holds it whole, so a build that asks during the copy waits for none of it.
    #[test]
    fn a_copy_step_never_holds_the_build_lock() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_copy_step_never_holds_the_build_lock_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_copy_step_never_holds_the_build_lock"]
    fn a_copy_step_never_holds_the_build_lock_inside() {
        shikumi_testing::in_memory_of_its_own();
        /// each copy step, by whether the build lock was held whole as it ran: a look at it that
        /// waits for nothing finds it held.
        struct CopySteps {
            building: shikumi_state::turns::Turns,
            under_lock: AtomicU64,
            off_lock: AtomicU64,
        }
        impl Watch for CopySteps {
            fn copying(&self, _source: &Path) {
                let free = self
                    .building
                    .whole_within(Duration::ZERO)
                    .unwrap()
                    .is_some();
                let count = if free {
                    &self.off_lock
                } else {
                    &self.under_lock
                };
                count.fetch_add(1, Ordering::SeqCst);
            }
        }
        let steps = CopySteps {
            building: Root::find().unwrap().building_turns(),
            under_lock: AtomicU64::new(0),
            off_lock: AtomicU64::new(0),
        };
        write_back(20, &steps);
        assert_eq!(
            steps.under_lock.load(Ordering::SeqCst),
            0,
            "copy steps ran with the build lock held"
        );
        assert!(
            steps.off_lock.load(Ordering::SeqCst) > 0,
            "nothing was copied"
        );
    }

    // a slot in memory written to while it's copied, between the file's check and its copy, with
    // no run holding its key, no longer reads as kept: it isn't written back, and goes, leaving
    // the key's slot on disk as it was; the slot nothing wrote to is written back.
    #[test]
    fn a_slot_written_mid_copy_is_discarded() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_slot_written_mid_copy_is_discarded_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_slot_written_mid_copy_is_discarded"]
    fn a_slot_written_mid_copy_is_discarded_inside() {
        shikumi_testing::in_memory_of_its_own();
        #[derive(Debug, Default)]
        struct Writes(std::sync::Mutex<Option<PathBuf>>);
        impl Watch for Writes {
            fn copying(&self, source: &Path) {
                let mut written = self.0.lock().unwrap();
                if written.is_none() && source.to_string_lossy().contains(&key(1)) {
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(source)
                        .and_then(|mut file| std::io::Write::write_all(&mut file, b"a build's"))
                        .unwrap();
                    *written = Some(source.to_owned());
                }
            }
        }
        let writes = Writes::default();
        let two = write_back(3, &writes);
        let written = writes
            .0
            .lock()
            .unwrap()
            .clone()
            .expect("the test never wrote mid-copy");
        let sessions = if written.starts_with(two.live(&two.old)) {
            &two.old
        } else {
            &two.owner
        };
        assert_eq!(
            files_in(sessions, &key(1)),
            1,
            "a slot written mid-copy took the place of the one on disk"
        );
        assert!(checks_out(sessions, &key(1)));
        assert!(
            !two.live(sessions).join(key(1)).exists(),
            "a slot written mid-copy stayed in memory"
        );
        assert!(two.written_back(sessions, &key(2), 2));
    }

    // a copy step that stalls, as a write can for as long as the filesystem takes, doesn't hold
    // a build that starts meanwhile: the step holds until the test lets it go, which it does only
    // once the build has the build lock. the copy then stops for the build, which holds on until
    // the upkeep returns.
    #[test]
    fn a_stalled_copy_step_doesn_t_hold_a_starting_build() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_stalled_copy_step_doesn_t_hold_a_starting_build_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_stalled_copy_step_doesn_t_hold_a_starting_build"]
    fn a_stalled_copy_step_doesn_t_hold_a_starting_build_inside() {
        shikumi_testing::in_memory_of_its_own();
        use std::sync::atomic::AtomicBool;
        #[derive(Debug, Default)]
        struct Stalls {
            stalling: AtomicBool,
            released: AtomicBool,
        }
        impl Watch for Stalls {
            fn copying(&self, _source: &Path) {
                if !self.stalling.swap(true, Ordering::SeqCst) {
                    let released = || self.released.load(Ordering::SeqCst);
                    assert!(
                        shikumi_testing::within(WAIT, released),
                        "the test never let the stalled copy step go"
                    );
                }
            }
        }
        let stalls = Stalls::default();
        let got_in = AtomicBool::new(false);
        let two = Two::new(3);
        std::thread::scope(|scope| {
            let running =
                scope.spawn(|| keep_in(Some(two.root.clone()), Whose::Owner(None), &stalls));
            assert!(
                shikumi_testing::within(WAIT, || stalls.stalling.load(Ordering::SeqCst)),
                "the copy never reached a file"
            );
            let building = scope.spawn(|| {
                let building = two.root.building().unwrap();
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
                "a starting build waited for a stalled copy step to end"
            );
            assert_eq!(
                kept.stopped,
                Some((Part::WriteBack, Stop::Shared)),
                "{kept:?}"
            );
        });
    }

    // an upkeep doesn't block behind builds that hold the build lock back to back, which leave a
    // blocking upkeep no gap: with a build holding it throughout, the upkeep returns, saying it
    // found no gap, and writes nothing back.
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
        let two = Two::new(3);
        let building = two.root.building().unwrap();
        std::thread::scope(|scope| {
            let running =
                scope.spawn(|| keep_in(Some(two.root.clone()), Whose::Owner(None), &Unwatched));
            let returned = shikumi_testing::within(WAIT, || running.is_finished());
            // let a blocked upkeep go, so the test ends either way.
            drop(building);
            let kept = running.join().unwrap();
            assert!(returned, "the upkeep blocked behind a build that held on");
            assert_eq!(kept.stopped, Some((Part::Sweep, Stop::NoGap)), "{kept:?}");
        });
        assert!(
            two.live(&two.old).join(key(1)).is_dir(),
            "the upkeep wrote a slot back without the lock"
        );
    }

    /// which of the upkeep's steps a test's build starts at.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum At {
        Copying,
        Removing,
    }

    /// a build of the user's that starts during the first step of one kind the upkeep takes, and
    /// holds on until the test lets it go, with every step of that kind counted from the one it
    /// started during.
    #[derive(Debug)]
    struct StartsABuild {
        root: Root,
        at: At,
        build: std::sync::Mutex<Option<shikumi_state::memory::Building>>,
        beside_build: AtomicU64,
    }

    impl StartsABuild {
        fn new(at: At) -> Self {
            Self {
                root: Root::find().unwrap(),
                at,
                build: std::sync::Mutex::new(None),
                beside_build: AtomicU64::new(0),
            }
        }

        fn stepping(&self, at: At) {
            if at != self.at {
                return;
            }
            let mut build = self.build.lock().unwrap();
            if build.is_none() {
                *build = Some(self.root.building().unwrap());
            }
            self.beside_build.fetch_add(1, Ordering::SeqCst);
        }

        /// the steps counted, the build let go.
        fn end(&self) -> u64 {
            drop(self.build.lock().unwrap().take());
            self.beside_build.load(Ordering::SeqCst)
        }
    }

    impl Watch for StartsABuild {
        fn copying(&self, _source: &Path) {
            self.stepping(At::Copying);
        }

        fn removing(&self, _tree: &Path) {
            self.stepping(At::Removing);
        }
    }

    // the write-back's copy stops at the first file after a build of the user's starts, so one
    // copy step at most runs beside its compilers: the one it started during. the slot is left in
    // memory for a later owner, which writes it back once no build runs.
    #[test]
    fn a_copy_stops_once_a_build_starts() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::a_copy_stops_once_a_build_starts_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_copy_stops_once_a_build_starts"]
    fn a_copy_stops_once_a_build_starts_inside() {
        shikumi_testing::in_memory_of_its_own();
        let two = Two::new(20);
        let starts = StartsABuild::new(At::Copying);
        let kept = keep_in(Some(two.root.clone()), Whose::Owner(None), &starts);
        let beside_build = starts.end();
        assert!(beside_build > 0, "nothing was copied: {kept:?}");
        assert!(
            beside_build <= 1,
            "{beside_build} copy steps ran while a build of the user's was running"
        );
        let left_in_memory = [&two.old, &two.owner]
            .iter()
            .filter(|sessions| two.live(sessions).join(key(1)).is_dir())
            .count();
        assert!(
            left_in_memory > 0,
            "every slot was written back though the copy stopped for a build"
        );
        assert_eq!(
            kept.stopped,
            Some((Part::WriteBack, Stop::Shared)),
            "{kept:?}"
        );
        assert_eq!(kept.failed, Vec::<String>::new());
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        for sessions in [&two.old, &two.owner] {
            assert!(
                two.written_back(sessions, &key(1), 20) && two.written_back(sessions, &key(2), 2),
                "a later owner didn't write {} back once no build ran",
                sessions.display()
            );
        }
    }

    // a removal stops at the step after a build of the user's starts, so one removal step at most
    // runs beside its compilers; what's left of the tree goes with a later owner's upkeep.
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
        let two = Two::new(20);
        let worktree = two.old.ancestors().nth(3).unwrap().to_owned();
        shikumi_tree::remove_tree(&worktree).unwrap();
        let going = || {
            std::fs::read_dir(two.root.dir())
                .unwrap()
                .filter(|entry| {
                    let name = entry.as_ref().unwrap().file_name();
                    name.to_string_lossy().starts_with(GOING)
                })
                .count()
        };
        let starts = StartsABuild::new(At::Removing);
        let kept = keep_in(Some(two.root.clone()), Whose::Owner(None), &starts);
        let left = going();
        let beside_build = starts.end();
        assert!(beside_build > 0, "nothing was removed");
        assert!(
            beside_build <= 1,
            "{beside_build} removal steps ran while a build of the user's was running"
        );
        assert_eq!(
            left, 1,
            "the removal didn't stop for the build, or lost what it was removing"
        );
        assert_eq!(kept.stopped, Some((Part::Sweep, Stop::Shared)), "{kept:?}");
        assert_eq!(kept.failed, Vec::<String>::new());
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        assert_eq!(going(), 0, "a later owner didn't remove what was left");
    }

    // a copy a stopped write-back left on disk beside a slot goes with the next write-back, which
    // writes the slot back all the same.
    #[test]
    fn what_a_stopped_write_back_left_goes_with_the_next() {
        shikumi_testing::passes_with_memory(
            "upkeep::tests::what_a_stopped_write_back_left_goes_with_the_next_inside",
            MEMORY,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by what_a_stopped_write_back_left_goes_with_the_next"]
    fn what_a_stopped_write_back_left_goes_with_the_next_inside() {
        shikumi_testing::in_memory_of_its_own();
        let two = Two::new(3);
        let coming = crate::slot_copy::coming(&two.old, &key(1));
        std::fs::create_dir_all(coming.join(warm::SESSION)).unwrap();
        std::fs::write(coming.join(warm::SESSION).join("half"), "x").unwrap();
        assert_eq!(upkeep_memory(Some(two.root.clone())), Vec::<String>::new());
        assert!(!coming.exists(), "a stopped write-back's copy stayed");
        assert!(two.written_back(&two.old, &key(1), 3));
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
                kind: shikumi_state::CachedKind::Output,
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
                &Unwatched,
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

    // the upkeep syncs and confirms what publishes of this boot left unsynced, and leaves a row of
    // a boot that's over for its seed to check. with a build of the user's running it syncs
    // nothing and stops there, so what's unsynced never holds a build.
    #[test]
    fn the_upkeep_syncs_this_boot_s_unsynced_rows_and_yields_to_a_build() {
        let directory = tempfile::tempdir().unwrap();
        let boot = directory.path().join("boot_id");
        std::fs::write(&boot, "boot-a\n").unwrap();
        let mut handed = Handed::new(directory.path());
        handed.database = handed
            .database
            .clone()
            .with_boot(shikumi_state::Boot::at(&boot));
        let older = shikumi_state::Cached {
            path: shikumi_derivation::StorePath::from_base_name(
                "1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-older",
            )
            .unwrap(),
            front: None,
            ..handed.row.clone()
        };
        let (this, that) = (handed.row.path.clone(), older.path.clone());
        handed
            .database
            .write({
                let (older, this, that) = (older.clone(), this.clone(), that.clone());
                move |write| {
                    write.record_cached(std::slice::from_ref(&older))?;
                    write.mark_unsynced(&[this], Some("boot-a"))?;
                    write.mark_unsynced(&[that], Some("boot-z"))
                }
            })
            .unwrap();
        let boot_of = |path: &shikumi_derivation::StorePath| {
            handed
                .database
                .read(|read| read.unsynced_boot(path))
                .unwrap()
        };
        let building = Locks::Cache(&handed.cache).building().unwrap();
        let kept = handed.keep();
        drop(building);
        assert_eq!(kept.stopped, Some((Part::Sync, Stop::Shared)), "{kept:?}");
        assert_eq!(
            boot_of(&this).as_deref(),
            Some("boot-a"),
            "the upkeep synced beside a build"
        );
        let kept = handed.keep();
        assert_eq!(kept.failed, Vec::<String>::new());
        assert_eq!(boot_of(&this), None, "this boot's row wasn't confirmed");
        assert_eq!(
            boot_of(&that).as_deref(),
            Some("boot-z"),
            "a row of a boot that's over was confirmed by a sync"
        );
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

    // the lane's publishes run side by side: two that each wait for the other to start both see
    // it, where one after another the first would wait out its deadline.
    #[test]
    fn the_lane_s_publishes_run_side_by_side() {
        let directory = tempfile::tempdir().unwrap();
        let cache = CacheDir::new(directory.path().join("cache"));
        let arrived = (std::sync::Mutex::new(0_usize), std::sync::Condvar::new());
        let in_lane = publish_in_lane(None, &cache, vec![0, 1], |_| {
            let (count, started) = &arrived;
            let mut count = count.lock().unwrap();
            *count += 1;
            started.notify_all();
            let (count, waited) = started
                .wait_timeout_while(count, std::time::Duration::from_secs(10), |count| {
                    *count < 2
                })
                .unwrap();
            drop(count);
            !waited.timed_out()
        });
        assert_eq!(
            in_lane.ran,
            vec![Some(true), Some(true)],
            "the lane's publishes ran one after another"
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
    // a state directory that's still there, and only an engine claiming that work directory again
    // swept it: a killed capture's 8 GB stayed in memory with no later build in its worktree. any
    // sweep of the root takes an ended engine's directory, and leaves a running one's.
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
        let sessions = directory.path().join("worktree/.shikumi/roots/sessions");
        let placed = place(
            (Some(&root), root.building().unwrap()),
            &state,
            &sessions,
            |_| {},
        )
        .unwrap();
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
