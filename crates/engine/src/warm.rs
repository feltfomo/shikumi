//! the owned sandbox's warm state: where a unit's warm directory comes from before its program
//! runs, and what's done with the one it leaves. the order a build seeds from, what's published and
//! when, and the bounds on the sessions directory are in
//! docs/architecture/rust-incremental.md.
//!
//! a worktree's sessions sit in its sessions directory, one slot per key, each a `session`
//! directory and the stats recorded when it was kept, under a lock file of the key's own. a run
//! that keeps its key's session works in that slot, holding the key's lock from its seed to its
//! keep, so the session never moves through a directory the worktree's other keys share. what
//! the stats catch, and what they don't, is in docs/architecture/rust-incremental.md,
//! under Integrity.
//!
//! the kernel drops a key's lock when its holder ends, killed or not, so whoever takes it next
//! knows the holder is gone, whichever pid namespace either is in. a holder that took the
//! worktree's session keeps what giving it back needs in one file in the slot, [`SEED`], until
//! its run is kept or given back, so the next holder finds one a killed run left and gives it
//! back first. a run that keeps no session, a copy's, one whose key another run holds, and every
//! run of a build without a sessions directory, works in a directory of its own in its engine's
//! directory, which goes with the engine however it ends.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use shikumi_derivation::{References, Sha256, StoreName, StorePath};
use shikumi_parallel::blocking;
use shikumi_state::{Database, Shareable, Snapshot};
use shikumi_trace::{Chain, Moment, Publisher, Seed, Step, Trace, UnitName};
use shikumi_transport::StoreTransport;
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::plan::{Plan, Warm};
use crate::{Core, EngineError};

/// in a slot or a run's own directory, the session itself.
pub(crate) const SESSION: &str = "session";
/// in a slot, the stats of `session`'s files, recorded when it was kept.
pub(crate) const STATS: &str = "stats.json";
/// in a slot, a [`SeedRecord`]: what giving its session back needs that the run can change,
/// written once as the session is taken, so taking it costs one file.
pub(crate) const SEED: &str = "seed";
/// beside a key's slot, the file whose lock covers taking, keeping and removing it.
const LOCK: &str = ".lock";
/// in a sessions directory, what the clock that times a kept session's stats is read through.
const CLOCK: &str = ".clock";
/// in a sessions directory, where runs worked before each took its slot in place; one left by an
/// older engine is set aside whole.
const RUNS: &str = ".runs";
/// how long a slot nothing took, copied or kept stays: long enough for every selection and
/// configuration a worktree switches between, short enough that a toolchain or flag change's
/// orphans go.
const UNUSED: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// the most slots a worktree keeps, whatever their use: a backstop for a workspace whose keys
/// change faster than [`UNUSED`] retires them.
const SLOTS: usize = 8192;

/// where warm directories come from and go to, for one engine.
#[derive(Debug)]
pub(crate) struct WarmStore {
    /// the worktree's sessions directory, when the build has a worktree.
    sessions: Option<PathBuf>,
    /// where a run that keeps no session makes a directory of its own: in its engine's directory,
    /// which goes with the engine, and on disk for a run that goes there.
    own: crate::WorkPlace,
    /// the engine's work directory on disk, where a run whose session mustn't grow in memory works
    /// on it, in a directory the build hands to the worktree's owner; none for a store no engine's
    /// directory holds.
    handing: Option<crate::workdir::WorkDir>,
    /// publishes in flight at once: each streams a session through a file, so this bounds the
    /// disk and the threads publishing takes, not memory.
    publishing: Semaphore,
    /// the clock every session the build keeps is timed by, opened by the first keep.
    clock: std::sync::OnceLock<Option<Arc<shikumi_stat::Clock>>>,
}

/// how a finished run's session seeded from `seed` is published, if it is: only a run that
/// didn't start from its worktree's own session publishes, and only one from an empty start may
/// be shared.
fn publishes(seed: Seed) -> Option<Shareable> {
    match seed {
        Seed::Own | Seed::OwnCopy => None,
        Seed::Snapshot => Some(Shareable::Local),
        Seed::Empty => Some(Shareable::Yes),
    }
}

/// how many of a build's runs started from each kind of seed, and how many of the work products
/// their sessions finished with they kept from the seed rather than made again.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    pub(crate) own: AtomicUsize,
    pub(crate) own_copy: AtomicUsize,
    pub(crate) snapshot: AtomicUsize,
    pub(crate) reused: AtomicUsize,
}

impl Counts {
    fn seeded(&self, seed: Seed) {
        let counter = match seed {
            Seed::Own => &self.own,
            Seed::OwnCopy => &self.own_copy,
            Seed::Snapshot => &self.snapshot,
            Seed::Empty => return,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// where a run's program works on its session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Session {
    /// where its worktree keeps the key's, seeded from the best source that checks out: in the
    /// key's slot when the run can leave a session to keep in place of what it took, as `keeps`
    /// says, and in a copy otherwise.
    Worktree { keeps: bool },
    /// in a directory of the run's own on disk, seeded from a copy of its worktree's session or
    /// from the store's snapshot, whichever checks out first, as a run in memory is: for a run
    /// whose session mustn't grow in memory, one placed once the build drained or one again after
    /// its session ran out of room there. it writes nothing new to the memory filesystem, and the
    /// worktree's session stays as it was.
    OnDisk,
}

/// where a run's session is between its runs' moves, and the claim on it.
#[derive(Debug)]
pub(crate) enum Place {
    /// its key's slot in the worktree, `slot`, whose lock the run holds until it's kept or given
    /// back.
    Slot { slot: PathBuf, lock: File },
    /// a directory of the run's own, which goes once the run is done with it.
    Own { dir: PathBuf },
    /// a directory of the run's own made in [`crate::layout::HANDED_SESSIONS`] with its lock, for
    /// a run whose session mustn't grow in memory, so the build can hand it to the owner as it
    /// is; it goes, and its lock, once the run is done with it, where the build hands nothing.
    Handed { dir: PathBuf, lock: File },
}

impl Place {
    fn dir(&self) -> &Path {
        match self {
            Self::Slot { slot, .. } => slot,
            Self::Own { dir } | Self::Handed { dir, .. } => dir,
        }
    }

    /// done with: a slot given back to the worktree as [`give_back_slot`] says and let go, and a
    /// run's own directory removed, a handed one's lock after it.
    fn finish(self) -> io::Result<()> {
        match self {
            Self::Slot { slot, lock } => {
                let sessions = slot.parent().expect("a slot is in its sessions directory");
                let given = give_back_slot(sessions, &slot);
                drop(lock);
                given
            }
            Self::Own { dir } => shikumi_tree::remove_tree(&dir),
            Self::Handed { dir, lock } => crate::workdir::Handed::adopt(dir, lock).map(drop),
        }
    }
}

/// warm directories a build couldn't finish or give back where they stood, such as a run whose
/// task a sibling's failure cancelled. the build gives them back before it returns; one dropped
/// before then gives back what's left as it goes.
#[derive(Debug, Default)]
pub(crate) struct Leftovers {
    places: Mutex<Vec<Place>>,
}

impl Leftovers {
    pub(crate) fn new() -> Arc<Self> {
        Arc::default()
    }

    fn push(&self, place: Place) {
        self.places
            .lock()
            .expect("no panic holds the build's leftovers")
            .push(place);
    }

    /// gives back every leftover, on the blocking pool.
    pub(crate) async fn give_back(&self, warnings: &Mutex<Vec<String>>) {
        let places = std::mem::take(
            &mut *self
                .places
                .lock()
                .expect("no panic holds the build's leftovers"),
        );
        if places.is_empty() {
            return;
        }
        let failed = blocking(move || {
            places
                .into_iter()
                .filter_map(|place| place.finish().err())
                .map(|error| format!("giving a session back to the worktree: {error}"))
                .collect::<Vec<_>>()
        })
        .await;
        warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .extend(failed);
    }
}

impl Drop for Leftovers {
    fn drop(&mut self) {
        let places = std::mem::take(self.places.get_mut().expect("no panic holds the leftovers"));
        if places.is_empty() {
            return;
        }
        // only a dropped build gets here with places left; nothing is left to await the work,
        // and a failure leaves what the next holder of the key gives back.
        shikumi_sandbox::after_drop(move || {
            for place in places {
                let _ = place.finish();
            }
        });
    }
}

/// one run's warm directory. however it's dropped without being finished, it goes to the build's
/// leftovers, which give its seed back.
#[derive(Debug)]
pub(crate) struct WarmDir {
    place: Option<Place>,
    pub(crate) seed: Seed,
    /// the files the worktree's session it took held, which the work products rustc keeps from it
    /// share.
    seeded: Seeded,
    pub(crate) warm: Warm,
    leftovers: Arc<Leftovers>,
}

impl WarmDir {
    fn place(&self) -> &Place {
        self.place
            .as_ref()
            .expect("a warm directory is placed until it's kept or given back")
    }

    /// the session, where it is between runs.
    pub(crate) fn session(&self) -> PathBuf {
        self.place().dir().join(SESSION)
    }

    /// where the run's program finds its session, which the run binds there: it sees the slot
    /// through the bind, wherever its output is.
    pub(crate) fn bound_at(&self) -> &Path {
        &self.warm.bound_at
    }

    /// the session, for a run that works on it in its key's slot.
    pub(crate) fn slot_session(&self) -> Option<PathBuf> {
        match self.place() {
            Place::Slot { .. } => Some(self.session()),
            Place::Own { .. } | Place::Handed { .. } => None,
        }
    }

    fn take(&mut self) -> Place {
        self.place
            .take()
            .expect("a warm directory is placed until it's kept or given back")
    }
}

impl Drop for WarmDir {
    fn drop(&mut self) {
        if let Some(place) = self.place.take() {
            self.leftovers.push(place);
        }
    }
}

/// a taken session's files, by name and by inode. rustc keeps a work product it reuses by hard-
/// linking the old session's file into its new session under a name of the new session's, and
/// leaves the old session beside it (rustc 1.99.0 `rustc_incremental/src/persist/fs.rs`, its
/// header and `all_except_most_recent`), so a work product kept from the seed is one of the seed's
/// inodes under a name the seed didn't have; the old session's own files, under the seed's names,
/// aren't.
#[derive(Debug, Default)]
pub(crate) struct Seeded {
    inodes: HashSet<u64>,
    names: HashSet<String>,
}

impl Seeded {
    fn of(files: &[(String, shikumi_stat::Stat)]) -> Self {
        Self {
            inodes: files.iter().map(|(_, stat)| stat.inode()).collect(),
            names: files.iter().map(|(name, _)| name.clone()).collect(),
        }
    }

    /// the files the stats `kept` recorded, which are a seed's where a run worked in its key's
    /// own session: [`take`] seeds a run only from a session that holds to them.
    fn from_kept(kept: &shikumi_stat::StatCache<shikumi_stat::Nothing>) -> Self {
        Self {
            inodes: kept.stats().map(|(_, stat)| stat.inode()).collect(),
            names: kept.stats().map(|(name, _)| name.to_owned()).collect(),
        }
    }

    /// whether the file `name`, with `stat`, is a work product kept from the seed.
    fn kept(&self, name: &str, stat: &shikumi_stat::Stat) -> bool {
        self.inodes.contains(&stat.inode()) && !self.names.contains(name)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.inodes.is_empty()
    }
}

/// runs `make`, which makes something in `dir`, and makes `dir` and tries again only if `dir` is
/// what it lacked. the engine makes its directories before any unit starts
/// ([`WarmStore::make_dirs`]), so a unit's start makes none beside another's running compiler
/// unless something removed one since.
fn in_dir<T>(dir: &Path, make: impl Fn() -> io::Result<T>) -> io::Result<T> {
    match make() {
        Err(error) if error.kind() == io::ErrorKind::NotFound && !dir.is_dir() => {
            fs::create_dir_all(dir)?;
            make()
        }
        made => made,
    }
}

/// what seeding and finishing one unit's warm directory work with.
pub(crate) struct Context<'a, P, H> {
    pub(crate) store: &'a WarmStore,
    pub(crate) plan: &'a P,
    /// the build's hold, which a seeding snapshot and a published one join.
    pub(crate) hold: &'a H,
    pub(crate) unit: &'a UnitName,
    pub(crate) trace: &'a Trace,
    /// what went wrong with warm state, which never fails a build but is reported with it.
    pub(crate) warnings: &'a Mutex<Vec<String>>,
    pub(crate) leftovers: &'a Arc<Leftovers>,
    pub(crate) counts: &'a Counts,
    /// the cache a snapshot is published into and seeded from.
    pub(crate) cache: &'a shikumi_state::CacheDir,
}

impl<P, H> Context<'_, P, H> {
    fn warn(&self, warning: String) {
        self.warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .push(format!("{}: {warning}", self.unit));
    }
}

