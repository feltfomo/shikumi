//! the owned sandbox's warm state: where a unit's warm directory comes from before its program
//! runs, and what's done with the one it leaves. the order a build seeds from, where slots rest,
//! and their bounds are in docs/architecture/rust-incremental.md, and what a slot's records catch,
//! and what they don't, under its Integrity.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use shikumi_derivation::{Sha256, StoreName};
use shikumi_parallel::blocking;
pub(crate) use shikumi_stat::Counters;
use shikumi_stat::{Clock, Holds, Kept, Known};
use shikumi_state::{Database, KeptSession};
use shikumi_trace::{Chain, Moment, Seed, Step, Trace, UnitName};
use shikumi_transport::StoreTransport;

use crate::plan::{Plan, Warm};
use crate::{Core, EngineError};

/// in a slot or a run's own directory, the session itself.
pub(crate) const SESSION: &str = "session";
/// in a slot, a [`SeedRecord`]: what giving its session back needs that the run can change,
/// written once as the session is taken, so taking it costs one file. it stays until the run is
/// kept or given back, so the next holder of the key's lock finds one a killed run left and gives
/// it back first.
pub(crate) const SEED: &str = "seed";
/// beside a key's slot, the file whose lock covers taking, keeping and removing it.
const LOCK: &str = ".lock";
/// the suffix of a key's lock a handed keep holds, [`keeping_lock`].
const KEEPING: &str = ".keeping";
/// in a sessions directory, what the clock that times a kept session's record is read through.
const CLOCK: &str = ".clock";
/// how long a slot nothing took, copied, linked from or kept stays: long enough for every
/// selection and configuration a worktree switches between, and for a deleted worktree's slots
/// to be adopted, short enough that a toolchain or flag change's orphans go.
const UNUSED: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// the most slots a worktree keeps, whatever their use: a backstop for a workspace whose keys
/// change faster than [`UNUSED`] retires them.
const SLOTS: usize = 8192;

/// where warm directories come from and go to, for one engine.
#[derive(Debug)]
pub(crate) struct WarmStore {
    /// the worktree's sessions, with the database their records are in, when the build has a
    /// worktree.
    records: Option<Records>,
    /// where a run that keeps no session makes a directory of its own: in its engine's directory,
    /// which goes with the engine, and on disk for a run that goes there.
    own: crate::WorkPlace,
    /// the clock every session the build keeps is timed by, opened by the first keep.
    clock: OnceLock<Option<Arc<Clock>>>,
}

/// a worktree's sessions directory and the database its slots' records are in: what every look
/// at a slot works with.
#[derive(Debug, Clone)]
pub(crate) struct Records {
    sessions: crate::Sessions,
    database: Database,
}

/// how many of a build's runs started from each kind of seed, as [`crate::Seeds`] counts them,
/// and how many of the work products their sessions finished with they kept from the seed rather
/// than made again.
#[derive(Debug, Default)]
pub(crate) struct Counts {
    seeded: [AtomicUsize; Seed::ALL.len()],
    pub(crate) reused: AtomicUsize,
}

impl Counts {
    fn seeded(&self, seed: Seed) {
        if seed != Seed::Empty {
            self.seeded[seed.index()].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// the runs counted, by their seeds.
    pub(crate) fn seeds(&self) -> crate::Seeds {
        crate::Seeds(
            self.seeded
                .each_ref()
                .map(|count| count.load(Ordering::Relaxed)),
        )
    }
}

/// where a run's session is between its runs' moves, and the claim on it.
#[derive(Debug)]
pub(crate) enum Place {
    /// its key's slot in the worktree's sessions directory, whose lock the run holds until it's
    /// kept or given back.
    Slot {
        key: Sha256,
        records: Records,
        lock: File,
    },
    /// a directory of the run's own, which goes once the run is done with it.
    Own { dir: PathBuf },
}

impl Place {
    fn dir(&self) -> PathBuf {
        match self {
            Self::Slot { key, records, .. } => records.slot(key),
            Self::Own { dir } => dir.clone(),
        }
    }

    /// done with: a slot given back to the worktree as [`give_back_slot`] says and let go, and a
    /// run's own directory removed.
    fn finish(self) -> io::Result<()> {
        match self {
            Self::Slot { key, records, lock } => {
                let given = records
                    .clock()
                    .and_then(|clock| give_back_slot(&records, &key, &clock));
                drop(lock);
                given
            }
            Self::Own { dir } => shikumi_tree::remove_tree(&dir),
        }
    }
}

/// warm directories a build couldn't finish or give back where they stood, such as a run whose
/// task a sibling's failure cancelled. the build gives them back before it returns; one dropped
/// before then gives back what's left as it goes.
#[derive(Debug, Default)]
pub(crate) struct Leftovers {
    places: Mutex<Vec<LetGo>>,
    #[cfg(test)]
    seen: Arc<probe::Seen>,
}

/// what each build's leftovers did, for a test that prints it while a build waits on a give-back.
#[cfg(test)]
pub(crate) mod probe {
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    /// one build's leftovers.
    #[derive(Debug, Default)]
    pub(crate) struct Seen {
        /// the let-go places they hold, by their key's hex.
        pub(crate) let_go: Mutex<BTreeMap<String, usize>>,
        /// set as their drop hands what's left to `after_drop`.
        pub(crate) handed: AtomicBool,
        /// set as that work starts.
        pub(crate) started: AtomicBool,
    }

    /// every build's leftovers this process made, oldest first.
    pub(crate) static BUILDS: Mutex<Vec<Arc<Seen>>> = Mutex::new(Vec::new());

    impl Seen {
        /// counts `places` in, or out where `held` is false.
        pub(super) fn count<'a>(
            &self,
            places: impl IntoIterator<Item = &'a super::Place>,
            held: bool,
        ) {
            let mut let_go = self.let_go.lock().unwrap();
            for place in places {
                if let super::Place::Slot { key, .. } = place {
                    let count = let_go.entry(key.to_hex()).or_default();
                    *count = if held {
                        *count + 1
                    } else {
                        count.saturating_sub(1)
                    };
                }
            }
        }
    }
}

/// a place a build let go before it finished it, with its key's [`keeping_lock`] for a slot:
/// held from when it's let go until it's back, so the worktree's next build of the key waits for
/// the give-back as for a keep in flight, that key alone, rather than running unseeded beside it.
#[derive(Debug)]
struct LetGo {
    place: Place,
    keeping: Option<File>,
}

impl LetGo {
    /// marks `place`'s slot as handed back, with `marked`, the lock a run whose keep was marked
    /// already holds, where there is one: a second take of it would wait on that one. a run that
    /// looks at the lock holds it shared for an instant at most, so a take waits for that alone; a
    /// lock that can't be taken leaves the give-back unmarked, and the next build of the key goes
    /// on unseeded, as it did before.
    fn of(place: Place, marked: Option<File>) -> Self {
        let keeping = match (&place, marked) {
            (_, Some(marked)) => Some(marked),
            (Place::Slot { key, records, .. }, None) => shikumi_state::lock::take(
                &keeping_lock(&records.sessions.dir, &key.to_hex()),
                |_| {},
            )
            .ok()
            .map(shikumi_state::lock::Lock::into_file),
            (Place::Own { .. }, None) => None,
        };
        Self { place, keeping }
    }

    /// gives the place back, its key let go before its mark, so a build that waited on the mark
    /// finds the key free.
    fn finish(self) -> io::Result<()> {
        let given = self.place.finish();
        drop(self.keeping);
        given
    }
}

impl Leftovers {
    pub(crate) fn new() -> Arc<Self> {
        let leftovers = Arc::<Self>::default();
        #[cfg(test)]
        probe::BUILDS
            .lock()
            .unwrap()
            .push(Arc::clone(&leftovers.seen));
        leftovers
    }

    fn push(&self, place: Place, marked: Option<File>) {
        #[cfg(test)]
        self.seen.count([&place], true);
        let let_go = LetGo::of(place, marked);
        self.places
            .lock()
            .expect("no panic holds the build's leftovers")
            .push(let_go);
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
        #[cfg(test)]
        self.seen
            .count(places.iter().map(|let_go| &let_go.place), false);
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
        #[cfg(test)]
        let seen = {
            self.seen
                .count(places.iter().map(|let_go| &let_go.place), false);
            self.seen.handed.store(true, Ordering::SeqCst);
            Arc::clone(&self.seen)
        };
        // only a dropped build gets here with places left; nothing is left to await the work,
        // and a failure leaves what the next holder of the key gives back.
        shikumi_sandbox::after_drop(move || {
            #[cfg(test)]
            seen.started.store(true, Ordering::SeqCst);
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
    /// the files the session it took held, which the work products rustc keeps from it share.
    seeded: Seeded,
    pub(crate) warm: Warm,
    leftovers: Arc<Leftovers>,
    /// the slot's [`keeping_lock`], from [`mark`] until the run's keep is handed over or done, or
    /// its give-back is, for a run let go before it's kept.
    keeping: Option<File>,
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

    fn take(&mut self) -> Place {
        self.place
            .take()
            .expect("a warm directory is placed until it's kept or given back")
    }
}

impl Drop for WarmDir {
    fn drop(&mut self) {
        if let Some(place) = self.place.take() {
            self.leftovers.push(place, self.keeping.take());
        }
    }
}

/// a taken session's files, by name and by inode, and their digests. rustc keeps a work product
/// it reuses by hard-linking the old session's file into its new session under a name of the new
/// session's, and leaves the old session beside it (rustc 1.99.0
/// `rustc_incremental/src/persist/fs.rs`, its header and `all_except_most_recent`), so a work
/// product kept from the seed is one of the seed's inodes under a name the seed didn't have; the
/// old session's own files, under the seed's names, aren't. a keep records a file the seed holds
/// by the digest the seed's record has, since rustc never writes into a file it inherited
/// (`rustc_incremental/src/persist/file_format.rs`, `save_in`, removes a file before writing it
/// again).
#[derive(Debug, Default)]
pub(crate) struct Seeded {
    inodes: HashSet<u64>,
    names: HashSet<String>,
    known: Known,
}

impl Seeded {
    fn of(kept: &Kept) -> Self {
        Self {
            inodes: kept.inodes(),
            names: kept.names().map(str::to_owned).collect(),
            known: kept.known(),
        }
    }

    /// whether the file `name`, with `stat`, is a work product kept from the seed.
    fn kept(&self, name: &str, stat: &shikumi_stat::Stat) -> bool {
        self.inodes.contains(&stat.inode()) && !self.names.contains(name)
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
pub(crate) struct Context<'a, P> {
    pub(crate) store: &'a WarmStore,
    pub(crate) plan: &'a Arc<P>,
    pub(crate) unit: &'a UnitName,
    pub(crate) trace: &'a Trace,
    /// what went wrong with warm state, which never fails a build but is reported with it.
    pub(crate) warnings: &'a Mutex<Vec<String>>,
    pub(crate) leftovers: &'a Arc<Leftovers>,
    pub(crate) counts: &'a Counts,
}

impl<P> Context<'_, P> {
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

/// the time now in milliseconds since the epoch, which orders a key's slots and their uses.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

fn state(error: shikumi_state::StateError) -> io::Error {
    io::Error::other(error)
}

impl Records {
    pub(crate) fn new(sessions: crate::Sessions, database: Database) -> Self {
        Self { sessions, database }
    }

    /// the slot of `key`.
    fn slot(&self, key: &Sha256) -> PathBuf {
        self.sessions.dir.join(key.to_hex())
    }

    /// the boot the records are read and taken in; none where it can't be named, which leaves
    /// no record's stats vouching for anything.
    fn boot(&self) -> Option<String> {
        self.database.boot().id().ok()
    }

    /// a clock of the sessions directory, opened for one keep or give-back on its own.
    fn clock(&self) -> io::Result<Clock> {
        clock_in(&self.sessions.dir)
    }

    /// the record of `key`'s slot, if one is kept and reads; the row is returned either way.
    fn read(&self, key: &Sha256) -> io::Result<Option<(KeptSession, Option<Kept>)>> {
        let (dir, key) = (self.sessions.dir.clone(), *key);
        let row = self
            .database
            .read(move |read| read.kept_session(&dir, &key))
            .map_err(state)?;
        let boot = self.boot();
        Ok(row.map(|row| {
            let kept = Kept::from_bytes(&row.record, boot);
            (row, kept)
        }))
    }

    /// records the session in `key`'s slot as it stands, each file the record knows by the
    /// digest `known` has, as kept at `kept_ms`, once `clock` has passed its last change. returns
    /// its files, with the stat the walk took of each, and those it hashed.
    fn record(
        &self,
        key: &Sha256,
        clock: &Clock,
        known: &Known,
        kept_ms: i64,
    ) -> io::Result<Recorded> {
        // no trace reads this record's spread.
        let (mut recorded, row) = self.hashed(key, clock, (known, Counters::Unread), kept_ms)?;
        let ((), written) = self
            .database
            .write_timed(move |write| write.keep_session(&row))
            .map_err(state)?;
        recorded.parts.written = written;
        recorded.parts.writeback = (written.sync.1, written.sync.1);
        Ok(recorded)
    }

    /// what [`Records::record`] writes for `key`'s session, walked and hashed but not written:
    /// the walk and the hashing are timed, its hashes' counters read as `counters` says, the rest
    /// of the parts left for whoever writes the row.
    fn hashed(
        &self,
        key: &Sha256,
        clock: &Clock,
        known: (&Known, Counters),
        kept_ms: i64,
    ) -> io::Result<(Recorded, KeptSession)> {
        let session = self.slot(key).join(SESSION);
        let walked_from = shikumi_trace::monotonic_ns();
        let files = files(&session)?;
        let hashed_from = shikumi_trace::monotonic_ns();
        let (kept, hashed, hashing) = Kept::record(&session, &files, (clock, self.boot()), known)?;
        let hashed_to = shikumi_trace::monotonic_ns();
        let row = KeptSession {
            key: *key,
            sessions: self.sessions.dir.clone(),
            worktree: self.sessions.worktree.clone(),
            kept_ms,
            record: kept.to_bytes(),
        };
        let recorded = Recorded {
            files,
            hashed,
            parts: KeepParts {
                walk: (walked_from, hashed_from),
                hash: (hashed_from, hashed_to),
                hashing: Some(hashing),
                ..KeepParts::default()
            },
        };
        Ok((recorded, row))
    }

    fn forget(&self, key: &Sha256) -> io::Result<()> {
        let (dir, key) = (self.sessions.dir.clone(), *key);
        self.database
            .write(move |write| write.forget_session(&dir, &key))
            .map_err(state)
    }

    fn used(&self, key: &Sha256) -> io::Result<()> {
        let (dir, key, now) = (self.sessions.dir.clone(), *key, now_ms());
        self.database
            .write(move |write| write.use_session(&dir, &key, now))
            .map_err(state)
    }

    /// sets `key`'s slot aside in `parent`, a sessions directory on its filesystem, and forgets
    /// its record.
    fn set_aside(&self, key: &Sha256, parent: &Path) -> io::Result<()> {
        crate::aside::set_aside(parent, &self.slot(key))?;
        self.forget(key)
    }
}

/// how a slot's session checks out against its record.
enum Checked {
    /// as kept: its record, taken again where a file's bytes had to say so.
    Holds(Kept),
    /// changed, unrecorded or unreadable, and why.
    No(String),
}

/// checks the session in `key`'s slot against its record, whose lock the caller holds. a session
/// whose files' stats moved without their bytes, as a link made to them moves them, or one kept
/// in another boot, is recorded again with the digests its record had, so the next check reads
/// its stats alone.
fn check(records: &Records, key: &Sha256, clock: &Clock) -> io::Result<Checked> {
    let Some((row, kept)) = records.read(key)? else {
        return Ok(Checked::No("it has no record of its keep".to_owned()));
    };
    let Some(kept) = kept else {
        return Ok(Checked::No("its record doesn't read".to_owned()));
    };
    let session = records.slot(key).join(SESSION);
    let held = files(&session).and_then(|listed| kept.holds(&session, &listed));
    match held {
        Ok(Holds::ByStats) => Ok(Checked::Holds(kept)),
        Ok(Holds::ByBytes) => {
            records.record(key, clock, &kept.known(), row.kept_ms)?;
            Ok(Checked::Holds(kept))
        }
        Ok(Holds::No) => Ok(Checked::No("it changed since it was kept".to_owned())),
        Err(error) => Ok(Checked::No(format!("checking it: {error}"))),
    }
}

/// gives the session in `key`'s slot back to the worktree, under the key's lock, which the caller
/// holds. a session taken as a seed whose finished sessions are still the seed's is as rustc found
/// it (rustc 1.99.0 `rustc_incremental/src/persist/fs.rs`, its header and `copy_files`), so it
/// gets back the seed's reads file the builder removed and is recorded again, its files by the
/// seed's digests, so one written after that is a miss. one where rustc finished another isn't
/// the seed any more, and its reads aren't known, and a session no seed record names, an empty
/// start's, is no session the worktree had: either sets the slot aside. a slot with no session
/// keeps nothing.
fn give_back_slot(records: &Records, key: &Sha256, clock: &Clock) -> io::Result<()> {
    let slot = records.slot(key);
    // a record a crash cut short can't say what the seed was, so its session only goes.
    let taken = match SeedRecord::read(&slot) {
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
        && let Some((row, Some(kept))) = records.read(key)?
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
            match fs::symlink_metadata(&reads) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => fs::write(reads, text)?,
                Ok(meta) if meta.is_file() => {}
                // what the run left at the reads file's place is nothing the seed held there.
                _ => return records.set_aside(key, &records.sessions.dir),
            }
        }
        fs::remove_file(slot.join(SEED))?;
        records.record(key, clock, &kept.known(), row.kept_ms)?;
        return Ok(());
    }
    records.set_aside(key, &records.sessions.dir)
}

impl WarmStore {
    /// the warm store of a build whose worktree's sessions are `records`, if it has a worktree,
    /// whose runs that keep no session work in `own`.
    pub(crate) fn new(records: Option<Records>, own: PathBuf) -> Self {
        Self {
            records,
            own: crate::WorkPlace::on_disk(own),
            clock: OnceLock::new(),
        }
    }

    /// has runs that keep no session work in `own`, directories of the engine's own.
    pub(crate) fn work_in(&mut self, own: crate::WorkPlace) {
        self.own = own;
    }

    /// the build's clock in its sessions directory, opened once; none where it can't be, which
    /// leaves each keep to open its own.
    fn clock(&self) -> Option<Arc<Clock>> {
        let records = self.records.as_ref()?;
        self.clock
            .get_or_init(|| records.clock().ok().map(Arc::new))
            .clone()
    }

    /// makes the directories runs work in, once, before any unit starts.
    pub(crate) fn make_dirs(&self) -> io::Result<()> {
        for own in self.own.iter() {
            fs::create_dir_all(own)?;
        }
        match &self.records {
            Some(records) => fs::create_dir_all(&records.sessions.dir),
            None => Ok(()),
        }
    }

    /// a new directory of a run's own where `placement` puts runs, not yet made.
    fn own_dir(&self, placement: crate::owned::Placement) -> PathBuf {
        self.own.at(placement).join(crate::unique_name(""))
    }

    /// the sessions directories kept on the blocking pool after a build: the sessions an older
    /// layout kept beside the worktree's roots set aside there for its remover, and, after one
    /// that `ran` a unit, [`bound`] on the worktree's slots and on every gone worktree's. a build
    /// that ran none kept no slot, so it can't have taken the directory past its cap, and leaves
    /// the look at every slot to the next build that does.
    pub(crate) async fn tidy(&self, ran: bool) -> io::Result<()> {
        let Some(records) = self.records.clone() else {
            return Ok(());
        };
        blocking(move || {
            let older = records.sessions.older();
            if fs::symlink_metadata(&older).is_ok() {
                crate::aside::set_aside(&records.sessions.worktree, &older)?;
            }
            if ran {
                let now = SystemTime::now();
                bound(&records, &records.sessions.dir, (now, UNUSED, SLOTS))?;
                bound_gone(&records, now)?;
            }
            Ok(())
        })
        .await
    }
}

/// sets aside the slots in `records`' sessions directory nothing took, copied, linked from or
/// kept within `unused` of `now`, then, past `cap`, the ones used longest ago, each under its
/// key's lock, into `aside`, a sessions directory on the same filesystem, and forgets its record
/// and removes its lock file. a slot whose lock a run holds is in use, and stays. a slot's use is
/// its record's; one with none was never kept, and is the oldest. the bound doesn't depend on any
/// one build's units, so selections of different sizes, or packages of one worktree built apart,
/// keep each other's sessions.
pub(crate) fn bound(
    records: &Records,
    aside: &Path,
    (now, unused, cap): (SystemTime, Duration, usize),
) -> io::Result<usize> {
    let dir = &records.sessions.dir;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let used: std::collections::HashMap<String, i64> = {
        let dir = dir.clone();
        records
            .database
            .read(move |read| read.sessions_in(&dir))
            .map_err(state)?
            .into_iter()
            .map(|(key, used)| (key.to_hex(), used))
            .collect()
    };
    let now_ms = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        });
    let unused_ms = i64::try_from(unused.as_millis()).unwrap_or(i64::MAX);
    let mut slots = Vec::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if is_slot(&name) {
            slots.push((used.get(&name).copied().unwrap_or(i64::MIN), name));
        }
    }
    slots.sort();
    let stale = slots
        .iter()
        .take_while(|(used, _)| now_ms.saturating_sub(*used) > unused_ms)
        .count();
    let excess = stale.max(slots.len().saturating_sub(cap));
    let mut removed = 0;
    for (_, hex) in &slots[..excess] {
        let Some(lock) = try_key_lock(dir, hex)? else {
            continue;
        };
        let key = Sha256::parse_hex(hex).map_err(io::Error::other)?;
        records.set_aside(&key, aside)?;
        // a taker that opened the lock file before this removes it finds it gone once it holds the
        // lock, and opens the new one, so no two hold a key's slot at once.
        let _ = fs::remove_file(key_lock(dir, hex));
        let _ = fs::remove_file(keeping_lock(dir, hex));
        drop(lock);
        removed += 1;
    }
    Ok(removed)
}