/// what giving a taken seed back needs that its run can change, kept in its slot's [`SEED`] file.
#[derive(Debug, PartialEq, Eq)]
struct SeedRecord {
    /// the seed's finished rustc sessions, each by its path in the session. rustc 1.99.0 never
    /// changes the session it's given while it compiles: it hard-links the last finished
    /// session's files into a working session of its own and lets the old one go only once it has
    /// finished that one (`rustc_incremental/src/persist/fs.rs`, its header and `copy_files`). so
    /// these are what the run leaves unless rustc finished a session of its own.
    sessions: Vec<String>,
    /// the seed's reads file, which the Rust builder removes as its run starts: where it goes in
    /// the session, and its text.
    reads: Option<(String, String)>,
}

impl SeedRecord {
    /// the count of sessions and each on a line of its own, then, for a seed with a reads file,
    /// its place on a line and its text to the end. a session's path is rustc's, so it holds no
    /// newline, and the reads file's place is the backend's own name.
    fn write(&self, slot: &Path) -> io::Result<()> {
        let mut text = format!("{}\n", self.sessions.len());
        for session in &self.sessions {
            text.push_str(session);
            text.push('\n');
        }
        if let Some((at, reads)) = &self.reads {
            text.push_str(at);
            text.push('\n');
            text.push_str(reads);
        }
        fs::write(slot.join(SEED), text)
    }

    /// the record in `slot`, if a run took its session and hasn't kept or given it back.
    fn read(slot: &Path) -> io::Result<Option<Self>> {
        let Some(text) = read_if_there(&slot.join(SEED))? else {
            return Ok(None);
        };
        let torn = || io::Error::new(io::ErrorKind::InvalidData, "a seed record cut short");
        let mut rest = text.as_str();
        let mut line = || -> io::Result<&str> {
            let (line, after) = rest.split_once('\n').ok_or_else(torn)?;
            rest = after;
            Ok(line)
        };
        let count: usize = line()?.parse().map_err(|_| torn())?;
        let sessions = (0..count)
            .map(|_| line().map(str::to_owned))
            .collect::<io::Result<Vec<_>>>()?;
        let reads = match rest.split_once('\n') {
            Some((at, reads)) => Some((at.to_owned(), reads.to_owned())),
            None if rest.is_empty() => None,
            None => return Err(torn()),
        };
        Ok(Some(Self { sessions, reads }))
    }
}

/// a file's contents, `None` when it isn't there; any other failure is an error.
fn read_if_there(file: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// gives the session in `slot`, of the sessions directory `sessions`, back to the worktree, under
/// the key's lock, which the caller holds. a session taken as the worktree's seed whose finished
/// sessions are still the seed's is as rustc found it (rustc 1.99.0
/// `rustc_incremental/src/persist/fs.rs`, its header and `copy_files`), so it gets back the seed's
/// reads file the builder removed and its stats are recorded, so one written after that is a
/// miss. one where rustc finished another isn't the seed any more, and its reads aren't known,
/// and a session no seed record names, a snapshot's or an empty start's, is no session the
/// worktree had: either sets the slot aside. a slot with no session keeps nothing.
fn give_back_slot(sessions: &Path, slot: &Path) -> io::Result<()> {
    // a record a crash cut short can't say what the seed was, so its session only goes.
    let taken = match SeedRecord::read(slot) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
        read => read?,
    };
    let session = slot.join(SESSION);
    if fs::symlink_metadata(&session).is_err() {
        let _ = fs::remove_file(slot.join(SEED));
        return Ok(());
    }
    if let Some(taken) = taken
        && taken.sessions == finished(&session)?
    {
        // rustc 1.99.0 collects a session a compile left unfinished only as a later compile
        // finishes (`rustc_incremental/src/persist/fs.rs`, `finalize_session_directory`), so one
        // a run left as it failed would hold the room of a filesystem it filled until then.
        for (path, finished) in sessions_in(&session)? {
            if !finished {
                shikumi_tree::remove_tree(&session.join(path))?;
            }
        }
        if let Some((at, text)) = taken.reads {
            let reads = session.join(at);
            if !reads.exists() {
                fs::write(reads, text)?;
            }
        }
        fs::remove_file(slot.join(SEED))?;
        record(slot, &clock_in(sessions)?)?;
        return Ok(());
    }
    crate::aside::set_aside(sessions, slot).map(drop)
}

impl WarmStore {
    /// the warm store of a build that may use `cores`, which is how many publishes run at once.
    pub(crate) fn new(
        sessions: Option<PathBuf>,
        own: PathBuf,
        cores: std::num::NonZeroUsize,
    ) -> Self {
        Self {
            sessions,
            own: crate::WorkPlace::on_disk(own),
            handing: None,
            publishing: Semaphore::new(cores.get()),
            clock: std::sync::OnceLock::new(),
        }
    }

    /// has runs that keep no session work in `own`, directories of the engine's own, and a run
    /// whose session mustn't grow in memory work in a directory `on_disk`, the engine's work
    /// directory there, makes for the owner.
    pub(crate) fn work_in(&mut self, own: crate::WorkPlace, on_disk: crate::workdir::WorkDir) {
        self.own = own;
        self.handing = Some(on_disk);
    }

    /// the build's clock in the sessions directory `sessions`, opened once; none where it can't
    /// be, which leaves each keep to open its own.
    fn clock(&self, sessions: &Path) -> Option<Arc<shikumi_stat::Clock>> {
        self.clock
            .get_or_init(|| clock_in(sessions).ok().map(Arc::new))
            .clone()
    }

    /// whether the worktree's sessions are on a memory filesystem, where a session's growth is
    /// memory the machine can only swap.
    pub(crate) fn sessions_in_memory(&self) -> bool {
        self.sessions
            .as_deref()
            .is_some_and(|sessions| shikumi_state::memory::in_memory_at(sessions) == Some(true))
    }

    /// makes the directories runs work in, once, before any unit starts.
    pub(crate) fn make_dirs(&self) -> io::Result<()> {
        for own in self.own.iter() {
            fs::create_dir_all(own)?;
        }
        match &self.sessions {
            Some(sessions) => fs::create_dir_all(sessions),
            None => Ok(()),
        }
    }

    /// a new directory of a run's own where `placement` puts runs, not yet made.
    fn own_dir(&self, placement: crate::owned::Placement) -> PathBuf {
        self.own.at(placement).join(crate::unique_name(""))
    }

    /// the sessions directory kept on the blocking pool after a build: what an older engine's
    /// runs left set aside, and [`bound`] after one that `ran` a unit. a build that ran none kept
    /// no slot, so it can't have taken the directory past its cap, and leaves the stat of every
    /// slot to the next build that does.
    pub(crate) async fn tidy(&self, ran: bool) -> io::Result<()> {
        let Some(sessions) = self.sessions.clone() else {
            return Ok(());
        };
        blocking(move || {
            let runs = sessions.join(RUNS);
            if runs.exists() {
                crate::aside::set_aside(&sessions, &runs)?;
            }
            if ran {
                bound(&sessions, SystemTime::now(), UNUSED, SLOTS)?;
            }
            Ok(())
        })
        .await
    }
}

/// sets aside the slots nothing took, copied or kept within `unused` of `now`, then, past `cap`,
/// the ones used longest ago, each under its key's lock, and removes its lock file. a slot whose
/// lock a run holds is in use, and stays. a slot's use is its stats file's time, which keeping
/// writes and copying touches. the bound doesn't depend on any one build's units, so selections
/// of different sizes, or packages of one worktree built apart, keep each other's sessions.
pub(crate) fn bound(
    sessions: &Path,
    now: SystemTime,
    unused: Duration,
    cap: usize,
) -> io::Result<usize> {
    let entries = match fs::read_dir(sessions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut slots = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_slot(&name) {
            continue;
        }
        let used = fs::metadata(entry.path().join(STATS))
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        slots.push((used, name));
    }
    slots.sort();
    let stale = slots
        .iter()
        .take_while(|(used, _)| now.duration_since(*used).unwrap_or_default() > unused)
        .count();
    let excess = stale.max(slots.len().saturating_sub(cap));
    let mut removed = 0;
    for (_, key) in &slots[..excess] {
        let Some(lock) = try_lock(sessions, key)? else {
            continue;
        };
        crate::aside::set_aside(sessions, &sessions.join(key))?;
        // a taker that opened the lock file before this removes it finds it gone once it holds the
        // lock, and opens the new one, so no two hold a key's slot at once.
        let _ = fs::remove_file(sessions.join(format!("{key}{LOCK}")));
        drop(lock);
        removed += 1;
    }
    Ok(removed)
}

/// whether `name`, in a sessions directory, is a key's slot, which is named by its key's hex.
pub(crate) fn is_slot(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// the lock over one key's slot, if no one holds it now, held until dropped. nothing takes two
/// keys' locks at once. a lock file removed with its slot while this opened it is no longer the
/// key's, so it opens the file at the path again until the one it holds is the one there.
fn try_lock(sessions: &Path, key: &str) -> io::Result<Option<File>> {
    let path = key_lock(sessions, key);
    loop {
        let Some(lock) = shikumi_state::lock::try_take(&path)? else {
            return Ok(None);
        };
        let held = lock.metadata()?.ino();
        match fs::metadata(&path) {
            Ok(there) if there.ino() == held => return Ok(Some(lock)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
}

/// the lock file of `key`'s slot among the worktree's `sessions`.
fn key_lock(sessions: &Path, key: &str) -> PathBuf {
    sessions.join(format!("{key}{LOCK}"))
}

/// every file and link under `dir`, relative to it, with the stat the walk took of it: what a
/// session's stats are recorded for.
pub(crate) fn files(dir: &Path) -> io::Result<Vec<(String, shikumi_stat::Stat)>> {
    let mut entries = Vec::new();
    walk(dir, Path::new(""), &mut entries)?;
    let mut files: Vec<(String, shikumi_stat::Stat)> = entries
        .into_iter()
        .map(|(rel, meta)| {
            (
                rel.to_string_lossy().into_owned(),
                shikumi_stat::Stat::of(&meta),
            )
        })
        .collect();
    files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(files)
}

/// the stats a kept session is checked against, in the slot `kept`: what makes a session written
/// after it was kept a miss, since rustc 1.99.0 loads whatever session directory it's given
/// without checking its contents (`rustc_incremental/src/persist/load.rs` checks only the compiler
/// and its options). they're shikumi-stat's stat cache, by its rule for a file changed in the tick
/// it was recorded in.
pub(crate) fn stats(kept: &Path) -> shikumi_stat::StatCache<shikumi_stat::Nothing> {
    shikumi_stat::StatCache::read(kept.join(STATS), SESSION)
}

/// records the stats of the session in `kept`, once `clock` has passed the last change to any of
/// its files, so none is recorded in the tick it changed in and needs hashing to be trusted.
pub(crate) fn record(
    kept: &Path,
    clock: &shikumi_stat::Clock,
) -> io::Result<Vec<(String, shikumi_stat::Stat)>> {
    let files = files(&kept.join(SESSION))?;
    record_listed(kept, clock, &files)?;
    Ok(files)
}

/// records `files`, the session in `kept` as its caller listed it with a stat of each, as
/// [`record`] does once it has listed them.
pub(crate) fn record_listed(
    kept: &Path,
    clock: &shikumi_stat::Clock,
    files: &[(String, shikumi_stat::Stat)],
) -> io::Result<()> {
    let latest = files
        .iter()
        .map(|(_, stat)| stat.changed())
        .max()
        .unwrap_or(i128::MIN);
    let mut cache = shikumi_stat::StatCache::<shikumi_stat::Nothing>::recording(
        kept.join(STATS),
        SESSION,
        clock,
        latest,
    );
    cache.record(&kept.join(SESSION), files)?;
    cache.write()
}

/// where a clock is read from in the sessions directory `sessions`.
pub(crate) fn clock_in(sessions: &Path) -> io::Result<shikumi_stat::Clock> {
    shikumi_stat::Clock::open(&sessions.join(CLOCK))
}

/// lists every entry under `top/rel` that isn't a directory into `out`, with what `lstat` said of
/// it, which is all its readers need, so none stats it again.
fn walk(top: &Path, rel: &Path, out: &mut Vec<(PathBuf, fs::Metadata)>) -> io::Result<()> {
    for entry in fs::read_dir(top.join(rel))? {
        let entry = entry?;
        let rel = rel.join(entry.file_name());
        let meta = entry.metadata()?;
        if meta.is_dir() {
            walk(top, &rel, out)?;
        } else {
            out.push((rel, meta));
        }
    }
    Ok(())
}

/// copies a tree, each file by [`copy`] and each link and directory as it is.
fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::symlink_metadata(&source)?;
        if meta.is_dir() {
            copy_tree(&source, &target)?;
        } else if meta.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
        } else {
            copy(&source, &target)?;
        }
    }
    Ok(())
}

/// a copy that shares the file's blocks where the filesystem can: `std::fs::copy` uses
/// `copy_file_range`, which Linux 5.18 and later make a reflink on btrfs and xfs
/// (`fs/read_write.c`, `vfs_copy_file_range`).
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to).map(drop)
}

/// what looking for the worktree's own session found.
enum Found {
    /// a session that checks out, with what its run read, if it recorded that, and its files,
    /// for a session worked in where it's kept rather than copied.
    Session(Option<String>, Seeded),
    /// none for the key.
    None,
    /// whatever the key has, held by another run, which leaves this one without it.
    Held,
    /// one that changed since it was kept, or couldn't be read, and is set aside now.
    Unusable(String),
}

/// checks the session kept in `slot`, whose lock the caller holds, for a run that works in it,
/// first giving back what a killed holder left there, and records what giving it back needs. a
/// session that doesn't check out, or can't be read, is set aside, so it costs one miss and one
/// warning, not one a build.
fn take(sessions: &Path, slot: &Path, reads: &Path) -> io::Result<Found> {
    if fs::symlink_metadata(slot.join(SEED)).is_ok() {
        give_back_slot(sessions, slot)?;
    }
    let session = slot.join(SESSION);
    if fs::symlink_metadata(&session).is_err() {
        return Ok(Found::None);
    }
    let listed = files(&session);
    let held = listed
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
        .and_then(|listed| stats(slot).holds(&session, listed));
    let usable = match held {
        Ok(true) => Ok(()),
        Ok(false) => Err("it changed since it was kept".to_owned()),
        Err(error) => Err(format!("checking it: {error}")),
    };
    if let Err(why) = usable {
        crate::aside::set_aside(sessions, slot)?;
        return Ok(Found::Unusable(why));
    }
    let seeded = Seeded::of(&listed?);
    let text = read_if_there(&session.join(reads))?;
    let at = reads.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "a reads file named in other than UTF-8",
        )
    })?;
    SeedRecord {
        sessions: finished(&session)?,
        reads: text.clone().map(|text| (at.to_owned(), text)),
    }
    .write(slot)?;
    Ok(Found::Session(text, seeded))
}

/// the finished rustc sessions in the incremental directory `session`, each by its path there.
fn finished(session: &Path) -> io::Result<Vec<String>> {
    let mut found: Vec<String> = sessions_in(session)?
        .into_iter()
        .filter_map(|(path, finished)| finished.then_some(path))
        .collect();
    found.sort_unstable();
    Ok(found)
}

/// the rustc sessions in the incremental directory `session`, each by its path there and whether
/// it's finished: rustc 1.99.0 keeps a crate's sessions in a directory of its own, each `s-` and
/// its stem, and one still being written ends in `-working` (`rustc_incremental/src/persist/fs.rs`).
fn sessions_in(session: &Path) -> io::Result<Vec<(String, bool)>> {
    let mut found = Vec::new();
    for crate_dir in fs::read_dir(session)? {
        let crate_dir = crate_dir?;
        if !crate_dir.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(crate_dir.path())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with("s-") && !name.ends_with(".lock") {
                let path = format!("{}/{name}", crate_dir.file_name().to_string_lossy());
                found.push((path, !name.ends_with("-working")));
            }
        }
    }
    Ok(found)
}

/// copies the slot for `key` into the run's own directory `run`, for a run that leaves no session
/// in its place, under the key's lock, so nothing works in the slot while it's copied; a key
/// another run holds has its session bound or about to be, and the run goes without it. the slot is
/// checked as it's copied, so the copy is of a session nothing wrote since it was kept.
fn copy_slot(sessions: &Path, key: &str, run: &Path, reads: &Path) -> io::Result<Found> {
    let Some(lock) = try_lock(sessions, key)? else {
        return Ok(Found::Held);
    };
    let slot = sessions.join(key);
    if fs::symlink_metadata(slot.join(SEED)).is_ok() {
        give_back_slot(sessions, &slot)?;
    }
    if fs::symlink_metadata(slot.join(SESSION)).is_err() {
        return Ok(Found::None);
    }
    let session = slot.join(SESSION);
    let copied = files(&session)
        .and_then(|listed| stats(&slot).holds(&session, &listed))
        .and_then(|held| {
            fs::create_dir_all(run)?;
            copy_tree(&session, &run.join(SESSION))?;
            Ok(held)
        });
    let usable = match copied {
        Ok(true) => Ok(()),
        Ok(false) => Err("it changed since it was kept".to_owned()),
        Err(error) => Err(format!("copying it: {error}")),
    };
    let found = match usable {
        Ok(()) => {
            // a copy is a use: the slot stays inside the bound while something copies it.
            if let Ok(file) = File::options().write(true).open(slot.join(STATS)) {
                let _ = file.set_modified(SystemTime::now());
            }
            let reads = read_if_there(&run.join(SESSION).join(reads))?;
            Found::Session(reads, Seeded::default())
        }
        Err(why) => {
            shikumi_tree::remove_tree(run)?;
            crate::aside::set_aside(sessions, &slot)?;
            // removed while held, as [`bound`] removes one, so a waiting taker opens it again.
            let _ = fs::remove_file(sessions.join(format!("{key}{LOCK}")));
            Found::Unusable(why)
        }
    };
    drop(lock);
    Ok(found)
}

/// the name a unit's snapshot is published under, from its output's, which a build's rooting
/// reads to tell its units' snapshots from the rest.
pub(crate) fn snapshot_name(output: &str) -> Result<StoreName, shikumi_derivation::PathError> {
    StoreName::new(format!("{output}-session"))
}

/// the snapshot names of a build's units, by their outputs.
pub(crate) fn snapshot_names<'a>(
    outputs: impl IntoIterator<Item = &'a StorePath>,
) -> std::collections::BTreeSet<StoreName> {
    outputs
        .into_iter()
        .filter_map(|output| snapshot_name(output.name()).ok())
        .collect()
}

/// how much of a snapshot's NAR is read at a time, and how many reads wait for the restore.
const CHUNK: usize = 1 << 20;
const CHUNKS_IN_FLIGHT: usize = 4;

/// the NAR's chunks as the blocking restore reads them, each sent back empty once read, so the
/// reading side refills the same few buffers.
struct Chunks {
    received: tokio::sync::mpsc::Receiver<Vec<u8>>,
    spent: tokio::sync::mpsc::Sender<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl io::Read for Chunks {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.received.blocking_recv() {
                Some(chunk) => {
                    let mut spent = std::mem::replace(&mut self.chunk, chunk);
                    spent.clear();
                    // a buffer the reading side has no room for is dropped, never waited on.
                    let _ = self.spent.try_send(spent);
                    self.at = 0;
                }
                None => return Ok(0),
            }
        }
        let count = buffer.len().min(self.chunk.len() - self.at);
        buffer[..count].copy_from_slice(&self.chunk[self.at..self.at + count]);
        self.at += count;
        Ok(count)
    }
}