/// [`bound`] on the sessions directory of every worktree that's gone, by the same age, into
/// `records`' own sessions directory's set-aside, since no build of a gone worktree removes
/// anything: its slots are there to be adopted until they're too old, and the directory goes
/// once they have.
fn bound_gone(records: &Records, now: SystemTime) -> io::Result<()> {
    let directories = records
        .database
        .read(|read| read.session_directories())
        .map_err(state)?;
    for (dir, worktree) in directories {
        if dir == records.sessions.dir || fs::symlink_metadata(&worktree).is_ok() {
            continue;
        }
        let gone = Records::new(crate::Sessions { dir, worktree }, records.database.clone());
        bound(&gone, &records.sessions.dir, (now, UNUSED, SLOTS))?;
        // a directory whose slots all went holds nothing a build reads.
        let _ = fs::remove_dir(&gone.sessions.dir);
    }
    Ok(())
}

/// whether `name`, in a sessions directory, is a key's slot, which is named by its key's hex.
pub(crate) fn is_slot(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// the lock over one key's slot in the sessions directory `sessions`, if no one holds it now,
/// held until dropped. a run takes its own worktree's key's lock and, while it holds it, at most
/// another worktree's lock of the same key, never by waiting, so no two runs wait on each other.
/// a lock file removed with its slot while this opened it is no longer the key's, so it opens the
/// file at the path again until the one it holds is the one there.
pub(crate) fn try_key_lock(sessions: &Path, key: &str) -> io::Result<Option<File>> {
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
pub(crate) fn key_lock(sessions: &Path, key: &str) -> PathBuf {
    sessions.join(format!("{key}{LOCK}"))
}

/// the lock file a keep handed to the worktree's owner holds, beside its key's lock, until the
/// key's lock has gone: held, it says the key's holder is a keep in flight, which a run may wait
/// for, and never a run, which it may not. only a keep ever holds it, so a run waiting on it can't
/// wait on another run, and a holder that dies lets it go.
pub(crate) fn keeping_lock(sessions: &Path, key: &str) -> PathBuf {
    sessions.join(format!("{key}{KEEPING}"))
}

/// marks `warm`'s slot as a keep in flight with its key's [`keeping_lock`], taken exclusively, as
/// its run ends and while it still holds the key: the build's end hands its keeps over with their
/// marks already taken, so it waits on none of them, however many the build made, and the
/// worktree's next build finds every keep it handed marked. a run that looks at the lock holds it
/// shared for an instant at most, so the take waits for that and never fails for it. a lock that
/// can't be taken at all leaves the keep unmarked, and comes back as a warning naming it, since a
/// run that then finds the key held goes on unseeded.
pub(crate) async fn mark(mut warm: WarmDir) -> (WarmDir, Option<String>) {
    let path = match &warm.place {
        Some(Place::Slot { key, records, .. }) => {
            keeping_lock(&records.sessions.dir, &key.to_hex())
        }
        _ => return (warm, None),
    };
    let taken =
        blocking(move || shikumi_state::lock::take(&path, |_| {}).map_err(|e| (path, e))).await;
    let taken = taken.map(shikumi_state::lock::Lock::into_file);
    match taken {
        Ok(lock) => {
            warm.keeping = Some(lock);
            (warm, None)
        }
        Err((path, error)) => (
            warm,
            Some(format!(
                "{}: the keep couldn't be marked in flight, so the worktree's next build of its key \
                 runs unseeded while it's kept: {error}",
                path.display()
            )),
        ),
    }
}

/// whether the key whose slot is held is held by a keep in flight, waiting for that keep if it is:
/// true once the keep has let go, false at once where no keep holds it, a run then holding the
/// key. it only ever takes the keeping lock shared, so it never stands in the way of a keep
/// marking itself. it blocks, so async code calls it off the runtime's workers.
fn waited_for_keep(sessions: &Path, key: &str) -> io::Result<bool> {
    let lock = shikumi_state::lock::open(&keeping_lock(sessions, key))?;
    match lock.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(std::fs::TryLockError::WouldBlock) => {
            lock.lock_shared()?;
            Ok(true)
        }
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// a tree's files, each by its path in the tree, with the stat a walk took of it.
type Listed = Vec<(String, shikumi_stat::Stat)>;

/// what recording a session found: its files, the ones it hashed, and when each part ran.
struct Recorded {
    files: Listed,
    hashed: Vec<String>,
    parts: KeepParts,
}

/// when each part of a keep ran, from and to on the monotonic clock: the walk that stats the
/// session's files, the hashing of what the run wrote, with where that hashing went over the
/// pool's threads, the session's row written to the state database, split as the committer timed
/// it, and the start of the hashed files' writeback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct KeepParts {
    pub(crate) walk: (u64, u64),
    pub(crate) hash: (u64, u64),
    pub(crate) hashing: Option<shikumi_trace::Spread>,
    pub(crate) written: shikumi_state::WriteTimes,
    pub(crate) writeback: (u64, u64),
}

impl KeepParts {
    /// each part with the step its span takes, in the order a keep runs them.
    pub(crate) fn steps(&self) -> [(Step, (u64, u64)); 10] {
        let written = &self.written;
        [
            (Step::KeepWalk, self.walk),
            (Step::KeepHash, self.hash),
            (Step::KeepQueue, written.queue),
            (Step::KeepLock, written.lock),
            (Step::KeepGroup, written.before),
            (Step::KeepRecord, written.rows),
            (Step::KeepGroup, written.after),
            (Step::KeepCommit, written.commit),
            (Step::KeepSync, written.sync),
            (Step::KeepWriteback, self.writeback),
        ]
    }
}

/// every file and link under `dir`, relative to it, with the stat the walk took of it: what a
/// session's record is taken of. rustc 1.99.0 loads whatever session directory it's given without
/// checking its contents (`rustc_incremental/src/persist/load.rs` checks only the compiler and its
/// options), so this is all that's checked.
pub(crate) fn files(dir: &Path) -> io::Result<Listed> {
    let mut entries = Vec::new();
    walk(dir, Path::new(""), &mut entries)?;
    let mut files: Listed = entries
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

/// where a clock is read from in the sessions directory `sessions`.
pub(crate) fn clock_in(sessions: &Path) -> io::Result<Clock> {
    Clock::open(&sessions.join(CLOCK))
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

/// links a tree: each file hard-linked, each link and directory made as it is. a session's files
/// are never written in place once kept, by rustc or by Shikumi, so a link shares them safely.
fn link_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            link_tree(&source, &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
        } else {
            fs::hard_link(&source, &target)?;
        }
    }
    Ok(())
}

/// starts the writeback of `names`, files of the session at `session` that a keep hashed, and
/// doesn't wait for it: a hint that has the kernel flush what rustc wrote while the machine has
/// time, rather than leaving it all for whatever forces it under the next build. nothing waits
/// on it, and its result decides nothing.
fn start_writeback(session: &Path, names: &[String]) {
    #[cfg(target_os = "linux")]
    for name in names {
        if let Ok(file) = File::open(session.join(name)) {
            // SAFETY: the descriptor is open for the call, which writes nothing back into memory.
            let _ = unsafe {
                libc::sync_file_range(
                    std::os::fd::AsRawFd::as_raw_fd(&file),
                    0,
                    0,
                    libc::SYNC_FILE_RANGE_WRITE,
                )
            };
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (session, names);
}

/// what looking for a run's seed found.
enum Found {
    /// a session that checks out, with what its run read, if it recorded that, its files, for
    /// a session worked in where it's kept rather than copied, and where it came from.
    Session {
        read: Option<String>,
        seeded: Seeded,
        seed: Seed,
    },
    /// none for the key.
    None,
    /// whatever the key has, held by another run, which leaves this one without it.
    Held,
    /// one that changed since it was kept, or couldn't be read, and is set aside now.
    Unusable(String),
}

/// writes what giving the session in `slot` back needs, now that a run takes it as its seed, and
/// says what it found.
fn taken(slot: &Path, reads: &Path, (kept, seed): (&Kept, Seed)) -> io::Result<Found> {
    let session = slot.join(SESSION);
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
    Ok(Found::Session {
        read: text,
        seeded: Seeded::of(kept),
        seed,
    })
}

/// checks the session kept in `key`'s slot, whose lock the caller holds, for a run that works in
/// it, first giving back what a killed holder left there. a session that doesn't check out, or
/// can't be read, is set aside, so it costs one miss and one warning, not one a build.
fn take(records: &Records, key: &Sha256, reads: &Path, clock: &Clock) -> io::Result<Found> {
    let slot = records.slot(key);
    if fs::symlink_metadata(slot.join(SEED)).is_ok() {
        give_back_slot(records, key, clock)?;
    }
    if fs::symlink_metadata(slot.join(SESSION)).is_err() {
        return Ok(Found::None);
    }
    match check(records, key, clock)? {
        Checked::Holds(kept) => {
            records.used(key)?;
            taken(&slot, reads, (&kept, Seed::Own))
        }
        Checked::No(why) => {
            records.set_aside(key, &records.sessions.dir)?;
            Ok(Found::Unusable(why))
        }
    }
}

/// seeds `key`'s slot, which holds no session and whose lock the caller holds, from the newest
/// slot of the key another worktree kept that checks out and no run holds, under that slot's
/// lock. a gone worktree's slot is adopted, renamed into this one with its record; a live one's is
/// linked, its files shared with this slot's, and its record taken again, since the links moved
/// its files' ctimes.
fn borrow(records: &Records, key: &Sha256, reads: &Path, clock: &Clock) -> io::Result<Found> {
    let donors = {
        let key = *key;
        records
            .database
            .read(move |read| read.kept_sessions_of(&key))
            .map_err(state)?
    };
    let (hex, slot) = (key.to_hex(), records.slot(key));
    for donor in donors {
        if donor.sessions == records.sessions.dir {
            continue;
        }
        let from = donor.sessions.join(&hex);
        let gone = fs::symlink_metadata(&donor.worktree).is_err();
        let other = Records::new(
            crate::Sessions {
                dir: donor.sessions.clone(),
                worktree: donor.worktree.clone(),
            },
            records.database.clone(),
        );
        let Some(lock) = try_key_lock(&donor.sessions, &hex)? else {
            continue;
        };
        // a slot a run took and didn't give back is that worktree's to give back.
        if fs::symlink_metadata(from.join(SEED)).is_ok() {
            continue;
        }
        if fs::symlink_metadata(from.join(SESSION)).is_err() {
            other.forget(key)?;
            continue;
        }
        let kept = match check(&other, key, clock)? {
            Checked::Holds(kept) => kept,
            Checked::No(_) => {
                // a gone worktree's slot is set aside where a remover runs, this worktree's.
                let aside = if gone {
                    &records.sessions.dir
                } else {
                    &other.sessions.dir
                };
                other.set_aside(key, aside)?;
                continue;
            }
        };
        if gone {
            if fs::symlink_metadata(&slot).is_ok() {
                fs::remove_dir(&slot)?;
            }
            fs::rename(&from, &slot)?;
            let row = KeptSession {
                key: *key,
                sessions: records.sessions.dir.clone(),
                worktree: records.sessions.worktree.clone(),
                kept_ms: donor.kept_ms,
                record: kept.to_bytes(),
            };
            records
                .database
                .write(move |write| write.keep_session(&row))
                .map_err(state)?;
            other.forget(key)?;
            let _ = fs::remove_file(key_lock(&donor.sessions, &hex));
            drop(lock);
            return taken(&slot, reads, (&kept, Seed::Adopted));
        }
        let linked = link_tree(&from.join(SESSION), &slot.join(SESSION));
        if let Err(error) = linked {
            let _ = shikumi_tree::remove_tree(&slot.join(SESSION));
            return Err(error);
        }
        let known = kept.known();
        other.record(key, clock, &known, donor.kept_ms)?;
        other.used(key)?;
        drop(lock);
        records.record(key, clock, &known, donor.kept_ms)?;
        return taken(&slot, reads, (&kept, Seed::Linked));
    }
    Ok(Found::None)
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
/// its stem, and one still being written ends in `-working`
/// (`rustc_incremental/src/persist/fs.rs`).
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

/// copies `key`'s slot into the run's own directory `run`, for a run that leaves no session in
/// its place, under the key's lock, so nothing works in the slot while it's copied; a key another
/// run holds has its session bound or about to be, and the run goes without it. the slot is
/// checked as it's copied, so the copy is of a session nothing wrote since it was kept.
fn copy_slot(
    records: &Records,
    key: &Sha256,
    run: &Path,
    reads: &Path,
    clock: &Clock,
) -> io::Result<Found> {
    let hex = key.to_hex();
    let Some(lock) = try_key_lock(&records.sessions.dir, &hex)? else {
        return Ok(Found::Held);
    };
    let slot = records.slot(key);
    if fs::symlink_metadata(slot.join(SEED)).is_ok() {
        give_back_slot(records, key, clock)?;
    }
    if fs::symlink_metadata(slot.join(SESSION)).is_err() {
        return Ok(Found::None);
    }
    let found = match check(records, key, clock)? {
        Checked::Holds(_) => {
            let copied = fs::create_dir_all(run)
                .and_then(|()| copy_tree(&slot.join(SESSION), &run.join(SESSION)));
            match copied {
                Ok(()) => {
                    // a copy is a use: the slot stays inside the bound while something copies it.
                    records.used(key)?;
                    let read = read_if_there(&run.join(SESSION).join(reads))?;
                    Found::Session {
                        read,
                        seeded: Seeded::default(),
                        seed: Seed::OwnCopy,
                    }
                }
                Err(error) => {
                    shikumi_tree::remove_tree(run)?;
                    Found::Unusable(format!("copying it: {error}"))
                }
            }
        }
        Checked::No(why) => {
            records.set_aside(key, &records.sessions.dir)?;
            // removed while held, as [`bound`] removes one, so a waiting taker opens it again.
            let _ = fs::remove_file(key_lock(&records.sessions.dir, &hex));
            Found::Unusable(why)
        }
    };
    drop(lock);
    Ok(found)
}

/// where a run of `key` works on its session, and what it found to seed from, in the order it
/// looked: a run that keeps works in its key's slot, seeded from the slot's own session or, where
/// that's missing or doesn't check out, from another worktree's; a run that doesn't works on a
/// copy of the slot in its own directory, `own`.
fn place(
    (records, own): (Option<Records>, PathBuf),
    (key, reads): (&Sha256, &Path),
    keeps: bool,
    clock: Option<Arc<Clock>>,
) -> io::Result<(Place, Vec<io::Result<Found>>)> {
    let Some(records) = records else {
        return Ok((Place::Own { dir: own }, Vec::new()));
    };
    let clock = match clock {
        Some(clock) => clock,
        None => Arc::new(records.clock()?),
    };
    if !keeps {
        let found = copy_slot(&records, key, &own, reads, &clock);
        return Ok((Place::Own { dir: own }, vec![found]));
    }
    let Some(lock) = try_key_lock(&records.sessions.dir, &key.to_hex())? else {
        return Ok((Place::Own { dir: own }, vec![Ok(Found::Held)]));
    };
    let mut found = vec![take(&records, key, reads, &clock)];
    if !matches!(found[0], Ok(Found::Session { .. }) | Err(_)) {
        found.push(borrow(&records, key, reads, &clock));
    }
    // a slot a refused session was set aside from is made again, for the run to work in.
    let slot = records.slot(key);
    if !slot.is_dir()
        && let Err(error) = in_dir(&records.sessions.dir, || fs::create_dir(&slot))
    {
        drop(lock);
        return Err(error);
    }
    Ok((
        Place::Slot {
            key: *key,
            records,
            lock,
        },
        found,
    ))
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// a run's warm directory for `warm`, beside the run where `placement` puts it: a run that
    /// `keeps` its worktree's session works in its key's slot. a run that seeds from its
    /// worktree's session and can't leave one to keep in its place seeds from a copy, so the
    /// worktree's session stays. it never fails: when warm state can't be had at all, the unit
    /// runs without a warm directory and the build is told why. seeding is a step of `chain`'s
    /// sequence from `start`, the moment the caller took as the unit's work began, so what the
    /// caller does to ready the seed, such as asking the plan for `warm`, is inside the step
    /// rather than between spans.
    pub(crate) async fn seed<P: Plan>(
        &self,
        context: &Context<'_, P>,
        warm: Warm,
        (keeps, placement): (bool, crate::owned::Placement),
        chain: &mut Chain,
        mut start: Moment,
    ) -> Option<WarmDir> {
        let placed = {
            let (records, own) = (
                context.store.records.clone(),
                context.store.own_dir(placement),
            );
            let clock = context.store.clock();
            let (key, reads) = (warm.key, warm.reads.clone());
            blocking(move || place((records, own), (&key, &reads), keeps, clock)).await
        };
        // a key its own worktree's keep in flight holds is waited for, that keep alone, and placed
        // again: never a run's, which holds the key without its keeping lock.
        let placed = match (placed, context.store.records.as_ref()) {
            (Ok((_, found)), Some(records)) if keeps && matches!(found[..], [Ok(Found::Held)]) => {
                let (sessions, hex) = (records.sessions.dir.clone(), warm.key.to_hex());
                let from = context.trace.now();
                let waited = blocking(move || waited_for_keep(&sessions, &hex)).await;
                if matches!(waited, Ok(true)) {
                    let waited_to = context.trace.now();
                    context
                        .trace
                        .step(chain, Step::SeedWait, Some(context.unit), from, waited_to);
                    // the seeding goes on from the wait, which released it, so its span starts
                    // where the wait ended.
                    start = waited_to;
                }
                let (records, own) = (
                    context.store.records.clone(),
                    context.store.own_dir(placement),
                );
                let clock = context.store.clock();
                let (key, reads) = (warm.key, warm.reads.clone());
                blocking(move || place((records, own), (&key, &reads), keeps, clock)).await
            }
            (placed, _) => placed,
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
            keeping: None,
        };
        // whether a session suits this run is a pass over everything its compile read, which grows
        // with the crate, so it's made on the blocking pool, the sessions moved there and back
        // whole rather than their reads copied here.
        let recorded =
            |found: &io::Result<Found>| matches!(found, Ok(Found::Session { read: Some(_), .. }));
        let (found, suited): (Vec<_>, Vec<Option<Result<(), String>>>) =
            if found.iter().any(recorded) {
                let (plan, env) = (Arc::clone(context.plan), dir.warm.env.clone());
                blocking(move || {
                    let suited = found
                        .iter()
                        .map(|found| match found {
                            Ok(Found::Session {
                                read: Some(read), ..
                            }) => Some(plan.suits(&env, read)),
                            _ => None,
                        })
                        .collect();
                    (found, suited)
                })
                .await
            } else {
                let none = found.iter().map(|_| None).collect();
                (found, none)
            };
        for (found, suited) in found.into_iter().zip(suited) {
            match found {
                Ok(Found::Session {
                    read: Some(_),
                    seeded,
                    seed,
                }) => match suited.expect("every session that recorded its reads was checked") {
                    Ok(()) => {
                        dir.seed = seed;
                        dir.seeded = seeded;
                    }
                    Err(why) => {
                        context.warn(format!("its session wasn't seeded: {why}"));
                        self.clear(&dir, context).await;
                    }
                },
                Ok(Found::Session { read: None, .. }) => {
                    context.warn(
                        "its session wasn't seeded: its run recorded nothing of what its compile \
                         read, so it can't be checked against this build's"
                            .to_owned(),
                    );
                    self.clear(&dir, context).await;
                }
                Ok(Found::Held) => {
                    context.warn(
                        "the worktree's session wasn't seeded: another run of its key holds it"
                            .to_owned(),
                    );
                }
                Ok(Found::Unusable(why)) => {
                    context.warn(format!("the worktree's session wasn't seeded: {why}"));
                }
                Ok(Found::None) => {}
                Err(error) => {
                    context.warn(format!("taking its key's session: {error}"));
                    self.clear(&dir, context).await;
                }
            }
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
    /// session, which no seed record names once it's refused, goes aside whole with its record,
    /// and a copy goes.
    async fn clear<P>(&self, dir: &WarmDir, context: &Context<'_, P>) {
        let slot = match dir.place() {
            Place::Slot { key, records, .. } => Some((*key, records.clone())),
            Place::Own { .. } => None,
        };
        let session = dir.session();
        let cleared = blocking(move || -> io::Result<()> {
            if fs::symlink_metadata(&session).is_err() {
                return Ok(());
            }
            match slot {
                Some((key, records)) => {
                    match fs::remove_file(records.slot(&key).join(SEED)) {
                        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                        _ => {}
                    }
                    crate::aside::set_aside(&records.sessions.dir, &session)?;
                    records.forget(&key)
                }
                None => shikumi_tree::remove_tree(&session),
            }
        })
        .await;
        if let Err(error) = cleared {
            context.warn(format!("clearing the session it refused: {error}"));
        }
    }

    /// gives a run's taken seed back to its worktree and lets go of its key, or removes the run's
    /// own directory: what a run that failed, or left nothing to keep, does.
    pub(crate) async fn give_back<P>(&self, context: &Context<'_, P>, mut dir: WarmDir) {
        let place = dir.take();
        if let Err(error) = blocking(move || place.finish()).await {
            context.warn(format!("giving its session back to the worktree: {error}"));
        }
    }

    /// what's done with a run's warm directory once its program succeeded: kept as the
    /// worktree's session for the key, its record taken. a run that left nothing to keep, as one
    /// stopped part way through doesn't, gives back what it took instead; a failure here is
    /// reported, never the build's. the keep is a step of `chain`, the run's.
    pub(crate) async fn finish<P: Plan>(
        &self,
        context: &Context<'_, P>,
        dir: WarmDir,
        chain: &mut Chain,
    ) {
        let start = context.trace.now();
        let reads_file = dir.session().join(&dir.warm.reads);
        match blocking(move || read_if_there(&reads_file)).await {
            Ok(Some(_)) => self.keep(context, dir).await,
            Ok(None) => self.give_back(context, dir).await,
            Err(error) => {
                context.warn(format!("reading what its session read: {error}"));
                self.give_back(context, dir).await;
            }
        }
        let kept = context.trace.now();
        context.trace.step(
            chain,
            Step::IncrementalState,
            Some(context.unit),
            start,
            kept,
        );
    }

    /// makes the run's session its worktree's for the key where it already is, in the key's slot,
    /// and lets go of the key, counting the work products it kept from its seed, as [`Seeded`]
    /// tells them. a run that worked in a directory of its own keeps nothing, and the directory
    /// goes.
    async fn keep<P>(&self, context: &Context<'_, P>, mut dir: WarmDir) {
        let (key, records, lock) = match dir.take() {
            Place::Slot { key, records, lock } => (key, records, lock),
            own @ Place::Own { .. } => {
                if let Err(error) = blocking(move || own.finish()).await {
                    context.warn(format!("removing its directory: {error}"));
                }
                return;
            }
        };
        let seeded = std::mem::take(&mut dir.seeded);
        let clock = context.store.clock();
        let kept = blocking(move || -> io::Result<usize> {
            let (reused, _) = match clock {
                Some(clock) => keep_slot(&records, (&key, lock), &seeded, &clock),
                None => keep_slot(&records, (&key, lock), &seeded, &records.clock()?),
            }?;
            Ok(reused)
        })
        .await;
        match kept {
            Ok(reused) => {
                context.counts.reused.fetch_add(reused, Ordering::Relaxed);
            }
            Err(error) => context.warn(format!("keeping its session: {error}")),
        }
    }
}

/// makes the session in `key`'s slot its worktree's and lets the key go: removes the seed record
/// a run takes in the slot, records the session, each file the seed held by the seed's digest
/// and every other hashed, starts the hashed files' writeback, then lets go of `lock`. returns the
/// work products it kept from `seeded`, which the one walk that records the session counts.
fn keep_slot(
    records: &Records,
    (key, lock): (&Sha256, File),
    seeded: &Seeded,
    clock: &Clock,
) -> io::Result<(usize, KeepParts)> {
    let slot = records.slot(key);
    match fs::remove_file(slot.join(SEED)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let Recorded {
        files,
        hashed,
        mut parts,
    } = records.record(key, clock, &seeded.known, now_ms())?;
    start_writeback(&slot.join(SESSION), &hashed);
    parts.writeback.1 = shikumi_trace::monotonic_ns();
    drop(lock);
    let reused = files
        .iter()
        .filter(|(name, stat)| seeded.kept(name, stat))
        .count();
    Ok((reused, parts))
}

/// a finished run's keep in its key's slot, handed to the worktree's ingest owner with the key's
/// lock, so the build returns without it and no other run takes the slot in between. the lock's
/// open file goes to the owner across its exec. an owner killed before its [`HandedKeep::prepare`]
/// leaves the slot as a killed run's keep does, with the run's seed record in it, which the next
/// holder of the key gives back first; one killed after it leaves no seed record, since prepare
/// removes it before hashing, so the slot reads as one no run has taken.
#[derive(Debug)]
pub struct HandedKeep {
    /// the key's slot.
    at: PathBuf,
    /// the worktree's sessions directory, where the key's lock is.
    sessions: PathBuf,
    lock: File,
    /// the key's [`keeping_lock`], let go once `lock` has gone; none where it couldn't be had.
    keeping: Option<File>,
    key: Sha256,
    /// the name of the run's output, which its unit's spans go by in the owner's trace.
    name: StoreName,
    /// the file in the session that says what the run read, relative to it.
    reads: PathBuf,
    /// what the run was seeded from, which says whether its slot's record is its seed's.
    seed: Seed,
}

/// a [`HandedKeep`] on a command line: what a build writes for the owner it starts, and what the
/// owner reads back, one argument per field in the order [`KEEP_FIELDS`] gives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeepArgs {
    /// the descriptor the keep's lock is at in the process given the arguments.
    pub lock: std::os::fd::RawFd,
    /// the descriptor its keeping lock is at, where it has one.
    pub keeping: Option<std::os::fd::RawFd>,
    /// the key's slot.
    pub at: PathBuf,
    /// the worktree's sessions directory, where the key's lock is.
    pub sessions: PathBuf,
    pub key: Sha256,
    pub name: StoreName,
    pub reads: PathBuf,
    pub seed: Seed,
}

/// a field of [`KeepArgs`], by its place on the command line, which is its discriminant.
#[derive(Debug, Clone, Copy)]
enum KeepField {
    Lock,
    Keeping,
    At,
    Sessions,
    Key,
    Name,
    Reads,
    Seed,
}

/// what [`KeepField::Keeping`] says of a keep handed without a keeping lock.
const NO_KEEPING: &str = "none";

const KEEP_FIELDS: [KeepField; 8] = [
    KeepField::Lock,
    KeepField::Keeping,
    KeepField::At,
    KeepField::Sessions,
    KeepField::Key,
    KeepField::Name,
    KeepField::Reads,
    KeepField::Seed,
];

// [`KeepArgs::parse`] reads each field from the slot its discriminant names.
const _: () = {
    let mut place = 0;
    while place < KEEP_FIELDS.len() {
        assert!(
            KEEP_FIELDS[place] as usize == place,
            "KEEP_FIELDS lists the fields in the order they're declared"
        );
        place += 1;
    }
};

impl KeepArgs {
    pub fn to_args(&self) -> [std::ffi::OsString; HandedKeep::ARGS] {
        KEEP_FIELDS.map(|field| match field {
            KeepField::Lock => self.lock.to_string().into(),
            KeepField::Keeping => self
                .keeping
                .map_or_else(|| NO_KEEPING.into(), |fd| fd.to_string().into()),
            KeepField::At => self.at.clone().into_os_string(),
            KeepField::Sessions => self.sessions.clone().into_os_string(),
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
        let value = |field: KeepField| &values[field as usize];
        let text = |field: KeepField| {
            let value = value(field);
            value
                .to_str()
                .ok_or_else(|| refused(format!("{}, which isn't UTF-8", value.to_string_lossy())))
        };
        // read in the order the fields are written, so the first field that's wrong is the one
        // refused.
        Ok(Self {
            lock: text(KeepField::Lock)?
                .parse()
                .map_err(|error| refused(format!("lock: {error}")))?,
            keeping: match text(KeepField::Keeping)? {
                NO_KEEPING => None,
                fd => Some(
                    fd.parse()
                        .map_err(|error| refused(format!("keeping lock: {error}")))?,
                ),
            },
            at: PathBuf::from(value(KeepField::At)),
            sessions: PathBuf::from(value(KeepField::Sessions)),
            key: Sha256::parse_hex(text(KeepField::Key)?)
                .map_err(|error| refused(format!("key: {error}")))?,
            name: StoreName::new(text(KeepField::Name)?.to_owned())
                .map_err(|error| refused(format!("name: {error}")))?,
            reads: PathBuf::from(value(KeepField::Reads)),
            seed: {
                let word = text(KeepField::Seed)?;
                Seed::named(word).ok_or_else(|| refused(format!("seed, {word}")))?
            },
        })
    }
}

impl WarmDir {
    /// whether the run worked in its key's slot, whose keep a build can hand over.
    pub(crate) fn in_slot(&self) -> bool {
        matches!(self.place, Some(Place::Slot { .. }))
    }

    /// this run's keep, taken out for the worktree's owner, which leaves the warm directory
    /// nothing to give back; none, and the directory as it was, when it isn't in its key's slot.
    pub(crate) fn hand(&mut self, name: &StoreName) -> Option<HandedKeep> {
        let Some(Place::Slot { key, records, lock }) = self
            .place
            .take_if(|place| matches!(place, Place::Slot { .. }))
        else {
            return None;
        };
        Some(HandedKeep {
            at: records.slot(&key),
            sessions: records.sessions.dir,
            lock,
            keeping: self.keeping.take(),
            key,
            name: name.clone(),
            reads: self.warm.reads.clone(),
            seed: self.seed,
        })
    }
}

impl HandedKeep {
    /// the name of the run's output, which its unit's spans go by in the owner's trace.
    pub(crate) fn name(&self) -> &StoreName {
        &self.name
    }

    /// how many command-line arguments [`HandedKeep::args`] gives.
    pub const ARGS: usize = KEEP_FIELDS.len();

    /// the lock file of the run's key, which the run's keep lets go.
    pub fn key_lock(&self) -> PathBuf {
        key_lock(&self.sessions, &self.key.to_hex())
    }

    /// the sessions directory the run's slot is in.
    pub(crate) fn slots(&self) -> &Path {
        &self.sessions
    }

    /// the keep's locks, its key's and its keeping lock, which a process the caller starts has to
    /// inherit at the descriptors they're at here, which [`HandedKeep::args`] names.
    pub fn locks(&self) -> impl Iterator<Item = std::os::fd::BorrowedFd<'_>> {
        std::iter::once(&self.lock)
            .chain(&self.keeping)
            .map(std::os::fd::AsFd::as_fd)
    }

    /// the keep as command-line arguments, for a process that inherits its locks.
    pub fn args(&self) -> [std::ffi::OsString; Self::ARGS] {
        KeepArgs {
            lock: std::os::fd::AsRawFd::as_raw_fd(&self.lock),
            keeping: self.keeping.as_ref().map(std::os::fd::AsRawFd::as_raw_fd),
            at: self.at.clone(),
            sessions: self.sessions.clone(),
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
            keeping,
            at,
            sessions,
            key,
            name,
            reads,
            seed,
        } = KeepArgs::parse(values)?;
        let adopt = |fd: std::os::fd::RawFd, what: &str| {
            // SAFETY: the caller promises each descriptor the values name is this process's and
            // unused.
            let adopted = unsafe { crate::ingest::adopt(fd) };
            adopted.map(File::from).map_err(|error| {
                EngineError::Handed(format!(
                    "a handed keep's {what} at descriptor {fd}: {error}"
                ))
            })
        };
        Ok(Self {
            at,
            sessions,
            lock: adopt(lock, "lock")?,
            keeping: keeping.map(|fd| adopt(fd, "keeping lock")).transpose()?,
            key,
            name,
            reads,
            seed,
        })
    }

    /// readies the run's keep in its key's slot, as a build's keep does, in the worktree whose
    /// roots are `worktree`, its record in `database`: walks and hashes its session, for
    /// [`keep_prepared`] to write and finish, or gives the slot back for a run that left nothing
    /// saying what it read and lets the key go. it reads and writes the slot, so its caller runs it
    /// only where file work may run, and keeps beside each other may be readied at once. `clock` is
    /// that of the sessions directory the slot is in, and `counters` says whether its hashes read
    /// their counters.
    pub(crate) fn prepare(
        self,
        (database, worktree): (&Database, &Path),
        (clock, counters): (Option<&Clock>, Counters),
    ) -> io::Result<Option<Prepared>> {
        let Self {
            at,
            sessions,
            lock,
            keeping,
            key,
            reads,
            seed,
            ..
        } = self;
        let clock = clock.ok_or_else(|| {
            io::Error::other("a slot's keep has no clock of its sessions directory")
        })?;
        let records = Records::new(
            crate::Sessions {
                dir: sessions,
                worktree: worktree.to_owned(),
            },
            database.clone(),
        );
        if read_if_there(&at.join(SESSION).join(&reads))?.is_none() {
            give_back_slot(&records, &key, clock)?;
            drop(lock);
            drop(keeping);
            return Ok(None);
        }
        // the slot's record is that of the session the run started from, which a seeded run
        // took there.
        let seeded = match seed {
            Seed::Own | Seed::Linked | Seed::Adopted => match records.read(&key)? {
                Some((_, Some(kept))) => Seeded::of(&kept),
                _ => Seeded::default(),
            },
            Seed::OwnCopy | Seed::Empty => Seeded::default(),
        };
        let slot = records.slot(&key);
        match fs::remove_file(slot.join(SEED)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let (recorded, row) = records.hashed(&key, clock, (&seeded.known, counters), now_ms())?;
        Ok(Some(Prepared {
            lock,
            keeping,
            session: slot.join(SESSION),
            recorded,
            row,
            seeded,
        }))
    }
}

#[cfg(test)]
impl HandedKeep {
    /// a keep handed for `key`'s slot among `sessions`, holding the key's lock as its run did: its
    /// session has a file of each of `sizes` bytes and the file saying what it read.
    pub(crate) fn planted(sessions: &Path, key: Sha256, sizes: &[usize]) -> Self {
        let hex = key.to_hex();
        let lock = try_key_lock(sessions, &hex)
            .unwrap()
            .expect("nothing else holds the key");
        let at = sessions.join(&hex);
        let session = at.join(SESSION);
        fs::create_dir_all(&session).unwrap();
        for (index, size) in sizes.iter().enumerate() {
            let fill = u8::try_from(index % 251).unwrap();
            fs::write(session.join(format!("f{index}")), vec![fill; *size]).unwrap();
        }
        fs::write(session.join("reads"), b"r").unwrap();
        Self {
            at,
            sessions: sessions.to_owned(),
            lock,
            keeping: None,
            key,
            name: StoreName::new(format!("u{}", &hex[..8])).unwrap(),
            reads: PathBuf::from("reads"),
            seed: Seed::Empty,
        }
    }
}

/// a handed keep walked and hashed, its session's row not written yet, holding its key's lock and
/// its keeping lock until [`keep_prepared`] has.
pub(crate) struct Prepared {
    lock: File,
    keeping: Option<File>,
    session: PathBuf,
    recorded: Recorded,
    row: KeptSession,
    seeded: Seeded,
}

/// writes the rows of `prepared`, in order, in transactions of `database` that each end once
/// `bound_ns` has passed since they began, so a build waiting on any one key waits for no more than
/// that past its own row, however dear a row turns out. as each transaction commits it lets each of
/// its keeps' key's lock go and then its keeping lock, so a run waiting on the keeping lock finds
/// the key free, and starts each one's writeback. returns each keep's work products kept from its
/// seed and when its parts ran, in `prepared`'s order. a write that fails lets every key not yet
/// written go as it is, for the next holder to give back.
///
/// it runs on the caller's thread alone. its caller hashes the rest of a pass on the data-parallel
/// pool meanwhile, and a job handed to that pool from here would wait behind every hash queued
/// there, holding the keys and the next transaction until the pass's last hash.
pub(crate) fn keep_prepared(
    database: &Database,
    prepared: Vec<Prepared>,
    bound_ns: u64,
) -> io::Result<Vec<(u64, KeepParts)>> {
    let mut rows: Vec<KeptSession> = prepared.iter().map(|keep| keep.row.clone()).collect();
    let mut made = Vec::with_capacity(prepared.len());
    let mut prepared = prepared.into_iter();
    while !rows.is_empty() {
        let ((count, rest), times) = database
            .write_timed(move |write| {
                written_until(bound_ns, rows, shikumi_trace::monotonic_ns, |row| {
                    write.keep_session(row)
                })
            })
            .map_err(state)?;
        rows = rest;
        // each key goes once its row is written, before any writeback: the writeback is a hint
        // that reads nothing the key guards, so no key waits on another keep's.
        let written: Vec<(PathBuf, Recorded, Seeded)> = prepared
            .by_ref()
            .take(count)
            .map(|keep| {
                let Prepared {
                    lock,
                    keeping,
                    session,
                    recorded,
                    seeded,
                    ..
                } = keep;
                drop(lock);
                drop(keeping);
                (session, recorded, seeded)
            })
            .collect();
        made.extend(written.into_iter().map(|(session, recorded, seeded)| {
            let mut parts = recorded.parts;
            parts.written = times;
            let started = shikumi_trace::monotonic_ns();
            start_writeback(&session, &recorded.hashed);
            parts.writeback = (started, shikumi_trace::monotonic_ns());
            let reused = recorded
                .files
                .iter()
                .filter(|(name, stat)| seeded.kept(name, stat))
                .count();
            (u64::try_from(reused).unwrap_or(u64::MAX), parts)
        }));
    }
    Ok(made)
}

/// writes `rows` in order with `write` until `bound_ns` has passed on `now` since it began, one row
/// at least, and gives back how many it wrote and the rows it left. a row's cost is known only once
/// it's written, so the bound is checked before each row after the first: a transaction runs past
/// it by its last row at most, never by the cost an earlier transaction's rows predicted.
fn written_until<R, E>(
    bound_ns: u64,
    rows: Vec<R>,
    now: impl Fn() -> u64,
    mut write: impl FnMut(&R) -> Result<(), E>,
) -> Result<(usize, Vec<R>), E> {
    let began = now();
    let mut count = 0;
    for row in &rows {
        if count > 0 && now().saturating_sub(began) >= bound_ns {
            break;
        }
        write(row)?;
        count += 1;
    }
    let mut rows = rows;
    let rest = rows.split_off(count);
    Ok((count, rest))
}

#[cfg(test)]
mod tests {
    use shikumi_testing::runtime;

    use super::*;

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
            _inputs: &[shikumi_derivation::StorePath],
        ) -> Result<shikumi_action::Action, String> {
            Err("seeding asks for no action".to_owned())
        }
    }

    /// a worktree's sessions in `directory`, its roots made, with a database of its own in the
    /// boot `boot` names, written to a file there.
    fn records_in(directory: &Path, worktree: &str, boot: &str) -> Records {
        let roots = directory.join(worktree).join("roots");
        fs::create_dir_all(&roots).unwrap();
        let sessions = directory.join("sessions").join(worktree);
        fs::create_dir_all(&sessions).unwrap();
        let boot_id = directory.join(format!("boot-{boot}"));
        fs::write(&boot_id, boot).unwrap();
        let database = Database::open(&directory.join("state.sqlite"))
            .unwrap()
            .with_boot(shikumi_state::Boot::at(&boot_id));
        Records::new(
            crate::Sessions {
                dir: sessions,
                worktree: roots,
            },
            database,
        )
    }

    fn key(n: u8) -> Sha256 {
        Sha256::from_bytes([n; 32])
    }

    /// a slot for `key` as a keep leaves one, holding `state` and a reads file, recorded.
    fn slot(records: &Records, key: &Sha256, state: &str) {
        let session = records.slot(key).join(SESSION);
        let _ = shikumi_tree::remove_tree(&records.slot(key));
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("state"), state).unwrap();
        fs::write(session.join("reads"), "env").unwrap();
        recorded(records, key);
    }

    fn recorded(records: &Records, key: &Sha256) {
        let clock = records.clock().unwrap();
        records
            .record(key, &clock, &Known::default(), now_ms())
            .unwrap();
    }

    fn clock(records: &Records) -> Clock {
        records.clock().unwrap()
    }

    // a unit's seeding is timed from the start its caller stamped as the unit's work began, so
    // what the caller did before asking, planted here as a pause, is inside the step and not
    // between spans.
    #[test]
    fn seeding_starts_at_the_start_its_caller_stamped() {
        let directory = tempfile::tempdir().unwrap();
        let store = Arc::new(shikumi_transport::MemoryStore::default());
        let config = crate::config::config(
            store.dir().clone(),
            directory.path(),
            std::num::NonZeroUsize::MIN,
            crate::Choice::Derivations,
        );
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let plan = Seeding {
            units: vec![crate::Unit {
                name: "seeded".to_owned(),
                inputs: Vec::new(),
            }],
        };
        let warm_store = WarmStore::new(None, directory.path().join("own"));
        let unit = UnitName::new("seeded").unwrap();
        let trace = Trace::start();
        let (warnings, leftovers, counts) =
            (Mutex::new(Vec::new()), Leftovers::new(), Counts::default());
        let stamped = runtime().block_on(async {
            let (engine, _) = crate::Engine::new(store, database, config).await.unwrap();
            let context = Context {
                store: &warm_store,
                plan: &Arc::new(plan),
                unit: &unit,
                trace: &trace,
                warnings: &warnings,
                leftovers: &leftovers,
                counts: &counts,
            };
            let warm = Warm {
                key: key(0x5d),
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
                    (true, crate::owned::Placement::Work),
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

    fn checks_out(records: &Records, key: &Sha256) -> bool {
        matches!(
            check(records, key, &clock(records)).unwrap(),
            Checked::Holds(_)
        )
    }

    // a kept session checks out until something writes it: a file changed, even to the same
    // size, a file added and a file removed each make it a miss.
    #[test]
    fn a_session_written_since_it_was_kept_no_longer_checks_out() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let session = records.slot(&key(1)).join(SESSION);
        let fresh = || {
            slot(&records, &key(1), "graph");
            assert!(checks_out(&records, &key(1)), "a session as kept didn't");
        };
        fresh();
        fs::write(session.join("state"), "grapH").unwrap();
        assert!(!checks_out(&records, &key(1)), "a changed file checked out");
        fresh();
        fs::write(session.join("extra"), "").unwrap();
        assert!(!checks_out(&records, &key(1)), "an added file checked out");
        fresh();
        fs::remove_file(session.join("state")).unwrap();
        assert!(!checks_out(&records, &key(1)), "a removed file checked out");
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
            matches!(try_key_lock(sessions, key), Ok(None))
        });
        assert!(held, "the child never took the key's lock");
        holder
    }

    fn read_of(found: &Found) -> Option<&str> {
        match found {
            Found::Session { read, .. } => read.as_deref(),
            _ => None,
        }
    }

    // a transaction writes rows until the late bound has passed since it began, one row at least,
    // whatever the rows before it cost: after three rows of 1 ms, one of 20 ms ends its
    // transaction, and no transaction runs past the bound by more than its last row. the rows go
    // once each, in order.
    #[test]
    fn a_dear_row_after_cheap_ones_ends_its_transaction() {
        const MS: u64 = 1_000_000;
        let costs: Vec<u64> = [1, 1, 1, 20, 1, 1, 1, 1, 1, 1, 1]
            .iter()
            .map(|ms| ms * MS)
            .collect();
        let clock = std::cell::Cell::new(0u64);
        let (mut rows, mut transactions) = (costs.clone(), Vec::new());
        while !rows.is_empty() {
            let began = clock.get();
            let mut written = Vec::new();
            let (count, rest) = written_until(
                5 * MS,
                rows,
                || clock.get(),
                |cost: &u64| {
                    clock.set(clock.get() + cost);
                    written.push(*cost);
                    Ok::<(), ()>(())
                },
            )
            .unwrap();
            assert_eq!(count, written.len());
            let last = *written.last().expect("a transaction writes a row at least");
            assert!(
                clock.get() - began - last < 5 * MS,
                "a transaction went on past the bound: {written:?}"
            );
            transactions.push(written);
            rows = rest;
        }
        assert_eq!(transactions.concat(), costs);
        assert_eq!(transactions[0], [MS, MS, MS, 20 * MS]);
    }

    // with every thread of the data-parallel pool busy, as each is while the rest of an owner's
    // pass hashes, a transaction's keeps are still written and their keys let go: the writer
    // waits on nothing the pool runs, so a key readied early isn't held until the pass's last
    // hash.
    #[test]
    fn a_transaction_lets_its_keys_go_while_every_pool_thread_is_busy() {
        use std::sync::Condvar;
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (sessions, worktree) = (
            directory.path().join("sessions"),
            directory.path().join("roots"),
        );
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&worktree).unwrap();
        let clock = clock_in(&sessions).unwrap();
        let keys = [key(1), key(2)];
        let prepared: Vec<Prepared> = keys
            .iter()
            .map(|key| {
                HandedKeep::planted(&sessions, *key, &[1, 1])
                    .prepare((&database, &worktree), (Some(&clock), Counters::Unread))
                    .unwrap()
                    .expect("a planted keep says what its run read")
            })
            .collect();
        // every pool thread holds until the test lets it go, counting itself in first.
        let held = Arc::new((Mutex::new((0usize, false)), Condvar::new()));
        shikumi_parallel::rayon::spawn_broadcast({
            let held = held.clone();
            move |_| {
                let (state, changed) = &*held;
                let mut state = state.lock().unwrap();
                state.0 += 1;
                changed.notify_all();
                while !state.1 {
                    state = changed.wait(state).unwrap();
                }
            }
        });
        let threads = shikumi_parallel::rayon::current_num_threads();
        {
            let (state, changed) = &*held;
            let _all = changed
                .wait_while(state.lock().unwrap(), |state| state.0 < threads)
                .unwrap();
        }
        let let_go = |held: &(Mutex<(usize, bool)>, Condvar)| {
            held.0.lock().unwrap().1 = true;
            held.1.notify_all();
        };
        let database = &database;
        let written = std::thread::scope(|scope| {
            let (done, finished) = std::sync::mpsc::channel();
            scope.spawn(move || {
                let written = keep_prepared(database, prepared, shikumi_trace::SCHEDULING_BOUND_NS)
                    .map(|made| made.len());
                let _ = done.send(written.is_ok_and(|count| count == 2));
            });
            let written = finished.recv_timeout(Duration::from_secs(20));
            let_go(&held);
            written
        });
        assert_eq!(
            written,
            Ok(true),
            "the transaction waited on the pool, whose threads were all busy"
        );
        for key in keys {
            assert!(
                try_key_lock(&sessions, &key.to_hex()).unwrap().is_some(),
                "a written keep kept its key"
            );
        }
    }

    // a slot a build lets go unfinished is given back with its key's keeping lock held, from when
    // it's let go until it's back and its key's lock is free, so the worktree's next build of the
    // key waits for that give-back as for a keep in flight; a run that holds the key marks nothing,
    // so a build finding it held still goes on without waiting.
    #[test]
    fn a_slot_let_go_is_given_back_under_its_keeping_lock() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let key = key(2);
        slot(&records, &key, "seed");
        let hex = key.to_hex();
        let lock = try_key_lock(&records.sessions.dir, &hex).unwrap().unwrap();
        let keeping = keeping_lock(&records.sessions.dir, &hex);
        let marked = |path: &Path| {
            let file = shikumi_state::lock::open(path).unwrap();
            match file.try_lock_shared() {
                Ok(()) => false,
                Err(std::fs::TryLockError::WouldBlock) => true,
                Err(std::fs::TryLockError::Error(error)) => panic!("{error}"),
            }
        };
        assert!(!marked(&keeping), "a run holding its key marked it");
        let leftovers = Leftovers::new();
        leftovers.push(
            Place::Slot {
                key,
                records: records.clone(),
                lock,
            },
            None,
        );
        assert!(
            marked(&keeping),
            "a slot let go wasn't marked while its give-back was in flight"
        );
        let warnings = Mutex::new(Vec::new());
        runtime().block_on(leftovers.give_back(&warnings));
        assert!(!marked(&keeping), "a slot given back stayed marked");
        assert!(
            try_key_lock(&records.sessions.dir, &hex).unwrap().is_some(),
            "a slot given back kept its key"
        );
    }

    // a run whose keep was marked, let go before it's kept, hands its own mark to the give-back
    // rather than taking the lock again, which would wait on that mark for ever; the mark goes
    // once the slot is back.
    #[test]
    fn a_marked_run_let_go_is_given_back_under_its_own_mark() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let key = key(2);
        slot(&records, &key, "seed");
        let hex = key.to_hex();
        let lock = try_key_lock(&records.sessions.dir, &hex).unwrap().unwrap();
        let keeping = keeping_lock(&records.sessions.dir, &hex);
        let marked = shikumi_state::lock::take(&keeping, |_| {})
            .unwrap()
            .into_file();
        let leftovers = Leftovers::new();
        let (pushed, pushing) = std::sync::mpsc::channel();
        let handing = Arc::clone(&leftovers);
        let place = Place::Slot {
            key,
            records: records.clone(),
            lock,
        };
        std::thread::spawn(move || {
            handing.push(place, Some(marked));
            pushed.send(()).unwrap();
        });
        assert!(
            pushing
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok(),
            "a marked run let go waited on its own mark"
        );
        runtime().block_on(leftovers.give_back(&Mutex::new(Vec::new())));
        assert!(
            shikumi_state::lock::try_take(&keeping).unwrap().is_some(),
            "a marked run given back kept its mark"
        );
    }

    // a run that fails leaves the session it took as rustc leaves one, the seed's finished session
    // as it was and a working one beside it, its reads file removed as the builder removes it, and
    // gives it back with that file: it seeds the next run, which reads the seed's bytes, while a
    // file written after it was given back is still a miss. one where rustc finished a session of
    // its own isn't the seed any more, and goes.
    #[test]
    fn a_session_given_back_after_a_failed_run_seeds_the_next_and_a_later_write_is_a_miss() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let key = key(2);
        let held = records.slot(&key);
        slot(&records, &key, "seed");
        let kept = held.join(SESSION);
        fs::create_dir_all(kept.join("krate/s-old")).unwrap();
        fs::write(kept.join("krate/s-old/query"), "old").unwrap();
        recorded(&records, &key);
        let reads = Path::new("reads");
        let clock = clock(&records);
        let lock = try_key_lock(&records.sessions.dir, &key.to_hex())
            .unwrap()
            .unwrap();
        let found = take(&records, &key, reads, &clock).unwrap();
        assert!(matches!(found, Found::Session { ref seeded, .. } if !seeded.inodes.is_empty()));
        fs::remove_file(kept.join("reads")).unwrap();
        let working = kept.join("krate/s-new-working");
        fs::create_dir_all(&working).unwrap();
        fs::hard_link(kept.join("krate/s-old/query"), working.join("query")).unwrap();
        fs::write(working.join("partial"), "half").unwrap();
        give_back_slot(&records, &key, &clock).unwrap();
        assert!(!held.join(SEED).exists(), "the seed record stayed");
        let found = take(&records, &key, reads, &clock).unwrap();
        assert_eq!(
            read_of(&found),
            Some("env"),
            "a session given back after a failed run didn't seed the next with its reads"
        );
        assert_eq!(fs::read_to_string(kept.join("state")).unwrap(), "seed");
        give_back_slot(&records, &key, &clock).unwrap();
        fs::write(kept.join("state"), "written").unwrap();
        let found = take(&records, &key, reads, &clock).unwrap();
        assert!(
            matches!(found, Found::Unusable(_)),
            "a session written after it was given back seeded a run"
        );
        slot(&records, &key, "seed");
        take(&records, &key, reads, &clock).unwrap();
        fs::create_dir_all(kept.join("krate/s-new")).unwrap();
        give_back_slot(&records, &key, &clock).unwrap();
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
        let records = records_in(directory.path(), "w", "one");
        let key = key(1);
        slot(&records, &key, "seed");
        let reads = Path::new("reads");
        let clock = clock(&records);
        take(&records, &key, reads, &clock).unwrap();
        fs::remove_file(records.slot(&key).join(SESSION).join("reads")).unwrap();
        let found = take(&records, &key, reads, &clock).unwrap();
        assert_eq!(
            read_of(&found),
            Some("env"),
            "a killed holder's session didn't seed the next run as given back"
        );
    }

    // a key another run holds is that run's whatever its process looks like from here: a run
    // that keeps its session goes to a directory of its own, a copy goes without the session, and
    // the bound leaves the slot, until the holder ends.
    #[test]
    fn a_key_another_run_holds_is_passed_over() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let key = key(4);
        slot(&records, &key, "s");
        let mut holder = held_elsewhere(&records.sessions.dir, &key.to_hex());
        let reads = Path::new("reads");
        let own = directory.path().join("own").join("0");
        let placing = || {
            place(
                (Some(records.clone()), own.clone()),
                (&key, reads),
                true,
                None,
            )
        };
        let (placed, found) = placing().unwrap();
        assert!(matches!(placed, Place::Own { .. }));
        assert!(matches!(found[..], [Ok(Found::Held)]));
        let copied = copy_slot(&records, &key, &own, reads, &clock(&records)).unwrap();
        assert!(matches!(copied, Found::Held) && !own.exists());
        let past = (SystemTime::now(), Duration::ZERO, 0);
        assert_eq!(bound(&records, &records.sessions.dir, past).unwrap(), 0);
        assert!(records.slot(&key).exists());
        holder.kill().unwrap();
        holder.wait().unwrap();
        let (placed, found) = placing().unwrap();
        assert!(matches!(placed, Place::Slot { .. }));
        assert!(matches!(found[..], [Ok(Found::Session { .. })]));
    }

    // slots nothing used for longer than the bound's age go whatever their number, and past the
    // cap the ones used longest ago go too; the bound reads no build's size.
    #[test]
    fn slots_go_by_their_last_use_not_by_a_build_s_size() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let keys: Vec<Sha256> = (0..4u8).map(key).collect();
        let now = SystemTime::now();
        let now_ms = now_ms();
        for (age, key) in keys.iter().enumerate() {
            slot(&records, key, "s");
            let used = now_ms - 60_000 * (4 - age as i64);
            let (dir, key) = (records.sessions.dir.clone(), *key);
            records
                .database
                .write(move |write| write.use_session(&dir, &key, used))
                .unwrap();
        }
        let aside = records.sessions.dir.clone();
        let bounded = |unused: u64, cap: usize| {
            bound(&records, &aside, (now, Duration::from_secs(unused), cap)).unwrap()
        };
        assert_eq!(bounded(3600, 8), 0);
        assert_eq!(bounded(150, 8), 2);
        assert_eq!(bounded(3600, 1), 1);
        let left: Vec<bool> = keys.iter().map(|key| records.slot(key).exists()).collect();
        assert_eq!(left, [false, false, false, true]);
        let lock = key_lock(&records.sessions.dir, &keys[0].to_hex());
        assert!(!lock.exists());
        let rows = records.read(&keys[0]).unwrap();
        assert!(rows.is_none(), "a bounded slot's record stayed");
    }

    // a build that ran no unit leaves even a slot past the bound's age for the next build that
    // runs one, which removes it.
    #[test]
    fn only_a_build_that_ran_a_unit_bounds_the_slots() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let key = key(7);
        slot(&records, &key, "s");
        let old = now_ms() - i64::try_from(UNUSED.as_millis()).unwrap() - 60_000;
        let dir = records.sessions.dir.clone();
        records
            .database
            .write(move |write| write.use_session(&dir, &key, old))
            .unwrap();
        let warm = WarmStore::new(Some(records.clone()), directory.path().join("scratch"));
        runtime().block_on(warm.tidy(false)).unwrap();
        assert!(records.slot(&key).exists());
        runtime().block_on(warm.tidy(true)).unwrap();
        assert!(!records.slot(&key).exists());
    }

    // a slot that changed, or whose record can't be read, is a miss with a reason, and it's gone
    // afterwards, so it never fails a build and warns once: on the path that works in it and the
    // one that copies it.
    #[test]
    fn an_unusable_slot_is_a_miss_once_on_either_path() {
        for keeps in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let records = records_in(directory.path(), "w", "one");
            let key = key(2);
            let reads = Path::new("reads");
            let found = |own: &str| {
                let own = directory.path().join(own);
                let (place, found) =
                    place((Some(records.clone()), own), (&key, reads), keeps, None).unwrap();
                drop(place);
                found.into_iter().next().unwrap().unwrap()
            };
            slot(&records, &key, "s");
            fs::write(records.slot(&key).join(SESSION).join("state"), "changed").unwrap();
            assert!(matches!(found("a"), Found::Unusable(_)), "keeps {keeps}");
            assert!(!records.slot(&key).join(SESSION).exists(), "keeps {keeps}");
            assert!(matches!(found("b"), Found::None), "keeps {keeps}");
            // a record that doesn't read is unusable too, not an error.
            slot(&records, &key, "s");
            let row = KeptSession {
                key,
                sessions: records.sessions.dir.clone(),
                worktree: records.sessions.worktree.clone(),
                kept_ms: 1,
                record: vec![0xff, 0xfe],
            };
            records
                .database
                .write(move |write| write.keep_session(&row))
                .unwrap();
            assert!(matches!(found("c"), Found::Unusable(_)), "keeps {keeps}");
        }
    }

    // two engines in one process never make the same directory of a run's own.
    #[test]
    fn two_engines_in_one_process_never_share_a_run_directory() {
        let directory = tempfile::tempdir().unwrap();
        let records = records_in(directory.path(), "w", "one");
        let (a, b) = (
            WarmStore::new(Some(records.clone()), directory.path().join("a")),
            WarmStore::new(Some(records), directory.path().join("a")),
        );
        let work = crate::owned::Placement::Work;
        assert_ne!(a.own_dir(work), b.own_dir(work));
    }

    /// a keep in `directory`'s slot whose lock is a file there, opened inheritable, as one a
    /// build left open across its exec is in the owner it started.
    fn inherited_keep(directory: &Path, seed: Seed) -> HandedKeep {
        let opened = File::create(directory.join("key.lock")).unwrap();
        // SAFETY: F_DUPFD copies the open descriptor to a new one without close-on-exec.
        let copy =
            unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&opened), libc::F_DUPFD, 0) };
        assert!(copy >= 0, "{}", io::Error::last_os_error());
        // SAFETY: fcntl just opened `copy` for the test, and nothing else owns it.
        let lock = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(copy) };
        HandedKeep {
            at: directory.join(format!("{:064x}", 1)),
            sessions: directory.to_owned(),
            lock,
            keeping: None,
            key: key(1),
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
        for &seed in Seed::ALL {
            let keep = inherited_keep(directory.path(), seed);
            let (at, sessions, key, name, reads) = (
                keep.at.clone(),
                keep.sessions.clone(),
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
                    read.at,
                    read.sessions,
                    read.key,
                    read.name,
                    read.reads,
                    read.seed
                ),
                (at, sessions, key, name, reads, seed)
            );
            assert!(matches!(
                KeepArgs::parse(&args[1..]),
                Err(EngineError::Handed(_))
            ));
        }
    }

    // the owner adopts a key's lock the build left open across its exec, and a program the owner
    // starts must not inherit it: it would hold the key past the owner's own end.
    #[test]
    fn an_adopted_lock_closes_across_the_owner_s_own_execs() {
        let directory = tempfile::tempdir().unwrap();
        let args = handed_args(inherited_keep(directory.path(), Seed::Own));
        // SAFETY: `handed_args` let go of the lock's descriptor for this read.
        let keep = unsafe { HandedKeep::from_args(&args) }.unwrap();
        // SAFETY: F_GETFD only reads the flags of the keep's open lock.
        let flags =
            unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&keep.lock), libc::F_GETFD) };
        assert!(flags >= 0, "{}", io::Error::last_os_error());
        assert_ne!(
            flags & libc::FD_CLOEXEC,
            0,
            "the adopted lock stays open across the owner's execs"
        );
    }

    /// this process and every process under it that has the file at `path` open, by pid and
    /// name: a lock on an open file stays held while any copy of it is open, in this process or
    /// in a child that inherited one.
    fn openers(path: &Path) -> Vec<(u32, String)> {
        let Ok(wanted) = std::fs::canonicalize(path) else {
            return Vec::new();
        };
        let parents: Vec<(u32, u32, String)> = std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(|entry| {
                let pid: u32 = entry.ok()?.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
                let (name, mut fields) = shikumi_parallel::sched::stat_fields(&stat)?;
                let ppid = std::str::from_utf8(fields.nth(1)?).ok()?.parse().ok()?;
                Some((pid, ppid, String::from_utf8_lossy(name).into_owned()))
            })
            .collect();
        let mut under = vec![std::process::id()];
        let mut at = 0;
        while let Some(&parent) = under.get(at) {
            under.extend(
                parents
                    .iter()
                    .filter(|(_, ppid, _)| *ppid == parent)
                    .map(|(pid, ..)| *pid),
            );
            at += 1;
        }
        parents
            .into_iter()
            .filter(|(pid, ..)| under.contains(pid))
            .filter(|(pid, ..)| {
                std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
                    fds.filter_map(Result::ok)
                        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|open| open == wanted))
                })
            })
            .map(|(pid, _, name)| (pid, name))
            .collect()
    }

    // a build that arrives while a dropped build hands its sessions back waits for that
    // give-back, its keys alone, and seeds from them, as a build stopped and started again at once
    // does. the slow build is dropped once its units hold both keys, so the next build arrives
    // inside the give-back whatever either takes. each wait names itself on stderr as it's
    // entered, which nextest prints for a test past its deadline: a hang says which wait, and for
    // the arriving build's, who held each key's keeping lock, and whether the dropped build's
    // give-back had run. it's here rather than among the warm integration tests to read the
    // leftovers' probe.
    #[test]
    fn a_build_arriving_during_a_dropped_build_s_give_back_seeds_from_it() {
        use crate::world::{Many, World, seeds_of};
        let world = World::new();
        runtime().block_on(async {
            let sessions = world.sessions("a");
            let engine = world.engine(Some(sessions.clone())).await;
            world
                .built(&engine, Many::new(&world.store, &[1, 2], "first"))
                .await;
            let keys = [1u8, 2].map(|key| Sha256::from_bytes([key; 32]));
            let slow = Many {
                slow: Some("5"),
                ..Many::new(&world.store, &[1, 2], "second")
            };
            let trace = Arc::new(Trace::start());
            let building = engine.build(Arc::new(slow), &trace, Chain::start());
            // read from the kernel's lock table, never by taking a key, which a run would then
            // find held and go on unseeded.
            let both_held = async {
                while !keys
                    .iter()
                    .all(|key| crate::locks::state(&sessions.key_lock(key)).held)
                {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            };
            eprintln!("waiting: the slow build's runs to hold both keys, or the build to end");
            tokio::select! {
                _ = building => panic!("the slow build finished"),
                () = both_held => {}
            }
            eprintln!("waiting: the arriving build, inside the dropped build's give-back");
            for key in &keys {
                eprintln!(
                    "  key {}: its lock {:?}, its keeping lock {:?}",
                    key.to_hex(),
                    crate::locks::listed(&sessions.key_lock(key)),
                    crate::locks::listed(&sessions.keeping_lock(key))
                );
            }
            let arriving = Arc::new(Trace::start());
            let building = engine.build(
                Arc::new(Many::new(&world.store, &[1, 2], "fourth")),
                &arriving,
                Chain::start(),
            );
            tokio::pin!(building);
            // a bound for printing what holds each key, never for failing: the build may take as
            // long as it takes, and a hang is still nextest's deadline's.
            let again = loop {
                tokio::select! {
                    built = &mut building => break built.unwrap(),
                    () = tokio::time::sleep(std::time::Duration::from_secs(10)) => {
                        print_holders(&sessions, &keys);
                    }
                }
            };
            let finished = arriving.finish().unwrap();
            for span in finished
                .spans
                .iter()
                .filter(|span| span.step() == Step::SeedWait)
            {
                eprintln!(
                    "  the arriving build's seed wait for {:?}: {} ns to {} ns",
                    span.unit(),
                    span.start_ns(),
                    span.end_ns()
                );
            }
            for wait in &finished.waits {
                eprintln!("  the arriving build's wait line: {wait:?}");
            }
            assert_eq!(
                seeds_of(&world, &again).await,
                ["first", "first"],
                "a build started during a dropped build's give-back ran unseeded"
            );
            let held: Vec<&String> = again
                .warnings
                .iter()
                .filter(|warning| warning.contains("another run of its key holds it"))
                .collect();
            assert_eq!(
                held,
                Vec::<&String>::new(),
                "a give-back was warned as a run"
            );
        });
    }

    /// for each of `keys`, its keeping lock as the kernel's lock table lists it and the processes
    /// with it open, and for every build's leftovers, the let-go places they hold and whether their
    /// drop handed the rest on and that work started.
    fn print_holders(sessions: &crate::Sessions, keys: &[Sha256]) {
        for key in keys {
            let keeping = sessions.keeping_lock(key);
            let state = crate::locks::state(&keeping);
            eprintln!(
                "  still waiting; key {}: its keeping lock held {}, waited on {}, open in {:?}",
                key.to_hex(),
                state.held,
                state.waited_on,
                openers(&keeping)
            );
        }
        for (build, seen) in probe::BUILDS.lock().unwrap().iter().enumerate() {
            eprintln!(
                "  build {build}'s leftovers: let go {:?}, handed on {}, started {}",
                seen.let_go.lock().unwrap(),
                seen.handed.load(Ordering::SeqCst),
                seen.started.load(Ordering::SeqCst)
            );
        }
    }
}