/// where a run works and what it found there, worked out on the blocking pool: its key's slot,
/// held, when it keeps its session and no one else holds the key, and otherwise a directory of its
/// own, with the worktree's session copied in when it's to be had.
fn place(
    store: (&Option<PathBuf>, PathBuf),
    key: &str,
    reads: &Path,
    keeps: bool,
) -> io::Result<(Place, Option<io::Result<Found>>)> {
    let (sessions, own) = store;
    let Some(sessions) = sessions else {
        return Ok((Place::Own { dir: own }, None));
    };
    if !keeps {
        let found = copy_slot(sessions, key, &own, reads);
        return Ok((Place::Own { dir: own }, Some(found)));
    }
    let Some(lock) = try_lock(sessions, key)? else {
        return Ok((Place::Own { dir: own }, Some(Ok(Found::Held))));
    };
    let slot = sessions.join(key);
    let found = take(sessions, &slot, reads);
    // a slot a refused session was set aside from is made again, for the run to work in.
    if !slot.is_dir()
        && let Err(error) = in_dir(sessions, || fs::create_dir(&slot))
    {
        drop(lock);
        return Err(error);
    }
    Ok((Place::Slot { slot, lock }, Some(found)))
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// a run's warm directory for `warm`, where `session` says, beside the run where `placement`
    /// puts it. a run that seeds from its worktree's session and can't leave one to keep in its
    /// place seeds from a copy, so the worktree's session stays. a run that goes to disk works in
    /// its key's slot all the same, since the slot is bound into the run wherever its output is,
    /// so sessions keep their place in memory when outputs don't fit there. it never fails: when
    /// warm state can't be had at all, the unit runs without a warm directory and the build is
    /// told why. seeding is a step of `chain`'s sequence from `start`, the moment the caller took
    /// as the unit's work began, so what the caller does to ready the seed, such as asking the
    /// plan for `warm`, is inside the step rather than between spans.
    pub(crate) async fn seed<P: Plan>(
        &self,
        context: &Context<'_, P, T::Hold>,
        warm: Warm,
        (session, placement): (Session, crate::owned::Placement),
        chain: &mut Chain,
        start: Moment,
    ) -> Option<WarmDir> {
        let (keeps, placement) = match session {
            Session::Worktree { keeps } => (keeps, placement),
            Session::OnDisk => (false, crate::owned::Placement::Disk),
        };
        // a session that mustn't grow in memory is made where the build hands it to the owner, so
        // the build's end only passes it on, with no file work for each of a drained build's runs.
        let handing = (session == Session::OnDisk)
            .then(|| context.store.handing.clone())
            .flatten();
        let placed = {
            let (sessions, own) = (
                context.store.sessions.clone(),
                context.store.own_dir(placement),
            );
            let (key, reads) = (warm.key.to_hex(), warm.reads.clone());
            blocking(move || match handing {
                Some(handing) => {
                    let (dir, lock) = handing.handed_dir()?;
                    let (place, found) = place((&sessions, dir), &key, &reads, keeps)?;
                    let Place::Own { dir } = place else {
                        unreachable!("a run that keeps no session works in a directory of its own")
                    };
                    Ok((Place::Handed { dir, lock }, found))
                }
                None => place((&sessions, own), &key, &reads, keeps),
            })
            .await
        };
        let (place, found) = match placed {
            Ok(placed) => placed,
            Err(error) => {
                context.warn(format!(
                    "it runs without warm state: taking its key's slot: {error}"
                ));
                return None;
            }
        };
        let mut dir = WarmDir {
            place: Some(place),
            seed: Seed::Empty,
            seeded: Seeded::default(),
            warm,
            leftovers: context.leftovers.clone(),
        };
        match found {
            Some(Ok(Found::Session(Some(read), seeded))) => {
                match context.plan.suits(&dir.warm.env, &read) {
                    Ok(()) => {
                        dir.seed = if keeps { Seed::Own } else { Seed::OwnCopy };
                        dir.seeded = seeded;
                    }
                    Err(why) => {
                        context.warn(format!("its session wasn't seeded: {why}"));
                        self.clear(&dir, context).await;
                    }
                }
            }
            Some(Ok(Found::Session(None, _))) => {
                context.warn(
                    "its session wasn't seeded: its run recorded nothing of what its compile \
                     read, so it can't be checked against this build's"
                        .to_owned(),
                );
                self.clear(&dir, context).await;
            }
            Some(Ok(Found::Held)) => {
                context.warn(
                    "the worktree's session wasn't seeded: another run of its key holds it"
                        .to_owned(),
                );
            }
            Some(Ok(Found::Unusable(why))) => {
                context.warn(format!("the worktree's session wasn't seeded: {why}"));
            }
            Some(Ok(Found::None)) | None => {}
            Some(Err(error)) => {
                context.warn(format!("taking the worktree's session: {error}"));
                self.clear(&dir, context).await;
            }
        }
        if dir.seed == Seed::Empty && self.restore(&dir, context).await {
            dir.seed = Seed::Snapshot;
        }
        if dir.seed == Seed::Empty {
            let session = dir.session();
            if let Err(error) = blocking(move || fs::create_dir_all(&session)).await {
                context.warn(format!(
                    "it runs without warm state: making its directory: {error}"
                ));
                return None;
            }
        }
        context.counts.seeded(dir.seed);
        let end = context.trace.now();
        context.trace.step(
            chain,
            Step::IncrementalState,
            Some(context.unit),
            start,
            end,
        );
        Some(dir)
    }

    /// empties a warm directory a seed was refused for, so the run starts with nothing: a slot's
    /// session, which no seed record names once it's refused, goes aside whole, and a copy goes.
    async fn clear<P, H>(&self, dir: &WarmDir, context: &Context<'_, P, H>) {
        let slot = match dir.place() {
            Place::Slot { slot, .. } => Some(slot.clone()),
            Place::Own { .. } | Place::Handed { .. } => None,
        };
        let session = dir.session();
        let cleared = blocking(move || -> io::Result<()> {
            if fs::symlink_metadata(&session).is_err() {
                return Ok(());
            }
            match slot {
                Some(slot) => {
                    match fs::remove_file(slot.join(SEED)) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                        _ => {}
                    }
                    let sessions = slot.parent().expect("a slot is in its sessions directory");
                    crate::aside::set_aside(sessions, &session).map(drop)
                }
                None => shikumi_tree::remove_tree(&session),
            }
        })
        .await;
        if let Err(error) = cleared {
            context.warn(format!("clearing the session it refused: {error}"));
        }
    }

    /// restores the snapshot recorded for the directory's key into it, if one is recorded and
    /// suits the work's environment: from its file in the cache, leased for as long as it's read
    /// and hashed as it's restored against the hash its row records, or, for one the cache isn't
    /// home to, from the store, held first and read through the transport's reader, which holds
    /// it to the hash the store recorded. a snapshot that's gone, or whose bytes or shape are
    /// wrong, is forgotten; any other failure leaves it recorded. either way the unit goes on
    /// unseeded and the build says why.
    async fn restore<P: Plan>(&self, dir: &WarmDir, context: &Context<'_, P, T::Hold>) -> bool {
        let key = dir.warm.key;
        let (database, cache) = (self.database.clone(), context.cache.clone());
        let looked = blocking(move || {
            let Some(snapshot) = database.read(|read| read.snapshot(&key))? else {
                return Ok(None);
            };
            let leasing = crate::cache::Leasing::new(cache);
            let rows = leasing.read(&database, std::slice::from_ref(&snapshot.path))?;
            Ok::<_, EngineError>(Some(((leasing, rows), snapshot)))
        })
        .await;
        let (reading, snapshot) = match looked {
            Ok(Some(found)) => found,
            Ok(None) => return false,
            Err(error) => {
                context.warn(format!("looking up its snapshot: {error}"));
                return false;
            }
        };
        if let Err(why) = context.plan.suits(&dir.warm.env, &snapshot.reads) {
            context.warn(format!("its snapshot wasn't seeded: {why}"));
            return false;
        }
        let shown = self.dir.display(&snapshot.path);
        let restored = match reading.1.get(&snapshot.path).cloned() {
            Some(row) => {
                let (file, hash) = (row.copy(context.cache), row.nar_hash);
                let (run, session) = (dir.place().dir().to_owned(), dir.session());
                blocking(move || {
                    fs::create_dir_all(&run)?;
                    restore_file(&file, hash, &session)
                })
                .await
            }
            None => {
                let valid = match self
                    .store
                    .hold(context.hold, std::slice::from_ref(&snapshot.path))
                    .await
                {
                    Ok(valid) => valid,
                    Err(error) => {
                        context.warn(format!("holding its snapshot {shown}: {error}"));
                        return false;
                    }
                };
                if !valid.contains(&snapshot.path) {
                    self.forget(snapshot, context).await;
                    return false;
                }
                self.restore_nar(dir, &snapshot).await
            }
        };
        match restored {
            Ok(()) => return true,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::NotFound
                ) =>
            {
                context.warn(format!(
                    "the snapshot {shown} isn't what was recorded ({error}), so it's forgotten"
                ));
                self.forget(snapshot, context).await;
            }
            Err(error) => context.warn(format!(
                "the snapshot {shown} couldn't be restored: {error}"
            )),
        }
        let session = dir.session();
        if let Err(error) = blocking(move || shikumi_tree::remove_tree(&session)).await {
            context.warn(format!("clearing a snapshot it couldn't restore: {error}"));
        }
        false
    }

    async fn restore_nar(&self, dir: &WarmDir, snapshot: &Snapshot) -> io::Result<()> {
        let info = self
            .store
            .query_path_info(std::slice::from_ref(&snapshot.path))
            .await
            .map_err(io::Error::other)?
            .pop()
            .expect("one path asked, one answer");
        let mut nar = self.store.read_nar(&info);
        let (run, session) = (dir.place().dir().to_owned(), dir.session());
        // the transport reads asynchronously and restoring writes files, so the NAR crosses to
        // the blocking pool a chunk at a time, a few chunks in flight at most, in buffers reused.
        let (chunks, received) = tokio::sync::mpsc::channel::<Vec<u8>>(CHUNKS_IN_FLIGHT);
        let (spent, mut empties) = tokio::sync::mpsc::channel::<Vec<u8>>(CHUNKS_IN_FLIGHT + 1);
        let reading = async move {
            loop {
                let mut chunk = empties
                    .try_recv()
                    .unwrap_or_else(|_| Vec::with_capacity(CHUNK));
                while chunk.len() < CHUNK {
                    if nar.read_buf(&mut chunk).await? == 0 {
                        break;
                    }
                }
                let last = chunk.len() < CHUNK;
                if !chunk.is_empty() && chunks.send(chunk).await.is_err() {
                    // the restore stopped, and says why.
                    return Ok::<(), io::Error>(());
                }
                if last {
                    return Ok(());
                }
            }
        };
        let restoring = blocking(move || -> io::Result<()> {
            fs::create_dir_all(&run)?;
            let mut reader = Chunks {
                received,
                spent,
                chunk: Vec::new(),
                at: 0,
            };
            shikumi_derivation::restore(&mut reader, &session)?;
            io::copy(&mut reader, &mut io::sink())?;
            Ok(())
        });
        // the reading side reads to the stream's end, which is where the transport's reader checks
        // the hash the store recorded, and its verdict counts as much as the restore's.
        let (read, restored) = tokio::join!(reading, restoring);
        read.and(restored)
    }

    async fn forget<P, H>(&self, snapshot: Snapshot, context: &Context<'_, P, H>) {
        let forgotten = self
            .database
            .write_blocking(move |write| {
                write.forget_snapshot(&snapshot.key, &snapshot.path)?;
                write.forget_cached(std::slice::from_ref(&snapshot.path))
            })
            .await;
        if let Err(error) = forgotten {
            context.warn(format!("forgetting a snapshot: {error}"));
        }
    }

    /// gives a run's taken seed back to its worktree and lets go of its key, or removes the run's
    /// own directory: what a run that failed, or left nothing to keep, does.
    pub(crate) async fn give_back<P, H>(&self, context: &Context<'_, P, H>, mut dir: WarmDir) {
        let place = dir.take();
        if let Err(error) = blocking(move || place.finish()).await {
            context.warn(format!("giving its session back to the worktree: {error}"));
        }
    }

    /// what's done with a run's warm directory once its program succeeded: published to the store
    /// when its seed says so, then kept as the worktree's session for the key. a run that left
    /// nothing to keep, as one stopped part way through doesn't, gives back what it took instead.
    /// returns the snapshot published, if one was; a failure here is reported, never the build's.
    /// it's released by `chain`, the run's.
    pub(crate) async fn finish<P: Plan>(
        &self,
        context: &Context<'_, P, T::Hold>,
        dir: WarmDir,
        name: &StoreName,
        chain: &mut Chain,
    ) -> Option<StorePath> {
        let start = context.trace.now();
        let reads_file = dir.session().join(&dir.warm.reads);
        let read = blocking(move || read_if_there(&reads_file));
        let reads = match read.await {
            Ok(Some(reads)) => reads,
            Ok(None) => {
                self.give_back(context, dir).await;
                return None;
            }
            Err(error) => {
                context.warn(format!("reading what its session read: {error}"));
                self.give_back(context, dir).await;
                return None;
            }
        };
        // a publish and the keep after it are each a span of their own, the publish first, so a
        // build's end can be told apart into the two; a unit that publishes nothing has one.
        let (published, keeping) = match publishes(dir.seed) {
            Some(shareable) => {
                let published = match self.publish(context, &dir, reads, shareable, name).await {
                    Ok(path) => Some(path),
                    Err(error) => {
                        context.warn(format!("publishing its session: {error}"));
                        None
                    }
                };
                let end = context.trace.now();
                let unit = Some(context.unit);
                context
                    .trace
                    .step(chain, Step::IncrementalState, unit, start, end);
                (published, end)
            }
            None => (None, start),
        };
        self.keep(context, dir).await;
        let kept = context.trace.now();
        context.trace.step(
            chain,
            Step::IncrementalState,
            Some(context.unit),
            keeping,
            kept,
        );
        published
    }

    /// makes the run's session its worktree's for the key where it already is, in the key's slot,
    /// and lets go of the key, counting the work products it kept from its seed, as [`Seeded`]
    /// tells them. a run that worked in a directory of its own keeps nothing, and the directory
    /// goes.
    async fn keep<P, H>(&self, context: &Context<'_, P, H>, mut dir: WarmDir) {
        let Some(sessions) = context.store.sessions.clone() else {
            self.give_back(context, dir).await;
            return;
        };
        let (slot, lock) = match dir.take() {
            Place::Slot { slot, lock, .. } => (slot, lock),
            own @ (Place::Own { .. } | Place::Handed { .. }) => {
                if let Err(error) = blocking(move || own.finish()).await {
                    context.warn(format!("removing its directory: {error}"));
                }
                return;
            }
        };
        let seeded = std::mem::take(&mut dir.seeded);
        let clock = context.store.clock(&sessions);
        let kept = blocking(move || -> io::Result<usize> {
            match clock {
                Some(clock) => keep_slot(&slot, lock, &seeded, &clock),
                None => keep_slot(&slot, lock, &seeded, &clock_in(&sessions)?),
            }
        })
        .await;
        match kept {
            Ok(reused) => {
                context.counts.reused.fetch_add(reused, Ordering::Relaxed);
            }
            Err(error) => context.warn(format!("keeping its session: {error}")),
        }
    }

    /// publishes the session as its key's snapshot, in the cache, as [`cache_snapshot`] does.
    async fn publish<P: Plan>(
        &self,
        context: &Context<'_, P, T::Hold>,
        dir: &WarmDir,
        reads: String,
        shareable: Shareable,
        name: &StoreName,
    ) -> Result<StorePath, EngineError> {
        let _permit = context
            .store
            .publishing
            .acquire()
            .await
            .expect("the publishing semaphore is never closed");
        let session = dir.session();
        let snapshotting = Snapshotting {
            key: dir.warm.key,
            name: name.clone(),
            reads,
            shareable,
            seed: dir.seed,
        };
        let (cache, database, store_dir) = (
            context.cache.clone(),
            self.database.clone(),
            self.dir.clone(),
        );
        let (written, landed) = blocking(move || {
            let written = write_snapshot((&cache, &store_dir), snapshotting, &session)?;
            let times = written.times();
            Ok::<_, EngineError>((times, land_snapshots(&database, &cache, vec![written])?))
        })
        .await?;
        written.record(context.trace, Publisher::Build);
        landed.record(context.trace, Publisher::Build);
        let (path, _) = landed
            .paths
            .into_iter()
            .next()
            .expect("a batch of one lands one snapshot");
        Ok(path)
    }
}

/// a session to publish as its key's snapshot.
struct Snapshotting {
    key: Sha256,
    /// the name of the run's output, which the snapshot's name is made from.
    name: StoreName,
    reads: String,
    shareable: Shareable,
    /// what the run that left the session was seeded from, which its trace line says.
    seed: Seed,
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> EngineError {
    let path = path.to_owned();
    move |source| EngineError::Io { path, source }
}

/// a session's snapshot whose NAR is written, hashed and synced under a temporary name in the
/// cache's landing, not yet named or recorded: [`land_snapshots`] does both for a batch.
pub(crate) struct Written {
    /// the landing directory the temporary is in, held until it's named.
    writing: crate::cache::Writing,
    temporary: PathBuf,
    hash: Sha256,
    size: u64,
    path: StorePath,
    key: Sha256,
    reads: String,
    shareable: Shareable,
    times: WriteTimes,
}

/// how one snapshot's write went, for its trace line, kept apart from the [`Written`] its
/// landing takes.
#[derive(Debug, Clone)]
pub(crate) struct WriteTimes {
    name: StoreName,
    seed: Seed,
    bytes: u64,
    /// monotonic-clock readings around writing and hashing the NAR, and around syncing its file.
    write: (u64, u64),
    sync: (u64, u64),
}

impl Written {
    pub(crate) fn times(&self) -> WriteTimes {
        self.times.clone()
    }
}

impl WriteTimes {
    /// records the publish in `trace` as `by`'s, under its run's output's name, which is its
    /// unit's; a name that isn't a unit's, which no backend gives a run, records none.
    pub(crate) fn record(&self, trace: &Trace, by: Publisher) {
        if let Ok(unit) = UnitName::new(self.name.as_str()) {
            trace.publish(&unit, (self.seed, by, self.bytes), self.write, self.sync);
        }
    }
}

/// writes the NAR of the session at `session` into the cache's landing under a temporary name,
/// hashing it on the way, and syncs that file: what each of a batch's publishes does on its own,
/// side by side. it blocks.
fn write_snapshot(
    (cache, dir): (&shikumi_state::CacheDir, &shikumi_derivation::StoreDir),
    snapshotting: Snapshotting,
    session: &Path,
) -> Result<Written, EngineError> {
    let Snapshotting {
        key,
        name,
        reads,
        shareable,
        seed,
    } = snapshotting;
    cache.make().map_err(io_error(cache.root()))?;
    let writing = crate::cache::Writing::new(cache).map_err(io_error(&cache.landing()))?;
    let temporary = writing.join("snapshot");
    // the hash, the NAR's size, and the clock as the write began, as the sync began and as it
    // ended.
    let written = (|| -> io::Result<(Sha256, u64, [u64; 3])> {
        let writing_ns = shikumi_trace::monotonic_ns();
        // a session's NAR runs to hundreds of megabytes, which small writes make the kernel's
        // work, not the hash's.
        let out = io::BufWriter::with_capacity(1 << 20, File::create_new(&temporary)?);
        let mut hashing = shikumi_derivation::Hashing::new(out);
        shikumi_derivation::dump_into(session, &mut hashing)?;
        let (hash, size, out) = hashing.finish();
        let file = out.into_inner().map_err(io::IntoInnerError::into_error)?;
        let syncing_ns = shikumi_trace::monotonic_ns();
        file.sync_all()?;
        let synced_ns = shikumi_trace::monotonic_ns();
        Ok((hash, size, [writing_ns, syncing_ns, synced_ns]))
    })();
    let (hash, size, [writing_ns, syncing_ns, synced_ns]) = match written {
        Ok(written) => written,
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            return Err(io_error(session)(error));
        }
    };
    let snapshot_name = snapshot_name(name.as_str())
        .map_err(|error| EngineError::Plan(format!("a snapshot's name: {error}")))?;
    let path = dir
        .source_address(&snapshot_name, hash, References::default())
        .map_err(|error| EngineError::Plan(format!("a snapshot's address: {error}")))?
        .path()
        .clone();
    Ok(Written {
        writing,
        temporary,
        hash,
        size,
        path,
        key,
        reads,
        shareable,
        times: WriteTimes {
            name,
            seed,
            bytes: size,
            write: (writing_ns, syncing_ns),
            sync: (syncing_ns, synced_ns),
        },
    })
}

/// what [`land_snapshots`] landed: each snapshot's path and the NAR bytes it wrote, none where
/// the cache had it, in its batch's order, and how its two steps went, for its trace line.
pub(crate) struct Landed {
    pub(crate) paths: Vec<(StorePath, u64)>,
    /// monotonic-clock readings around syncing the cache's names, none where it named nothing,
    /// and around recording the batch, none where the batch was empty.
    names_sync: Option<(u64, u64)>,
    commit: Option<(u64, u64)>,
}

impl Landed {
    /// records the landing in `trace` as `by`'s; an empty batch, which records nothing, has no
    /// line.
    pub(crate) fn record(&self, trace: &Trace, by: Publisher) {
        if let Some(commit) = self.commit {
            let snapshots = u32::try_from(self.paths.len()).unwrap_or(u32::MAX);
            trace.landing((by, snapshots), self.names_sync, commit);
        }
    }
}

/// names each of `written` for its hash in the cache's disk tier, then syncs the names once, then
/// records every one in one transaction, each's cache row before its snapshot record, so a
/// recorded snapshot always has its file, synced by [`write_snapshot`] and named here. a snapshot
/// the cache holds already is recorded again for its key as it is. each one's path lock is held
/// until the batch is recorded. it blocks.
pub(crate) fn land_snapshots(
    database: &Database,
    cache: &shikumi_state::CacheDir,
    written: Vec<Written>,
) -> Result<Landed, EngineError> {
    let mut locks = Vec::with_capacity(written.len());
    let mut rows = Vec::new();
    let mut snapshots = Vec::with_capacity(written.len());
    let mut landed = Vec::with_capacity(written.len());
    for one in written {
        let lock = cache.lock(&one.path);
        locks.push(shikumi_state::lock::take(&lock, |_| {}).map_err(io_error(&lock))?);
        let named = cache.named(&one.path);
        let present = database
            .read(|read| read.cached(std::iter::once(&one.path)))?
            .remove(&one.path)
            .is_some_and(|row| row.stats.hold(&row.copy(cache)));
        let wrote = if present {
            fs::remove_file(&one.temporary).map_err(io_error(&one.temporary))?;
            0
        } else {
            crate::cache::put_named(&one.temporary, &named).map_err(io_error(&named))?;
            let stats = shikumi_state::CopyStats::of(&named).map_err(io_error(&named))?;
            rows.push(shikumi_state::Cached {
                path: one.path.clone(),
                kind: shikumi_state::CachedKind::Snapshot,
                nar_hash: one.hash,
                bytes: one.size,
                references: Vec::new(),
                stats,
                front: None,
            });
            one.size
        };
        drop(one.writing);
        snapshots.push(Snapshot {
            key: one.key,
            path: one.path.clone(),
            reads: one.reads,
            shareable: one.shareable,
        });
        landed.push((one.path, wrote));
    }
    let names_sync = match rows.is_empty() {
        true => None,
        false => {
            let start = shikumi_trace::monotonic_ns();
            crate::cache::sync_names(cache).map_err(io_error(&cache.names()))?;
            Some((start, shikumi_trace::monotonic_ns()))
        }
    };
    let commit = match snapshots.is_empty() {
        true => None,
        false => {
            let start = shikumi_trace::monotonic_ns();
            database.write(move |write| {
                write.record_cached(&rows)?;
                snapshots
                    .iter()
                    .try_for_each(|snapshot| write.record_snapshot(snapshot))
            })?;
            Some((start, shikumi_trace::monotonic_ns()))
        }
    };
    drop(locks);
    Ok(Landed {
        paths: landed,
        names_sync,
        commit,
    })
}

/// restores the NAR in the file `file` into `session`, hashing it as it's read: one whose bytes
/// don't give `hash` is refused with `InvalidData`, and what it restored is the caller's to clear.
fn restore_file(file: &Path, hash: Sha256, session: &Path) -> io::Result<()> {
    if crate::cache::restore_hashing(File::open(file)?, session)? != hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} doesn't give the hash it was recorded with",
                file.display()
            ),
        ));
    }
    Ok(())
}

/// makes the session in `slot` its worktree's for the key and lets the key go: removes the seed
/// record a run takes in the slot, records the session's stats, then lets go of `lock`. returns
/// the work products it kept from `seeded`, which the one walk that records the stats counts.
fn keep_slot(
    slot: &Path,
    lock: File,
    seeded: &Seeded,
    clock: &shikumi_stat::Clock,
) -> io::Result<usize> {
    match fs::remove_file(slot.join(SEED)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let files = record(slot, clock)?;
    drop(lock);
    Ok(files
        .iter()
        .filter(|(name, stat)| seeded.kept(name, stat))
        .count())
}

/// a finished run's keep, and its publish where its seed says so, handed to the worktree's ingest
/// owner with its lock, so the build returns without them. the lock's open file goes to the owner
/// across its exec. for a run in its key's slot it's the key's lock, so no other run takes the slot
/// in between; an owner killed before it keeps the slot leaves it as a killed run's keep does, with
/// the seed record a run takes in it, which the next holder of the key gives back first. for a run
/// that worked in a directory of its own on disk it's the lock of the directory's entry in
/// [`crate::layout::HANDED_SESSIONS`], and an owner killed before it publishes leaves the entry
/// to the next engine's sweep.
#[derive(Debug)]
pub struct HandedKeep {
    /// the key's slot, or the run's directory where it was handed.
    at: PathBuf,
    kind: KeepKind,
    lock: File,
    key: Sha256,
    /// the name of the run's output, which its snapshot's name is made from.
    name: StoreName,
    /// the file in the session that says what the run read, relative to it.
    reads: PathBuf,
    /// what the run was seeded from, which says whether and how its session is published.
    seed: Seed,
}

/// a [`HandedKeep`] on a command line: what a build writes for the owner it starts, and what the
/// owner reads back, one argument per field in the order [`KEEP_FIELDS`] gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepArgs {
    /// the descriptor the keep's lock is at in the process given the arguments.
    pub lock: std::os::fd::RawFd,
    /// the key's slot, or the run's directory where it was handed, as `kind` says.
    pub at: PathBuf,
    pub kind: KeepKind,
    pub key: Sha256,
    pub name: StoreName,
    pub reads: PathBuf,
    pub seed: Seed,
}

/// where a handed keep's session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepKind {
    /// in its key's slot, which the owner keeps it in.
    Slot,
    /// in a directory of the run's own, handed in [`crate::layout::HANDED_SESSIONS`], which the
    /// owner publishes from and removes.
    Own,
}

/// a field of [`KeepArgs`], by its place on the command line.
#[derive(Debug, Clone, Copy)]
enum KeepField {
    Lock,
    At,
    Kind,
    Key,
    Name,
    Reads,
    Seed,
}

const KEEP_FIELDS: [KeepField; 7] = [
    KeepField::Lock,
    KeepField::At,
    KeepField::Kind,
    KeepField::Key,
    KeepField::Name,
    KeepField::Reads,
    KeepField::Seed,
];

/// [`KeepArgs::kind`] as a word.
const KIND_WORDS: [(KeepKind, &str); 2] = [(KeepKind::Slot, "slot"), (KeepKind::Own, "handed")];

fn word_of<T: PartialEq>(words: &[(T, &'static str)], value: &T) -> &'static str {
    words
        .iter()
        .find(|(of, _)| of == value)
        .map(|(_, word)| *word)
        .expect("every value has a word")
}

fn value_of<T: Clone>(words: &[(T, &'static str)], word: &str) -> Option<T> {
    words
        .iter()
        .find(|(_, of)| *of == word)
        .map(|(value, _)| value.clone())
}

impl KeepArgs {
    pub fn to_args(&self) -> [std::ffi::OsString; HandedKeep::ARGS] {
        KEEP_FIELDS.map(|field| match field {
            KeepField::Lock => self.lock.to_string().into(),
            KeepField::At => self.at.clone().into_os_string(),
            KeepField::Kind => word_of(&KIND_WORDS, &self.kind).into(),
            KeepField::Key => self.key.to_hex().into(),
            KeepField::Name => self.name.as_str().into(),
            KeepField::Reads => self.reads.clone().into_os_string(),
            KeepField::Seed => self.seed.as_str().into(),
        })
    }

    pub fn parse(values: &[std::ffi::OsString]) -> Result<Self, EngineError> {
        let refused = |what: String| EngineError::Handed(format!("a handed keep's {what}"));
        let values: &[std::ffi::OsString; HandedKeep::ARGS] = values.try_into().map_err(|_| {
            refused(format!(
                "arguments: {} where it takes {}",
                values.len(),
                HandedKeep::ARGS
            ))
        })?;
        let text = |value: &std::ffi::OsString| {
            value
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| refused(format!("{}, which isn't UTF-8", value.to_string_lossy())))
        };
        let (mut lock, mut at, mut kind, mut key, mut name) = (None, None, None, None, None);
        let (mut reads, mut seed) = (None, None);
        for (field, value) in KEEP_FIELDS.iter().zip(values) {
            match field {
                KeepField::Lock => {
                    let parsed = text(value)?.parse();
                    lock = Some(parsed.map_err(|error| refused(format!("lock: {error}")))?);
                }
                KeepField::At => at = Some(PathBuf::from(value)),
                KeepField::Kind => {
                    let word = text(value)?;
                    let parsed = value_of(&KIND_WORDS, &word);
                    kind = Some(parsed.ok_or_else(|| refused(format!("kind, {word}")))?);
                }
                KeepField::Key => {
                    let parsed = Sha256::parse_hex(&text(value)?);
                    key = Some(parsed.map_err(|error| refused(format!("key: {error}")))?);
                }
                KeepField::Name => {
                    let parsed = StoreName::new(text(value)?);
                    name = Some(parsed.map_err(|error| refused(format!("name: {error}")))?);
                }
                KeepField::Reads => reads = Some(PathBuf::from(value)),
                KeepField::Seed => {
                    let word = text(value)?;
                    let parsed = Seed::ALL.iter().find(|seed| seed.as_str() == word);
                    seed = Some(*parsed.ok_or_else(|| refused(format!("seed, {word}")))?);
                }
            }
        }
        let every = "KEEP_FIELDS names every field once";
        Ok(Self {
            lock: lock.expect(every),
            at: at.expect(every),
            kind: kind.expect(every),
            key: key.expect(every),
            name: name.expect(every),
            reads: reads.expect(every),
            seed: seed.expect(every),
        })
    }
}

impl WarmDir {
    /// whether the run worked in its key's slot, whose keep a build can hand over.
    pub(crate) fn in_slot(&self) -> bool {
        matches!(self.place, Some(Place::Slot { .. }))
    }

    /// this run's keep and publish, taken out for the worktree's owner, which leaves the warm
    /// directory nothing to give back; none, and the directory as it was, when it isn't in its
    /// key's slot.
    pub(crate) fn hand(&mut self, name: &StoreName) -> Option<HandedKeep> {
        if !self.in_slot() {
            return None;
        }
        let Place::Slot { slot, lock, .. } = self.take() else {
            unreachable!("matched as a slot above")
        };
        Some(HandedKeep {
            at: slot,
            kind: KeepKind::Slot,
            lock,
            key: self.warm.key,
            name: name.clone(),
            reads: self.warm.reads.clone(),
            seed: self.seed,
        })
    }

    /// whether the run worked on its session where the build hands it to the owner, as a run
    /// that took [`Session::OnDisk`] does: a build hands that session to its owner to publish
    /// rather than dropping it.
    pub(crate) fn hands_own(&self) -> bool {
        matches!(self.place, Some(Place::Handed { .. }))
    }

    /// this run's session and its lock, as they are in [`crate::layout::HANDED_SESSIONS`], for
    /// the worktree's owner to publish after the build: shared where it started empty, local where
    /// it started from a seed. none, and the directory as it was, where the run isn't one
    /// [`Self::hands_own`] names. it moves values and touches no file.
    pub(crate) fn hand_own(&mut self, name: &StoreName) -> Option<HandedKeep> {
        if !self.hands_own() {
            return None;
        }
        let Place::Handed { dir, lock } = self.take() else {
            unreachable!("matched as a handed directory above")
        };
        Some(HandedKeep {
            at: dir,
            kind: KeepKind::Own,
            lock,
            key: self.warm.key,
            name: name.clone(),
            reads: self.warm.reads.clone(),
            seed: self.seed,
        })
    }
}

/// how a handed keep of `kind`, seeded from `seed`, is published, if it is: one in its key's
/// slot as its seed says, and one in a directory of the run's own always, since the build hands
/// it over for that, shared where it started empty and local where it started from a seed.
fn handed_publish(kind: KeepKind, seed: Seed) -> Option<Shareable> {
    match (kind, seed) {
        (KeepKind::Slot, seed) => publishes(seed),
        (KeepKind::Own, Seed::Empty) => Some(Shareable::Yes),
        (KeepKind::Own, Seed::Own | Seed::OwnCopy | Seed::Snapshot) => Some(Shareable::Local),
    }
}

impl HandedKeep {
    /// the name of the run's output, which its unit's spans go by in the owner's trace.
    pub(crate) fn name(&self) -> &StoreName {
        &self.name
    }

    /// how many command-line arguments [`HandedKeep::args`] gives.
    pub const ARGS: usize = KEEP_FIELDS.len();

    /// the lock file of the run's key, which the run's keep lets go; none for a session handed in
    /// a directory of the run's own.
    pub fn key_lock(&self) -> Option<PathBuf> {
        self.sessions()
            .map(|sessions| key_lock(sessions, &self.key.to_hex()))
    }

    /// the worktree's sessions directory the run's slot is in; none for a session handed in a
    /// directory of the run's own.
    pub fn sessions(&self) -> Option<&Path> {
        match self.kind {
            KeepKind::Slot => Some(
                self.at
                    .parent()
                    .expect("a slot is in its sessions directory"),
            ),
            KeepKind::Own => None,
        }
    }

    /// the keep's lock, which a process the caller starts has to inherit at the descriptor it's
    /// at here, which [`HandedKeep::args`] names.
    pub fn lock(&self) -> std::os::fd::BorrowedFd<'_> {
        std::os::fd::AsFd::as_fd(&self.lock)
    }

    /// the keep as command-line arguments, for a process that inherits its lock.
    pub fn args(&self) -> [std::ffi::OsString; Self::ARGS] {
        KeepArgs {
            lock: std::os::fd::AsRawFd::as_raw_fd(&self.lock),
            at: self.at.clone(),
            kind: self.kind,
            key: self.key,
            name: self.name.clone(),
            reads: self.reads.clone(),
            seed: self.seed,
        }
        .to_args()
    }

    /// the keep [`HandedKeep::args`] gave as `values`, adopting the descriptor they name as its
    /// lock.
    ///
    /// # Safety
    ///
    /// the descriptor `values` names has to be one this process owns and nothing else in it
    /// uses, as one a build left open for the owner it started is.
    pub unsafe fn from_args(values: &[std::ffi::OsString]) -> Result<Self, EngineError> {
        let KeepArgs {
            lock,
            at,
            kind,
            key,
            name,
            reads,
            seed,
        } = KeepArgs::parse(values)?;
        // SAFETY: the caller promises the descriptor is this process's and unused.
        let adopted = unsafe { crate::ingest::adopt(lock) };
        let lock = adopted.map_err(|error| {
            EngineError::Handed(format!(
                "a handed keep's lock at descriptor {lock}: {error}"
            ))
        })?;
        Ok(Self {
            at,
            kind,
            lock: File::from(lock),
            key,
            name,
            reads,
            seed,
        })
    }

    /// keeps the run's session in its key's slot, as a build's keep does, or gives the slot back
    /// for a run that left nothing saying what it read, and lets the key go; or, for a session
    /// handed in a directory of the run's own, takes the directory over for its publish. returns
    /// the work products the session kept from its seed, and its publish, if it publishes. it
    /// reads and writes the slot, so its caller runs it only where file work may run. `clock` is
    /// the sessions directory's, which a handed directory's keep doesn't read.
    pub(crate) fn keep(
        self,
        clock: Option<&shikumi_stat::Clock>,
    ) -> io::Result<(u64, Option<Publish>)> {
        let Self {
            at: slot,
            kind,
            lock,
            key,
            name,
            reads,
            seed,
        } = self;
        let publish = handed_publish(kind, seed);
        if kind == KeepKind::Own {
            // the directory goes as `handed` does, whether it's published or not.
            let handed = crate::workdir::Handed::adopt(slot, lock)?;
            let Some(reads) = read_if_there(&handed.dir.join(SESSION).join(&reads))? else {
                return Ok((0, None));
            };
            let publish = publish.map(|shareable| Publish {
                from: PublishFrom::Own(handed),
                key,
                name,
                reads,
                shareable,
                seed,
            });
            return Ok((0, publish));
        }
        let clock = clock.ok_or_else(|| {
            io::Error::other("a slot's keep has no clock of its sessions directory")
        })?;
        let sessions = slot.parent().expect("a slot is in its sessions directory");
        let Some(reads) = read_if_there(&slot.join(SESSION).join(&reads))? else {
            give_back_slot(sessions, &slot)?;
            drop(lock);
            return Ok((0, None));
        };
        // the stats the slot was last kept with are those of the session the run worked in.
        let seeded = if seed == Seed::Own {
            Seeded::from_kept(&stats(&slot))
        } else {
            Seeded::default()
        };
        let reused = keep_slot(&slot, lock, &seeded, clock)?;
        let publish = publish.map(|shareable| Publish {
            from: PublishFrom::Slot(slot),
            key,
            name,
            reads,
            shareable,
            seed,
        });
        Ok((u64::try_from(reused).unwrap_or(u64::MAX), publish))
    }
}

/// a session's publish, which the worktree's ingest owner makes after the build that ran it
/// returned.
#[derive(Debug)]
pub(crate) struct Publish {
    from: PublishFrom,
    key: Sha256,
    name: StoreName,
    reads: String,
    shareable: Shareable,
    seed: Seed,
}

/// where a publish's session is.
#[derive(Debug)]
enum PublishFrom {
    /// kept in its key's slot, which a later run of the key may take meanwhile.
    Slot(PathBuf),
    /// in a directory of a run's own the build handed the owner, which nothing else changes and
    /// which goes as this does, published or not.
    Own(crate::workdir::Handed),
}

impl Publish {
    /// the name of the run's output, as [`HandedKeep::name`] gives it.
    pub(crate) fn name(&self) -> &StoreName {
        &self.name
    }

    /// whether its session is in a directory of a run's own, which goes unpublished if the lane
    /// doesn't start it.
    pub(crate) fn is_own(&self) -> bool {
        matches!(self.from, PublishFrom::Own(_))
    }

    /// writes the session's snapshot as [`write_snapshot`] does, for [`land_snapshots`] to name and
    /// record with the rest of its batch: one kept in its slot under the key's lock, taken again
    /// and held while it's read, and only while the session holds to the stats its keep recorded,
    /// none where a run holds the key now, since its run keeps the slot after it; one in a run's
    /// own directory as it is, and the directory then goes. it blocks, as a step of the owner's
    /// upkeep lane.
    pub(crate) fn write(
        self,
        (cache, dir): (&shikumi_state::CacheDir, &shikumi_derivation::StoreDir),
    ) -> Result<Option<Written>, EngineError> {
        let snapshotting = Snapshotting {
            key: self.key,
            name: self.name,
            reads: self.reads,
            shareable: self.shareable,
            seed: self.seed,
        };
        match self.from {
            PublishFrom::Slot(slot) => {
                let sessions = slot
                    .parent()
                    .expect("a slot is in its sessions directory")
                    .to_owned();
                let session = slot.join(SESSION);
                let Some(lock) =
                    try_lock(&sessions, &self.key.to_hex()).map_err(io_error(&sessions))?
                else {
                    return Ok(None);
                };
                let holds = files(&session)
                    .and_then(|listed| stats(&slot).holds(&session, &listed))
                    .map_err(io_error(&session))?;
                if !holds {
                    return Err(io_error(&session)(io::Error::other(
                        "its session changed since it was kept",
                    )));
                }
                let written = write_snapshot((cache, dir), snapshotting, &session);
                drop(lock);
                written.map(Some)
            }
            PublishFrom::Own(handed) => {
                let session = handed.dir.join(SESSION);
                write_snapshot((cache, dir), snapshotting, &session).map(Some)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use shikumi_testing::runtime;

    use super::*;

    /// the cores a test's warm store is given, whatever the machine has.
    const FOUR: std::num::NonZeroUsize = std::num::NonZeroUsize::new(4).unwrap();

    /// a plan of one unit that's never asked for an action.
    struct Seeding {
        units: Vec<crate::Unit>,
    }

    impl Plan for Seeding {
        fn units(&self) -> &[crate::Unit] {
            &self.units
        }

        fn action(
            &self,
            _unit: usize,
            _inputs: &[StorePath],
        ) -> Result<shikumi_action::Action, String> {
            Err("seeding asks for no action".to_owned())
        }
    }

    // a unit's seeding is timed from the start its caller stamped as the unit's work began, so
    // what the caller did before asking, planted here as a pause, is inside the step and not
    // between spans.
    #[test]
    fn seeding_starts_at_the_start_its_caller_stamped() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(shikumi_transport::MemoryStore::default());
        let config = crate::Config {
            dir: store.dir().clone(),
            work_dir: crate::WorkPlace::on_disk(directory.path().join("work")),
            slots: std::num::NonZeroUsize::MIN,
            cores: FOUR,
            choice: crate::Choice::Derivations,
            cache: crate::Cache {
                dir: shikumi_state::CacheDir::new(directory.path().join("cache")),
                handed: crate::WorkPlace::on_disk(directory.path().join("handed")),
            },
            sessions: None,
            machine: None,
        };
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let plan = Seeding {
            units: vec![crate::Unit {
                name: "seeded".to_owned(),
                inputs: Vec::new(),
            }],
        };
        let warm_store = WarmStore::new(None, directory.path().join("own"), FOUR);
        let unit = UnitName::new("seeded").unwrap();
        let trace = Trace::start();
        let (warnings, leftovers, counts) =
            (Mutex::new(Vec::new()), Leftovers::new(), Counts::default());
        let hold = shikumi_transport::MemoryHold::default();
        let stamped = runtime().block_on(async {
            let (engine, _) = crate::Engine::new(store, database, config).await.unwrap();
            let context = Context {
                store: &warm_store,
                plan: &plan,
                hold: &hold,
                unit: &unit,
                trace: &trace,
                warnings: &warnings,
                leftovers: &leftovers,
                counts: &counts,
                cache: &engine.core.cache.dir,
            };
            let warm = Warm {
                key: Sha256::from_bytes([0x5d; 32]),
                bound_at: PathBuf::from("/build/incremental"),
                reads: PathBuf::from("reads"),
                env: std::collections::BTreeMap::new(),
            };
            let stamped = trace.now();
            tokio::time::sleep(Duration::from_millis(20)).await;
            let mut chain = Chain::start();
            let seeded = engine
                .core
                .seed(
                    &context,
                    warm,
                    (
                        Session::Worktree { keeps: true },
                        crate::owned::Placement::Work,
                    ),
                    &mut chain,
                    stamped,
                )
                .await;
            assert!(seeded.is_some(), "seeding failed: {warnings:?}");
            stamped.ns()
        });
        let finished = trace.finish().unwrap();
        let starts: Vec<u64> = finished
            .spans
            .iter()
            .filter(|span| span.step() == Step::IncrementalState)
            .map(|span| span.start_ns())
            .collect();
        assert_eq!(
            starts,
            [stamped - finished.header.started_at_monotonic_ns],
            "seeding didn't start where its caller stamped the unit's work"
        );
    }

    /// [`super::record`], timed by a clock beside `kept`, as a build's keep is by its own.
    fn record(kept: &Path) -> io::Result<()> {
        super::record(kept, &clock_in(kept.parent().unwrap())?).map(drop)
    }

    // a drained run's session is in the handed sessions from its seed, with its lock beside it, so
    // handing it to the owner at the build's end moves values and does no file work: a handed
    // sessions directory nothing may write into still takes the hand-over, and the session is
    // where the run worked on it.
    #[test]
    fn a_drained_run_s_hand_over_at_the_build_s_end_does_no_file_work() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(shikumi_transport::MemoryStore::default());
        let config = crate::Config {
            dir: store.dir().clone(),
            work_dir: crate::WorkPlace::on_disk(directory.path().join("work")),
            slots: std::num::NonZeroUsize::MIN,
            cores: FOUR,
            choice: crate::Choice::Derivations,
            cache: crate::Cache {
                dir: shikumi_state::CacheDir::new(directory.path().join("cache")),
                handed: crate::WorkPlace::on_disk(directory.path().join("handed")),
            },
            sessions: None,
            machine: None,
        };
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let plan = Seeding {
            units: vec![crate::Unit {
                name: "drained".to_owned(),
                inputs: Vec::new(),
            }],
        };
        let root = directory.path().join("work-root");
        fs::create_dir_all(&root).unwrap();
        let work = crate::workdir::WorkDir::claim_in(&root).unwrap();
        let mut warm_store = WarmStore::new(None, directory.path().join("own"), FOUR);
        warm_store.work_in(crate::WorkPlace::on_disk(work.own("warm")), work.clone());
        warm_store.make_dirs().unwrap();
        let unit = UnitName::new("drained").unwrap();
        let trace = Trace::start();
        let (warnings, leftovers, counts) =
            (Mutex::new(Vec::new()), Leftovers::new(), Counts::default());
        let hold = shikumi_transport::MemoryHold::default();
        let handed = root.join(crate::layout::HANDED_SESSIONS);
        runtime().block_on(async {
            let (engine, _) = crate::Engine::new(store, database, config).await.unwrap();
            let context = Context {
                store: &warm_store,
                plan: &plan,
                hold: &hold,
                unit: &unit,
                trace: &trace,
                warnings: &warnings,
                leftovers: &leftovers,
                counts: &counts,
                cache: &engine.core.cache.dir,
            };
            let warm = Warm {
                key: Sha256::from_bytes([0x5e; 32]),
                bound_at: PathBuf::from("/build/incremental"),
                reads: PathBuf::from("reads"),
                env: std::collections::BTreeMap::new(),
            };
            let mut dir = engine
                .core
                .seed(
                    &context,
                    warm,
                    (Session::OnDisk, crate::owned::Placement::Disk),
                    &mut Chain::start(),
                    trace.now(),
                )
                .await
                .unwrap_or_else(|| panic!("seeding failed: {warnings:?}"));
            let session = dir.session();
            fs::create_dir_all(&handed).unwrap();
            fs::set_permissions(&handed, fs::Permissions::from_mode(0o555)).unwrap();
            let keep = dir.hand_own(&StoreName::new("out".to_owned()).unwrap());
            fs::set_permissions(&handed, fs::Permissions::from_mode(0o755)).unwrap();
            let keep = keep.expect("the drained run had no session to hand over");
            assert_eq!(
                keep.at.join(SESSION),
                session,
                "the session moved as it was handed over"
            );
        });
    }

    // a kept session checks out until something writes it: a file changed, even to the same
    // size, a file added and a file removed each make it a miss.
    #[test]
    fn a_session_written_since_it_was_kept_no_longer_checks_out() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("kept");
        let graph = kept.join(SESSION).join("crate/dep-graph.bin");
        let fresh = || {
            let _ = shikumi_tree::remove_tree(&kept);
            fs::create_dir_all(kept.join(SESSION).join("crate")).unwrap();
            fs::write(&graph, "graph").unwrap();
            fs::write(kept.join(SESSION).join("crate/query-cache.bin"), "cache").unwrap();
            record(&kept).unwrap();
            assert!(
                checked(&kept).unwrap(),
                "a session checked out as it was kept"
            );
        };
        fresh();
        fs::write(&graph, "grapH").unwrap();
        assert!(!checked(&kept).unwrap(), "a changed file checked out");
        fresh();
        fs::write(kept.join(SESSION).join("crate/extra"), "").unwrap();
        assert!(!checked(&kept).unwrap(), "an added file checked out");
        fresh();
        fs::remove_file(kept.join(SESSION).join("crate/query-cache.bin")).unwrap();
        assert!(!checked(&kept).unwrap(), "a removed file checked out");
    }

    // a session kept in another boot is a miss: an unclean end may have torn its files without
    // changing their stats, since nothing kept is synced.
    #[test]
    fn a_session_kept_in_another_boot_no_longer_checks_out() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("kept");
        fs::create_dir_all(kept.join(SESSION).join("crate")).unwrap();
        fs::write(kept.join(SESSION).join("crate/dep-graph.bin"), "graph").unwrap();
        record(&kept).unwrap();
        assert!(
            checked(&kept).unwrap(),
            "a session didn't check out as kept"
        );
        let stats = kept.join(STATS);
        let mut written: serde_json::Value =
            serde_json::from_slice(&fs::read(&stats).unwrap()).unwrap();
        assert!(
            written
                .get("boot")
                .is_some_and(serde_json::Value::is_string),
            "a kept session's stats don't name the boot they were kept in"
        );
        written["boot"] = serde_json::Value::from("another boot");
        fs::write(&stats, serde_json::to_vec(&written).unwrap()).unwrap();
        assert!(
            !checked(&kept).unwrap(),
            "another boot's session checked out"
        );
    }

    /// whether a kept slot's session is as it was when its stats were recorded.
    fn checked(kept: &Path) -> io::Result<bool> {
        let session = kept.join(SESSION);
        stats(kept).holds(&session, &files(&session)?)
    }

    // a seed's record reads back as it was written, with a reads file whose text holds newlines and
    // without one, and one a crash cut short reads as cut short, never as another seed.
    #[test]
    fn a_seed_record_reads_back_whole_or_as_torn() {
        let directory = tempfile::tempdir().unwrap();
        for record in [
            SeedRecord {
                sessions: vec!["c-0/s-1-2-3".to_owned(), "c-0/s-4-5-6".to_owned()],
                reads: Some(("env-reads".to_owned(), "A=1\nB\n".to_owned())),
            },
            SeedRecord {
                sessions: Vec::new(),
                reads: None,
            },
        ] {
            record.write(directory.path()).unwrap();
            assert_eq!(SeedRecord::read(directory.path()).unwrap(), Some(record));
        }
        let whole = fs::read_to_string(directory.path().join(SEED)).unwrap();
        fs::write(directory.path().join(SEED), &whole[..whole.len() - 1]).unwrap();
        let torn = SeedRecord::read(directory.path()).unwrap_err();
        assert_eq!(torn.kind(), io::ErrorKind::InvalidData);
        fs::remove_file(directory.path().join(SEED)).unwrap();
        assert_eq!(SeedRecord::read(directory.path()).unwrap(), None);
    }

    /// a slot for `key` as a keep leaves one, holding `state`.
    fn slot(sessions: &Path, key: &str, state: &str) {
        let slot = sessions.join(key);
        fs::create_dir_all(slot.join(SESSION)).unwrap();
        fs::write(slot.join(SESSION).join("state"), state).unwrap();
        record(&slot).unwrap();
    }

    /// holds `key`'s lock from another process until the returned child is killed: the shell
    /// takes the lock on a descriptor of its own and becomes `sleep`, so the one process holds it.
    fn held_elsewhere(sessions: &Path, key: &str) -> std::process::Child {
        let lock = sessions.join(format!("{key}{LOCK}"));
        fs::create_dir_all(sessions).unwrap();
        let busybox = shikumi_testing::busybox();
        let holder = std::process::Command::new(&busybox)
            .args([
                "sh",
                "-c",
                r#"exec 9>"$1"; "$0" flock -x 9; exec "$0" sleep 60"#,
            ])
            .arg(&busybox)
            .arg(&lock)
            .spawn()
            .unwrap();
        let held = (0..500).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            matches!(try_lock(sessions, key), Ok(None))
        });
        assert!(held, "the child never took the key's lock");
        holder
    }

    // a run that fails leaves the session it took as rustc leaves one, the seed's finished session
    // as it was and a working one beside it, its reads file removed as the builder removes it, and
    // gives it back with that file: it seeds the next run, which reads the seed's bytes, while a
    // file written after it was given back is still a miss. one where rustc finished a session of
    // its own isn't the seed any more, and goes.
    #[test]
    fn a_session_given_back_after_a_failed_run_seeds_the_next_and_a_later_write_is_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let key = Sha256::from_bytes([2; 32]).to_hex();
        let held = sessions.join(&key);
        slot(&sessions, &key, "seed");
        let kept = held.join(SESSION);
        fs::create_dir_all(kept.join("krate/s-old")).unwrap();
        fs::write(kept.join("krate/s-old/query"), "old").unwrap();
        fs::write(kept.join("reads"), "env").unwrap();
        record(&held).unwrap();
        let reads = Path::new("reads");
        let lock = try_lock(&sessions, &key).unwrap().unwrap();
        let found = take(&sessions, &held, reads).unwrap();
        assert!(matches!(found, Found::Session(Some(_), ref seeded) if !seeded.is_empty()));
        fs::remove_file(kept.join("reads")).unwrap();
        let working = kept.join("krate/s-new-working");
        fs::create_dir_all(&working).unwrap();
        fs::hard_link(kept.join("krate/s-old/query"), working.join("query")).unwrap();
        fs::write(working.join("partial"), "half").unwrap();
        give_back_slot(&sessions, &held).unwrap();
        drop(lock);
        assert!(!held.join(SEED).exists(), "the seed record stayed");
        let lock = try_lock(&sessions, &key).unwrap().unwrap();
        let found = take(&sessions, &held, reads).unwrap();
        assert!(
            matches!(found, Found::Session(Some(ref read), _) if read == "env"),
            "a session given back after a failed run didn't seed the next with its reads"
        );
        assert_eq!(fs::read_to_string(kept.join("state")).unwrap(), "seed");
        give_back_slot(&sessions, &held).unwrap();
        fs::write(kept.join("state"), "written").unwrap();
        let found = take(&sessions, &held, reads).unwrap();
        assert!(
            matches!(found, Found::Unusable(_)),
            "a session written after it was given back seeded a run"
        );
        slot(&sessions, &key, "seed");
        take(&sessions, &held, reads).unwrap();
        fs::create_dir_all(kept.join("krate/s-new")).unwrap();
        give_back_slot(&sessions, &held).unwrap();
        drop(lock);
        assert!(
            !held.exists(),
            "a session rustc finished in a failed run was given back as the seed"
        );
    }

    // a holder killed with the session in its slot left its seed record there: the next holder
    // gives the session back as the killed run's finish would have before it takes it, so it
    // seeds as the worktree's session.
    #[test]
    fn the_next_holder_gives_back_what_a_killed_holder_left_in_its_slot() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let key = Sha256::from_bytes([1; 32]).to_hex();
        let held = sessions.join(&key);
        slot(&sessions, &key, "seed");
        fs::write(held.join(SESSION).join("reads"), "env").unwrap();
        record(&held).unwrap();
        let reads = Path::new("reads");
        let lock = try_lock(&sessions, &key).unwrap().unwrap();
        take(&sessions, &held, reads).unwrap();
        fs::remove_file(held.join(SESSION).join("reads")).unwrap();
        drop(lock);
        let _lock = try_lock(&sessions, &key).unwrap().unwrap();
        let found = take(&sessions, &held, reads).unwrap();
        assert!(
            matches!(found, Found::Session(Some(ref read), _) if read == "env"),
            "a killed holder's session didn't seed the next run as given back"
        );
    }

    // a key another run holds is that run's whatever its process looks like from here: a run
    // that keeps its session goes to a directory of its own, a copy goes without the session, and
    // the bound leaves the slot, until the holder ends.
    #[test]
    fn a_key_another_run_holds_is_passed_over() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let key = Sha256::from_bytes([4; 32]).to_hex();
        slot(&sessions, &key, "s");
        let mut holder = held_elsewhere(&sessions, &key);
        let reads = Path::new("reads");
        let own = directory.path().join("own").join("0");
        let (placed, found) =
            place((&Some(sessions.clone()), own.clone()), &key, reads, true).unwrap();
        assert!(matches!(placed, Place::Own { .. }));
        assert!(matches!(found, Some(Ok(Found::Held))));
        let copied = copy_slot(&sessions, &key, &own, reads).unwrap();
        assert!(matches!(copied, Found::Held) && !own.exists());
        assert_eq!(
            bound(&sessions, SystemTime::now(), Duration::ZERO, 0).unwrap(),
            0
        );
        assert!(sessions.join(&key).exists());
        holder.kill().unwrap();
        holder.wait().unwrap();
        let (placed, found) = place((&Some(sessions.clone()), own), &key, reads, true).unwrap();
        assert!(matches!(placed, Place::Slot { .. }));
        assert!(matches!(found, Some(Ok(Found::Session(..)))));
    }

    // slots nothing used for longer than the bound's age go whatever their number, and past the
    // cap the ones used longest ago go too; the bound reads no build's size.
    #[test]
    fn slots_go_by_their_last_use_not_by_a_build_s_size() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let keys: Vec<String> = (0..4u8)
            .map(|n| Sha256::from_bytes([n; 32]).to_hex())
            .collect();
        let now = SystemTime::now();
        for (age, key) in keys.iter().enumerate() {
            slot(&sessions, key, "s");
            let used = now - Duration::from_secs(60 * (4 - age as u64));
            File::options()
                .write(true)
                .open(sessions.join(key).join(STATS))
                .unwrap()
                .set_modified(used)
                .unwrap();
        }
        assert_eq!(
            bound(&sessions, now, Duration::from_secs(3600), 8).unwrap(),
            0
        );
        assert_eq!(
            bound(&sessions, now, Duration::from_secs(150), 8).unwrap(),
            2
        );
        assert_eq!(
            bound(&sessions, now, Duration::from_secs(3600), 1).unwrap(),
            1
        );
        let left: Vec<bool> = keys.iter().map(|key| sessions.join(key).exists()).collect();
        assert_eq!(left, [false, false, false, true]);
        assert!(!sessions.join(format!("{}{LOCK}", keys[0])).exists());
    }

    // a build that ran no unit leaves even a slot past the bound's age for the next build that
    // runs one, which removes it.
    #[test]
    fn only_a_build_that_ran_a_unit_bounds_the_slots() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let key = Sha256::from_bytes([7; 32]).to_hex();
        slot(&sessions, &key, "s");
        File::options()
            .write(true)
            .open(sessions.join(&key).join(STATS))
            .unwrap()
            .set_modified(SystemTime::now() - UNUSED - Duration::from_secs(60))
            .unwrap();
        let warm = WarmStore::new(
            Some(sessions.clone()),
            directory.path().join("scratch"),
            FOUR,
        );
        runtime().block_on(warm.tidy(false)).unwrap();
        assert!(sessions.join(&key).exists());
        runtime().block_on(warm.tidy(true)).unwrap();
        assert!(!sessions.join(&key).exists());
    }

    // a slot that changed, or can't be read, is a miss with a reason, and it's gone afterwards, so
    // it never fails a build and warns once: on the path that works in it and the one that copies
    // it.
    #[test]
    fn an_unusable_slot_is_a_miss_once_on_either_path() {
        for keeps in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let sessions = directory.path().join("sessions");
            let key = Sha256::from_bytes([2; 32]).to_hex();
            let reads = Path::new("reads");
            let found = |own: &str| {
                let own = directory.path().join(own);
                let (place, found) =
                    place((&Some(sessions.clone()), own), &key, reads, keeps).unwrap();
                drop(place);
                found.unwrap().unwrap()
            };
            slot(&sessions, &key, "s");
            fs::write(sessions.join(&key).join(SESSION).join("state"), "changed").unwrap();
            assert!(matches!(found("a"), Found::Unusable(_)), "keeps {keeps}");
            assert!(!sessions.join(&key).join(SESSION).exists(), "keeps {keeps}");
            assert!(matches!(found("b"), Found::None), "keeps {keeps}");
            // stats that don't read are unusable too, not an error.
            slot(&sessions, &key, "s");
            fs::write(sessions.join(&key).join(STATS), [0xff, 0xfe]).unwrap();
            assert!(matches!(found("c"), Found::Unusable(_)), "keeps {keeps}");
        }
    }

    // two engines in one process never make the same directory of a run's own.
    #[test]
    fn two_engines_in_one_process_never_share_a_run_directory() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let (a, b) = (
            WarmStore::new(Some(sessions.clone()), directory.path().join("a"), FOUR),
            WarmStore::new(Some(sessions), directory.path().join("a"), FOUR),
        );
        let work = crate::owned::Placement::Work;
        assert_ne!(a.own_dir(work), b.own_dir(work));
    }

    // every seed publishes and keeps by one rule each.
    #[test]
    fn only_a_run_without_its_worktrees_session_publishes() {
        assert_eq!(publishes(Seed::Empty), Some(Shareable::Yes));
        assert_eq!(publishes(Seed::Snapshot), Some(Shareable::Local));
        assert_eq!(publishes(Seed::Own), None);
        assert_eq!(publishes(Seed::OwnCopy), None);
    }

    // a handed keep publishes by its kind and seed: one in its key's slot as its seed says, and
    // one in a directory of the run's own always, shared from an empty start and local from any
    // seed. the table is every kind and seed.
    #[test]
    fn a_handed_keep_publishes_by_its_kind_and_seed() {
        use Shareable::{Local, Yes};
        let table = [
            (KeepKind::Slot, Seed::Own, None),
            (KeepKind::Slot, Seed::OwnCopy, None),
            (KeepKind::Slot, Seed::Snapshot, Some(Local)),
            (KeepKind::Slot, Seed::Empty, Some(Yes)),
            (KeepKind::Own, Seed::Own, Some(Local)),
            (KeepKind::Own, Seed::OwnCopy, Some(Local)),
            (KeepKind::Own, Seed::Snapshot, Some(Local)),
            (KeepKind::Own, Seed::Empty, Some(Yes)),
        ];
        for (kind, seed, publish) in table {
            assert_eq!(handed_publish(kind, seed), publish, "{kind:?} {seed}");
        }
    }

    /// a keep of `kind` in `directory` whose lock is a file there, opened inheritable, as one a
    /// build left open across its exec is in the owner it started.
    fn inherited_keep(directory: &Path, kind: KeepKind, seed: Seed) -> HandedKeep {
        let opened = File::create(directory.join("key.lock")).unwrap();
        // SAFETY: F_DUPFD copies the open descriptor to a new one without close-on-exec.
        let copy =
            unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&opened), libc::F_DUPFD, 0) };
        assert!(copy >= 0, "{}", io::Error::last_os_error());
        // SAFETY: fcntl just opened `copy` for the test, and nothing else owns it.
        let lock = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(copy) };
        HandedKeep {
            at: directory.join(format!("{:064x}", 1)),
            kind,
            lock,
            key: Sha256::from_bytes([1; 32]),
            name: StoreName::new("out".to_owned()).unwrap(),
            reads: PathBuf::from("reads"),
            seed,
        }
    }

    /// the arguments `keep` gives, with its lock's descriptor left open for whoever reads them.
    fn handed_args(keep: HandedKeep) -> [std::ffi::OsString; HandedKeep::ARGS] {
        let args = keep.args();
        let _ = std::os::fd::IntoRawFd::into_raw_fd(keep.lock);
        args
    }

    // a keep reaches its owner as a command line, which the build writes and the owner reads by
    // one table: whatever each field holds, the owner reads the keep the build handed, and a
    // command line one argument short is refused rather than read into the wrong fields.
    #[test]
    fn a_handed_keep_reads_back_as_the_keep_it_was_written_from() {
        let directory = tempfile::tempdir().unwrap();
        for kind in [KeepKind::Slot, KeepKind::Own] {
            for &seed in Seed::ALL {
                let keep = inherited_keep(directory.path(), kind, seed);
                let (at, key, name, reads) = (
                    keep.at.clone(),
                    keep.key,
                    keep.name.clone(),
                    keep.reads.clone(),
                );
                let args = handed_args(keep);
                let written = KeepArgs::parse(&args).unwrap();
                assert_eq!(written.to_args(), args);
                // SAFETY: `handed_args` let go of the lock's descriptor for this read.
                let read = unsafe { HandedKeep::from_args(&args) }.unwrap();
                assert_eq!(
                    (
                        read.at, read.kind, read.key, read.name, read.reads, read.seed
                    ),
                    (at, kind, key, name, reads, seed)
                );
                assert!(matches!(
                    KeepArgs::parse(&args[1..]),
                    Err(EngineError::Handed(_))
                ));
            }
        }
    }

    // the owner adopts a key's lock the build left open across its exec, and a program the owner
    // starts must not inherit it: it would hold the key past the owner's own end.
    #[test]
    fn an_adopted_lock_closes_across_the_owner_s_own_execs() {
        let directory = tempfile::tempdir().unwrap();
        let args = handed_args(inherited_keep(directory.path(), KeepKind::Slot, Seed::Own));
        // SAFETY: `handed_args` let go of the lock's descriptor for this read.
        let keep = unsafe { HandedKeep::from_args(&args) }.unwrap();
        // SAFETY: F_GETFD only reads the flags of the keep's open lock.
        let flags =
            unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&keep.lock()), libc::F_GETFD) };
        assert!(flags >= 0, "{}", io::Error::last_os_error());
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "the adopted lock stays open across the owner's execs"
        );
    }
}
