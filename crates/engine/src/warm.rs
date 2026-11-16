//! the owned sandbox's warm state: where a unit's warm directory comes from before its program
//! runs, and what's done with the one it leaves. the order a build seeds from, what's published and
//! when, and the bounds on the sessions directory are in docs/explanation/architecture.md, under
//! Rust below the crate.
//!
//! a worktree's sessions sit in its sessions directory, one per key, each a `session` directory
//! and the stats recorded when it was kept, under a lock file of the key's own. a run's directory
//! is made beside them, under `.runs`, so taking and keeping a session are renames on one
//! filesystem. the stats are what make a session written after it was kept a miss: rustc 1.99.0
//! loads whatever session directory it's given without checking its contents
//! (`rustc_incremental/src/persist/load.rs` checks only the compiler and its options). they're
//! shikumi-stat's stat cache, by its rule for a file changed in the tick it was recorded in; what
//! they catch, and what they don't, is in docs/explanation/architecture.md, under Integrity.
//!
//! every run claims its directory with a lock held for as long as it runs, `<run>.lock` beside it,
//! which also covers its streamed NAR and the slot it retires. the kernel drops the lock when its
//! holder ends, killed or not, so whatever finds a run's lock free knows its owner is gone,
//! whichever pid namespace either is in, and a pid used again changes nothing.
//!
//! a run that took the worktree's session keeps what giving it back needs in one file in its
//! directory, [`SEED`], until the run finishes. why the session it took is still whole however the
//! run ends, and how it goes back to the worktree, are in docs/explanation/architecture.md, under
//! Rust below the crate.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use shikumi_derivation::{References, Sha256, StoreName, StorePath};
use shikumi_state::{Database, Shareable, Snapshot};
use shikumi_trace::{Chain, Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::plan::{Plan, Warm};
use crate::{Core, EngineError, blocking};

/// in a kept session's directory, the session itself.
const SESSION: &str = "session";
/// in a kept session's directory, the stats of `session`'s files, recorded when it was kept.
const STATS: &str = "stats.json";
/// in a run's directory, a [`SeedRecord`]: what giving its seed back needs that the run can change,
/// written once as the seed is taken, so taking it costs one file.
const SEED: &str = "seed";
/// in a sessions directory, where runs' directories are made, out of the way of the keys.
const RUNS: &str = ".runs";
/// beside a run's directory, its lock, held for the run's life, and the name a new one is locked
/// under before it's renamed into place, so no sweep ever sees an unlocked claim.
const OWNER: &str = "lock";
const CLAIM: &str = "claim";
/// beside a run's directory, its session's NAR while it's streamed to the store, the run's under
/// its lock.
const NAR: &str = "nar";
/// beside a run's directory while its session is lent to its output, where the session is, so
/// whatever finds the run ended takes the session back from there before giving it back.
const LENT: &str = "lent";
/// beside a key's slot, the file whose lock covers taking, keeping and removing it.
const LOCK: &str = ".lock";
/// in a sessions directory, what the clock that times a kept session's stats is read through.
const CLOCK: &str = ".clock";
/// how long a slot nothing took, copied or kept stays: long enough for every selection and
/// configuration a worktree switches between, short enough that a toolchain or flag change's
/// orphans go.
const UNUSED: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// the most slots a worktree keeps, whatever their use: a backstop for a workspace whose keys
/// change faster than [`UNUSED`] retires them.
const SLOTS: usize = 8192;

/// every run directory and retired slot a process makes is numbered from this one counter, so no
/// two of them share a name whichever engine or build of the process made them.
static NEXT: AtomicU64 = AtomicU64::new(0);

fn next_name(prefix: &str) -> String {
    format!(
        "{prefix}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// where warm directories come from and go to, for one engine.
#[derive(Debug)]
pub(crate) struct WarmStore {
    /// the worktree's sessions directory, when the build has a worktree.
    sessions: Option<PathBuf>,
    /// where a run's directory is made when there's no sessions directory.
    scratch: PathBuf,
    /// publishes in flight at once: each streams a session through a file, so this bounds the
    /// disk and the threads publishing takes, not memory.
    publishing: Semaphore,
    /// the clock every session the build keeps is timed by, opened by the first keep.
    clock: std::sync::OnceLock<Option<Arc<shikumi_stat::Clock>>>,
}

/// what a run's warm directory was seeded from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Seed {
    /// the worktree's own latest session for the key, taken whole.
    Own,
    /// a copy of the worktree's own session, for a run that leaves none to keep in its place.
    OwnCopy,
    /// the store snapshot recorded for the key.
    Snapshot,
    /// nothing: a first build, a new key, or a seed that didn't check out.
    Empty,
}

impl Seed {
    /// how a finished run's session is published to the store, if it is: only a run that didn't
    /// start from its worktree's own session publishes, and only one from an empty start may be
    /// shared.
    fn publishes(self) -> Option<Shareable> {
        match self {
            Self::Own | Self::OwnCopy => None,
            Self::Snapshot => Some(Shareable::Local),
            Self::Empty => Some(Shareable::Yes),
        }
    }

    /// whether a finished run's session becomes the worktree's: not one seeded from a copy, which
    /// stops before it has a session to keep.
    fn keeps(self) -> bool {
        match self {
            Self::Own | Self::Snapshot | Self::Empty => true,
            Self::OwnCopy => false,
        }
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

/// run directories a build couldn't finish or give back where they stood, such as a run whose
/// task a sibling's failure cancelled. the build gives them back before it returns; one dropped
/// before then gives back what's left as it goes.
#[derive(Debug)]
pub(crate) struct Leftovers {
    sessions: Option<PathBuf>,
    dirs: Mutex<Vec<(PathBuf, Owner)>>,
}

impl Leftovers {
    pub(crate) fn new(store: &WarmStore) -> Arc<Self> {
        Arc::new(Self {
            sessions: store.sessions.clone(),
            dirs: Mutex::new(Vec::new()),
        })
    }

    /// a build without the owned sandbox's leftovers, which never has any.
    pub(crate) fn none() -> Arc<Self> {
        Arc::new(Self {
            sessions: None,
            dirs: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, run: PathBuf, owner: Owner) {
        self.dirs
            .lock()
            .expect("no panic holds the build's leftovers")
            .push((run, owner));
    }

    /// gives back every leftover run directory, on the blocking pool.
    pub(crate) async fn give_back(&self, warnings: &Mutex<Vec<String>>) {
        let dirs = std::mem::take(
            &mut *self
                .dirs
                .lock()
                .expect("no panic holds the build's leftovers"),
        );
        if dirs.is_empty() {
            return;
        }
        let sessions = self.sessions.clone();
        let failed = blocking(move || {
            dirs.into_iter()
                .filter_map(|(run, owner)| finish_run(sessions.as_deref(), &run, owner).err())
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
        let dirs = std::mem::take(self.dirs.get_mut().expect("no panic holds the leftovers"));
        if dirs.is_empty() {
            return;
        }
        // only a dropped build gets here with directories left; nothing is left to await the
        // work, and a failure leaves what the next build's sweep gives back.
        let sessions = self.sessions.clone();
        let give = move || {
            for (run, owner) in dirs {
                let _ = finish_run(sessions.as_deref(), &run, owner);
            }
        };
        shikumi_sandbox::after_drop(give);
    }
}

/// one run's warm directory. however it's dropped without being finished, it goes to the build's
/// leftovers, which give its seed back.
#[derive(Debug)]
pub(crate) struct WarmDir {
    run: Option<PathBuf>,
    owner: Option<Owner>,
    pub(crate) seed: Seed,
    /// the files the worktree's session it took held, which the work products rustc keeps from it
    /// share.
    seeded: Seeded,
    pub(crate) warm: Warm,
    leftovers: Arc<Leftovers>,
}

impl WarmDir {
    fn run(&self) -> &Path {
        self.run
            .as_deref()
            .expect("a warm directory is set until it's kept or given back")
    }

    /// the session, where it is between runs.
    pub(crate) fn session(&self) -> PathBuf {
        self.run().join(SESSION)
    }

    /// what a run needs to lend its session to its output and take it back.
    pub(crate) fn loan(&self) -> Loan {
        Loan {
            run: self.run().to_owned(),
            in_output: self.warm.in_output.clone(),
        }
    }
}

/// a run's session's way into its output and back, apart from the run's claim on it, so it can be
/// moved to the thread that renames it.
#[derive(Debug, Clone)]
pub(crate) struct Loan {
    run: PathBuf,
    in_output: PathBuf,
}

impl Loan {
    /// lends the session to a run whose output is the directory `output` on disk: renamed to
    /// the plan's name inside it, with a pointer beside the run's directory saying where it went,
    /// written first, so a run killed while it's lent is found again. a session that can't be
    /// renamed there fails the run rather than running it without its session, whose old reads
    /// would then be kept as this run's.
    pub(crate) fn lend(&self, output: &Path) -> io::Result<()> {
        let lent = output.join(&self.in_output);
        fs::write(beside(&self.run, LENT), lent.as_os_str().as_encoded_bytes())?;
        let renamed = fs::rename(self.run.join(SESSION), &lent);
        if renamed.is_err() {
            let _ = fs::remove_file(beside(&self.run, LENT));
        }
        renamed
    }

    /// takes the session back from the output `output` once its run has ended, before anything
    /// reads the output. a program that removed it leaves nothing to take back, and nothing of it
    /// in the output; any other failure leaves the session's name in the output, which is then no
    /// output anything may read, so the error is the run's. the pointer stays: other units'
    /// compilers may still run, and it goes with the run once the build's quiet comes, through
    /// [`come_home`], which finds the session already home.
    pub(crate) fn take_back(&self, output: &Path) -> io::Result<()> {
        let lent = output.join(&self.in_output);
        match fs::rename(&lent, self.run.join(SESSION)) {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && fs::symlink_metadata(&lent).is_err() =>
            {
                Ok(())
            }
            taken => taken.map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "taking its session back from {}, which the output then holds: {error}",
                        lent.display()
                    ),
                )
            }),
        }
    }
}

impl WarmDir {
    /// the run's directory and its claim, which whoever takes them finishes.
    fn take(&mut self) -> (PathBuf, Owner) {
        (
            self.run
                .take()
                .expect("a warm directory is set until it's kept or given back"),
            self.owner
                .take()
                .expect("a warm directory is claimed until it's kept or given back"),
        )
    }
}

impl Drop for WarmDir {
    fn drop(&mut self) {
        if let (Some(run), Some(owner)) = (self.run.take(), self.owner.take()) {
            self.leftovers.push(run, owner);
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

    /// whether the file `name`, with `stat`, is a work product kept from the seed.
    fn kept(&self, name: &str, stat: &shikumi_stat::Stat) -> bool {
        self.inodes.contains(&stat.inode()) && !self.names.contains(name)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.inodes.is_empty()
    }
}

/// a run's claim on its directory: the lock beside it, held until the run's done with everything
/// it owns.
#[derive(Debug)]
pub(crate) struct Owner {
    lock: PathBuf,
    _file: File,
}

/// beside `run`, the file named `<run>.<extension>`.
fn beside(run: &Path, extension: &str) -> PathBuf {
    let mut name = run.as_os_str().to_owned();
    name.push(".");
    name.push(extension);
    PathBuf::from(name)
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

/// claims `run` before anything of it exists: its lock is made and locked under another name and
/// renamed into place, so a sweep that finds the lock finds it held.
fn claim(run: &Path) -> io::Result<Owner> {
    let runs = run
        .parent()
        .expect("a run directory is in the runs directory");
    let (claiming, lock) = (beside(run, CLAIM), beside(run, OWNER));
    let file = in_dir(runs, || {
        File::options().create_new(true).write(true).open(&claiming)
    })?;
    file.lock()?;
    fs::rename(&claiming, &lock)?;
    Ok(Owner { lock, _file: file })
}

/// what a run that's done leaves: its directory given back, its NAR removed, and then its lock,
/// while still held, so nothing finds the run unowned with work left.
fn finish_run(sessions: Option<&Path>, run: &Path, owner: Owner) -> io::Result<()> {
    give_back(sessions, run)?;
    shikumi_tree::remove_tree(&beside(run, NAR))?;
    fs::remove_file(&owner.lock)?;
    drop(owner);
    Ok(())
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
    /// where the build hands its worktree's owner what it doesn't add itself, a snapshot among
    /// them, if it hands any over.
    pub(crate) handing: Option<&'a crate::ingest::Handing>,
    /// the generations of the worktree the build roots in, whose pending snapshots it seeds from
    /// once they're added.
    pub(crate) pending: Option<&'a shikumi_outputs::Generations>,
    pub(crate) database: &'a Database,
}

impl<P, H> Context<'_, P, H> {
    fn warn(&self, warning: String) {
        self.warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .push(format!("{}: {warning}", self.unit));
    }
}

/// what giving a taken seed back needs that its run can change, kept in its run's [`SEED`] file.
#[derive(Debug, PartialEq, Eq)]
struct SeedRecord {
    /// the hex key of the slot the seed came from, so whatever finds the run later knows where to
    /// give it back.
    key: String,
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
    /// the key, the count of sessions and each on a line of its own, then, for a seed with a reads
    /// file, its place on a line and its text to the end. a key is hex and a session's path is
    /// rustc's, so neither holds a newline, and the reads file's place is the backend's own name.
    fn write(&self, run: &Path) -> io::Result<()> {
        let mut text = format!("{}\n{}\n", self.key, self.sessions.len());
        for session in &self.sessions {
            text.push_str(session);
            text.push('\n');
        }
        if let Some((at, reads)) = &self.reads {
            text.push_str(at);
            text.push('\n');
            text.push_str(reads);
        }
        fs::write(run.join(SEED), text)
    }

    /// the record in `run`, if the run took a seed and wrote one.
    fn read(run: &Path) -> io::Result<Option<Self>> {
        let Some(text) = read_if_there(&run.join(SEED))? else {
            return Ok(None);
        };
        let torn = || io::Error::new(io::ErrorKind::InvalidData, "a seed record cut short");
        let mut rest = text.as_str();
        let mut line = || -> io::Result<&str> {
            let (line, after) = rest.split_once('\n').ok_or_else(torn)?;
            rest = after;
            Ok(line)
        };
        let key = line()?.to_owned();
        let count: usize = line()?.parse().map_err(|_| torn())?;
        let sessions = (0..count)
            .map(|_| line().map(str::to_owned))
            .collect::<io::Result<Vec<_>>>()?;
        let reads = match rest.split_once('\n') {
            Some((at, reads)) => Some((at.to_owned(), reads.to_owned())),
            None if rest.is_empty() => None,
            None => return Err(torn()),
        };
        Ok(Some(Self {
            key,
            sessions,
            reads,
        }))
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

/// gives a run directory's session back to the slot it came from, unless a session was kept for
/// the key since, and sets aside whatever's left, or removes it where there's no sessions
/// directory. one that took no worktree's session, such as a run that started empty, only goes. the seed's finished sessions are as rustc found them
/// unless it finished one of its own (rustc 1.99.0 `rustc_incremental/src/persist/fs.rs`, its
/// header and `copy_files`), so a session whose finished sessions are the seed's gets the seed's
/// reads file back, which the builder removed; one where rustc finished another isn't the seed any
/// more, and its reads aren't known, so it goes. the session's stats are recorded as it's
/// given back, so one written after that is a miss.
fn give_back(sessions: Option<&Path>, run: &Path) -> io::Result<()> {
    // a run that ended while its session was lent to its output left it there: it comes home
    // first, so the rules below see it as rustc left it.
    if let Some(lent) = read_if_there(&beside(run, LENT))? {
        come_home(run, Path::new(&lent))?;
    }
    // a record a crash cut short can't say where the seed goes, so its run only goes.
    let taken = match SeedRecord::read(run) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => None,
        read => read?,
    };
    if let Some(sessions) = sessions
        && let Some(taken) = taken
        && taken.sessions == finished(&run.join(SESSION))?
    {
        let key = taken.key;
        if let Some((at, text)) = taken.reads {
            let reads = run.join(SESSION).join(at);
            if !reads.exists() {
                fs::write(reads, text)?;
            }
        }
        fs::remove_file(run.join(SEED))?;
        record(run, &clock_in(sessions)?)?;
        let lock = lock(sessions, &key)?;
        if !sessions.join(&key).exists() {
            fs::rename(run, sessions.join(&key))?;
        }
        drop(lock);
    }
    match sessions {
        Some(sessions) => crate::aside::set_aside(sessions, run).map(drop),
        None => shikumi_tree::remove_tree(run),
    }
}

/// brings a run's session home from `lent`, where its pointer said it was lent, and removes the
/// pointer. a run that ended took its session home itself ([`Loan::take_back`]) and left the
/// pointer for this, and a dropped build's run may still be taking it home at the same time:
/// either way the rename finds the session gone, which isn't a failure, since it's home.
fn come_home(run: &Path, lent: &Path) -> io::Result<()> {
    match fs::rename(lent, run.join(SESSION)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        renamed => renamed?,
    }
    match fs::remove_file(beside(run, LENT)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

impl WarmStore {
    pub(crate) fn new(sessions: Option<PathBuf>, scratch: PathBuf) -> Self {
        let slots = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            sessions,
            scratch,
            publishing: Semaphore::new(slots),
            clock: std::sync::OnceLock::new(),
        }
    }

    /// the build's clock in the sessions directory `sessions`, opened once; none where it can't
    /// be, which leaves each keep to open its own.
    fn clock(&self, sessions: &Path) -> Option<Arc<shikumi_stat::Clock>> {
        self.clock
            .get_or_init(|| clock_in(sessions).ok().map(Arc::new))
            .clone()
    }

    /// gives back what runs that have ended left, a session lent to an output among them, before
    /// anything removes an ended engine's directories.
    pub(crate) fn sweep_ended(&self) -> io::Result<()> {
        match &self.sessions {
            Some(sessions) => sweep(sessions).map(drop),
            None => Ok(()),
        }
    }

    /// makes the directory run directories go in, once, before any unit starts.
    pub(crate) fn make_dirs(&self) -> io::Result<()> {
        fs::create_dir_all(self.runs())
    }

    /// the directory run directories go in.
    fn runs(&self) -> PathBuf {
        match &self.sessions {
            Some(sessions) => sessions.join(RUNS),
            None => self.scratch.clone(),
        }
    }

    /// a new run directory's path, not yet made.
    fn run_dir(&self) -> PathBuf {
        self.runs().join(next_name(""))
    }

    /// the sessions directory kept on the blocking pool: [`sweep`] after every build, and
    /// [`bound`] after one that `ran` a unit. a build that ran none kept no slot, so it can't have
    /// taken the directory past its cap, and leaves the stat of every slot to the next build that
    /// does.
    pub(crate) async fn tidy(&self, ran: bool) -> io::Result<()> {
        let Some(sessions) = self.sessions.clone() else {
            return Ok(());
        };
        blocking(move || {
            sweep(&sessions)?;
            if ran {
                bound(&sessions, SystemTime::now(), UNUSED, SLOTS)?;
            }
            Ok(())
        })
        .await
    }
}

/// gives back what runs that have ended left under `.runs`, and removes the rest of it. a run is
/// ended when its lock is free: the kernel drops a lock when its holder ends, so a run of another
/// process, in this pid namespace or another, is left alone while it runs, and one whose process
/// was killed is taken at once.
pub(crate) fn sweep(sessions: &Path) -> io::Result<usize> {
    let runs = sessions.join(RUNS);
    let entries = match fs::read_dir(&runs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    // each run's directory by its name, with whatever lies beside it under that name.
    let mut names: std::collections::BTreeMap<String, Vec<PathBuf>> = Default::default();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let base = name.split('.').next().unwrap_or(&name).to_owned();
        let beside = names.entry(base.clone()).or_default();
        if name != base {
            beside.push(runs.join(&name));
        }
    }
    let mut swept = 0;
    for (name, besides) in names {
        let run = runs.join(&name);
        // a claim still being made, or a lock still held, is a live run's.
        let mut live = false;
        let mut owner = None;
        for (path, keep) in [(beside(&run, CLAIM), false), (beside(&run, OWNER), true)] {
            let file = match File::options().write(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            match file.try_lock() {
                Ok(()) if keep => {
                    owner = Some(Owner {
                        lock: path,
                        _file: file,
                    })
                }
                Ok(()) => fs::remove_file(&path)?,
                Err(std::fs::TryLockError::WouldBlock) => live = true,
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        if live {
            continue;
        }
        // a run whose lock is already gone was finishing; whatever it left goes.
        let lock = owner.as_ref().map(|owner| owner.lock.clone());
        give_back(Some(sessions), &run)?;
        for leftover in besides.iter().filter(|path| Some(*path) != lock.as_ref()) {
            match fs::symlink_metadata(leftover) {
                Ok(meta) if meta.is_dir() => shikumi_tree::remove_tree(leftover)?,
                Ok(_) => fs::remove_file(leftover)?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(owner) = owner {
            fs::remove_file(&owner.lock)?;
            drop(owner);
        }
        swept += 1;
    }
    Ok(swept)
}

/// sets aside the slots nothing took, copied or kept within `unused` of `now`, then, past `cap`,
/// the ones used longest ago, each under its key's lock, and removes its lock file. a slot's use is its
/// digest file's time, which keeping writes and copying touches. the bound doesn't depend on any
/// one build's units, so selections of different sizes, or packages of one worktree built apart,
/// keep each other's sessions.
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
        if name.len() != 64 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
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
    for (_, key) in &slots[..excess] {
        let lock = lock(sessions, key)?;
        crate::aside::set_aside(sessions, &sessions.join(key))?;
        // a taker that opened the lock file before this removes it finds it gone once it holds the
        // lock, and opens the new one, so no two hold a key's slot at once.
        let _ = fs::remove_file(sessions.join(format!("{key}{LOCK}")));
        drop(lock);
    }
    Ok(excess)
}

/// the lock over one key's slot, held until dropped. nothing takes two keys' locks at once. a lock
/// file removed with its slot while this waited on it is no longer the key's, so it opens the
/// file at the path again until the one it holds is the one there.
fn lock(sessions: &Path, key: &str) -> io::Result<File> {
    let path = sessions.join(format!("{key}{LOCK}"));
    loop {
        let lock = in_dir(sessions, || {
            File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
        })?;
        lock.lock()?;
        let held = lock.metadata()?.ino();
        match fs::metadata(&path) {
            Ok(there) if there.ino() == held => return Ok(lock),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
}

/// every file and link under `dir`, relative to it, with the stat the walk took of it: what a
/// session's stats are recorded for.
fn files(dir: &Path) -> io::Result<Vec<(String, shikumi_stat::Stat)>> {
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

/// the stats a kept session is checked against, in the slot or run directory `kept`.
fn stats(kept: &Path) -> shikumi_stat::StatCache<shikumi_stat::Nothing> {
    shikumi_stat::StatCache::read(kept.join(STATS), SESSION)
}

/// records the stats of the session in `kept`, once `clock` has passed the last change to any of
/// its files, so none is recorded in the tick it changed in and needs hashing to be trusted.
fn record(
    kept: &Path,
    clock: &shikumi_stat::Clock,
) -> io::Result<Vec<(String, shikumi_stat::Stat)>> {
    let session = kept.join(SESSION);
    let files = files(&session)?;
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
    cache.record(&session, &files)?;
    cache.write()?;
    Ok(files)
}

/// where a clock is read from in the sessions directory `sessions`.
fn clock_in(sessions: &Path) -> io::Result<shikumi_stat::Clock> {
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

/// whether a kept slot's session is as it was when its stats were recorded: no file in it written,
/// added or removed since.
fn checked(kept: &Path) -> io::Result<bool> {
    let session = kept.join(SESSION);
    stats(kept).holds(&session, &files(&session)?)
}

/// what looking for the worktree's own session found.
enum Found {
    /// a session that checks out, with what its run read, if it recorded that, and its files,
    /// for a session taken rather than copied.
    Session(Option<String>, Seeded),
    /// none for the key.
    None,
    /// one that changed since it was kept, or couldn't be read, and is gone now.
    Unusable(String),
}

/// takes the slot into `run`, or copies it there when `keeps` is false, and checks it. a slot that
/// doesn't check out, or can't be read, is set aside, so it costs one miss and one warning, not one
/// a build.
fn take(
    sessions: &Path,
    key: &str,
    run: &Path,
    reads: &Path,
    keeps: bool,
    copying: &dyn Fn(),
) -> io::Result<Found> {
    let slot = sessions.join(key);
    if !keeps {
        return copy_slot(sessions, key, run, reads, copying);
    }
    let present = {
        let lock = lock(sessions, key)?;
        let taken = match in_dir(&sessions.join(RUNS), || fs::rename(&slot, run)) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        drop(lock);
        taken
    };
    if !present {
        return Ok(Found::None);
    }
    let session = run.join(SESSION);
    let listed = files(&session);
    let held = listed
        .as_ref()
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))
        .and_then(|listed| stats(run).holds(&session, listed));
    let usable = match held {
        Ok(true) => Ok(()),
        Ok(false) => Err("it changed since it was kept".to_owned()),
        Err(error) => Err(format!("checking it: {error}")),
    };
    if let Err(why) = usable {
        crate::aside::set_aside(sessions, run)?;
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
        key: key.to_owned(),
        sessions: finished(&session)?,
        reads: text.clone().map(|text| (at.to_owned(), text)),
    }
    .write(run)?;
    Ok(Found::Session(text, seeded))
}

/// the finished rustc sessions in the incremental directory `session`, each by its path there:
/// rustc 1.99.0 keeps a crate's sessions in a directory of its own, each `s-` and its stem, and one
/// still being written ends in `-working` (`rustc_incremental/src/persist/fs.rs`).
fn finished(session: &Path) -> io::Result<Vec<String>> {
    let mut found = Vec::new();
    for crate_dir in fs::read_dir(session)? {
        let crate_dir = crate_dir?;
        if !crate_dir.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(crate_dir.path())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with("s-") && !name.ends_with("-working") && !name.ends_with(".lock") {
                found.push(format!(
                    "{}/{name}",
                    crate_dir.file_name().to_string_lossy()
                ));
            }
        }
    }
    found.sort_unstable();
    Ok(found)
}

/// which slot is at `slot` now: its directory's inode and its stats, which a keep replaces
/// together.
fn identity(slot: &Path) -> io::Result<Option<(u64, Option<Vec<u8>>)>> {
    match fs::metadata(slot) {
        Ok(meta) => {
            let stats = match fs::read(slot.join(STATS)) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            Ok(Some((meta.ino(), stats)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// how many times a copy starts again when a keep replaced the slot under it.
const COPY_ATTEMPTS: usize = 4;

/// copies the slot into `run` without its lock, for a run that leaves no session in its place. the
/// slot is checked before the copy and again after it, so the copy is of a session nothing wrote
/// since it was kept. a keep of the same key can replace the slot part way through, which leaves
/// a copy of two sessions; that's told apart from a slot that changed by the slot having been
/// replaced since the copy began, and the copy starts again. `copying` runs between the first
/// check and the session's copy, where a test makes a keep land.
fn copy_slot(
    sessions: &Path,
    key: &str,
    run: &Path,
    reads: &Path,
    copying: &dyn Fn(),
) -> io::Result<Found> {
    let slot = sessions.join(key);
    for _ in 0..COPY_ATTEMPTS {
        let Some(before) = identity(&slot)? else {
            return Ok(Found::None);
        };
        let copied = checked(&slot).and_then(|before| {
            fs::create_dir_all(run)?;
            copying();
            copy_tree(&slot.join(SESSION), &run.join(SESSION))?;
            Ok(before && checked(&slot)?)
        });
        let usable = match copied {
            Ok(true) => Ok(()),
            Ok(false) => Err("it changed since it was kept".to_owned()),
            Err(error) => Err(format!("copying it: {error}")),
        };
        match usable {
            Ok(()) => {
                // a copy is a use: the slot stays inside the bound while something copies it.
                if let Ok(file) = File::options().write(true).open(slot.join(STATS)) {
                    let _ = file.set_modified(SystemTime::now());
                }
                let reads = read_if_there(&run.join(SESSION).join(reads))?;
                return Ok(Found::Session(reads, Seeded::default()));
            }
            Err(why) => {
                crate::aside::set_aside(sessions, run)?;
                if identity(&slot)? != Some(before) {
                    continue;
                }
                drop_slot(sessions, key)?;
                return Ok(Found::Unusable(why));
            }
        }
    }
    // a slot replaced on every attempt is busy, not wrong: this run goes without it.
    Ok(Found::None)
}

/// sets aside a slot that can't be used, under its key's lock.
fn drop_slot(sessions: &Path, key: &str) -> io::Result<()> {
    let lock = lock(sessions, key)?;
    let removed = crate::aside::set_aside(sessions, &sessions.join(key)).map(drop);
    // removed while held, as [`bound`] removes one, so a waiting taker opens it again.
    let _ = fs::remove_file(sessions.join(format!("{key}{LOCK}")));
    drop(lock);
    removed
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

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// a run's warm directory for `warm`, seeded from the best source that checks out and suits
    /// the work's environment. `keeps` says whether the run can leave a session to keep in place of
    /// what it took; one that can't seeds from a copy, so the worktree's session stays. it never
    /// fails: when warm state can't be had at all, the unit runs without a warm directory and the
    /// build is told why. seeding is a step of `chain`'s sequence.
    pub(crate) async fn seed<P: Plan>(
        &self,
        context: &Context<'_, P, T::Hold>,
        warm: Warm,
        keeps: bool,
        chain: &mut Chain,
    ) -> Option<WarmDir> {
        let start = monotonic_ns();
        let run = context.store.run_dir();
        let claiming = run.clone();
        let owner = match blocking(move || claim(&claiming)).await {
            Ok(owner) => owner,
            Err(error) => {
                context.warn(format!(
                    "it runs without warm state: claiming a directory for it: {error}"
                ));
                return None;
            }
        };
        let mut dir = WarmDir {
            run: Some(run.clone()),
            owner: Some(owner),
            seed: Seed::Empty,
            seeded: Seeded::default(),
            warm,
            leftovers: context.leftovers.clone(),
        };
        if let Some(sessions) = context.store.sessions.clone() {
            let (key, reads, taking) = (dir.warm.key.to_hex(), dir.warm.reads.clone(), run.clone());
            let found =
                blocking(move || take(&sessions, &key, &taking, &reads, keeps, &|| {})).await;
            match found {
                Ok(Found::Session(Some(read), seeded)) => {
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
                Ok(Found::Session(None, _)) => self.clear(&dir, context).await,
                Ok(Found::Unusable(why)) => {
                    context.warn(format!("the worktree's session wasn't seeded: {why}"));
                }
                Ok(Found::None) => {}
                Err(error) => {
                    context.warn(format!("taking the worktree's session: {error}"));
                    self.clear(&dir, context).await;
                }
            }
        }
        if dir.seed == Seed::Empty && self.restore(&dir, context, chain).await {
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
        context.trace.step(
            chain,
            Step::IncrementalState,
            Some(context.unit),
            start,
            monotonic_ns(),
        );
        Some(dir)
    }

    /// empties a run directory a seed was refused for, giving back what it took.
    async fn clear<P, H>(&self, dir: &WarmDir, context: &Context<'_, P, H>) {
        let (sessions, run) = (context.store.sessions.clone(), dir.run().to_owned());
        if let Err(error) = blocking(move || give_back(sessions.as_deref(), &run)).await {
            context.warn(format!("giving its session back to the worktree: {error}"));
        }
    }

    /// restores the store snapshot recorded for the directory's key into it, if one is recorded,
    /// suits the work's environment and is still in the store. the NAR comes through the
    /// transport's reader, held to the hash the store recorded. a snapshot that's gone, or whose
    /// bytes or shape are wrong, is forgotten; any other failure leaves it recorded. either way the
    /// unit goes on unseeded and the build says why.
    async fn restore<P: Plan>(
        &self,
        dir: &WarmDir,
        context: &Context<'_, P, T::Hold>,
        chain: &mut Chain,
    ) -> bool {
        let key = dir.warm.key;
        let snapshot = match self.snapshot(key, context, chain).await {
            Ok(Some(snapshot)) => snapshot,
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
        match self.restore_nar(dir, &snapshot).await {
            Ok(()) => return true,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                context.warn(format!(
                    "the snapshot {shown} isn't what the store recorded ({error}), so it's forgotten"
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

    /// the snapshot recorded for `key`. one an earlier build in the worktree handed its owner
    /// is recorded once it's added, so it's added here first, if the owner hasn't.
    async fn snapshot<P>(
        &self,
        key: Sha256,
        context: &Context<'_, P, T::Hold>,
        chain: &mut Chain,
    ) -> Result<Option<Snapshot>, EngineError> {
        let recorded = self
            .database
            .read_blocking(move |read| read.snapshot(&key))
            .await?;
        let Some(generations) = context.pending.filter(|_| recorded.is_none()) else {
            return Ok(recorded);
        };
        let Some(path) = crate::ingest::pending_snapshot(&self.database, generations, key).await?
        else {
            return Ok(None);
        };
        let added = crate::ingest::settle(
            &*self.store,
            &self.database,
            &self.dir,
            generations,
            (&std::collections::BTreeSet::from([path]), context.hold),
            (context.trace, chain),
        )
        .await?;
        for discard in added.discarded {
            context.warn(discard.to_string());
        }
        Ok(self
            .database
            .read_blocking(move |read| read.snapshot(&key))
            .await?)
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
        let (run, session) = (dir.run().to_owned(), dir.session());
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
            .write_blocking(move |write| write.forget_snapshot(&snapshot.key, &snapshot.path))
            .await;
        if let Err(error) = forgotten {
            context.warn(format!("forgetting a snapshot: {error}"));
        }
    }

    /// gives a run's taken seed back to its worktree, unless a session was kept for the key since,
    /// and removes the run's directory: what a run that failed, or left nothing to keep, does.
    pub(crate) async fn give_back<P, H>(&self, context: &Context<'_, P, H>, mut dir: WarmDir) {
        let (run, owner) = dir.take();
        let sessions = context.store.sessions.clone();
        if let Err(error) = blocking(move || finish_run(sessions.as_deref(), &run, owner)).await {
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
        let start = monotonic_ns();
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
        let (published, keeping) = match dir.seed.publishes() {
            Some(shareable) => {
                let published = match self.publish(context, &dir, reads, shareable, name).await {
                    Ok(path) => Some(path),
                    Err(error) => {
                        context.warn(format!("publishing its session: {error}"));
                        None
                    }
                };
                let end = monotonic_ns();
                let unit = Some(context.unit);
                context
                    .trace
                    .step(chain, Step::IncrementalState, unit, start, end);
                (published, end)
            }
            None => (None, start),
        };
        self.keep(context, dir).await;
        context.trace.step(
            chain,
            Step::IncrementalState,
            Some(context.unit),
            keeping,
            monotonic_ns(),
        );
        published
    }

    /// makes the run's session its worktree's for the key, replacing the one kept before, and
    /// counts the work products it kept from its seed, as [`Seeded`] tells them.
    async fn keep<P, H>(&self, context: &Context<'_, P, H>, mut dir: WarmDir) {
        let Some(sessions) = context.store.sessions.clone().filter(|_| dir.seed.keeps()) else {
            self.give_back(context, dir).await;
            return;
        };
        let (run, owner) = dir.take();
        let key = dir.warm.key.to_hex();
        let seeded = std::mem::take(&mut dir.seeded);
        let clock = context.store.clock(&sessions);
        let kept = blocking({
            let run = run.clone();
            move || -> io::Result<usize> {
                match fs::remove_file(run.join(SEED)) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
                // the one walk that records the session's stats also counts what it kept.
                let files = match clock {
                    Some(clock) => record(&run, &clock)?,
                    None => record(&run, &clock_in(&sessions)?)?,
                };
                let reused = files
                    .iter()
                    .filter(|(name, stat)| seeded.kept(name, stat))
                    .count();
                let slot = sessions.join(&key);
                let lock = lock(&sessions, &key)?;
                let moved =
                    crate::aside::set_aside(&sessions, &slot).and_then(|_| fs::rename(&run, &slot));
                drop(lock);
                moved?;
                // the run is in the slot now, so finishing it removes only its NAR and its lock.
                finish_run(None, &run, owner)?;
                Ok(reused)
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

    /// adds the session to the store by content and records it as its key's snapshot, in that
    /// order, so a recorded snapshot is always whole in the store. the NAR streams to a file beside
    /// the run as it's hashed, and from there to the store, so it's never whole in memory. a build
    /// that hands its worktree's owner what it doesn't add itself hands it a snapshot the store
    /// lacks too, as that file: the owner adds it and records it, in the same order.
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
        let file = beside(dir.run(), NAR);
        let io_error = |path: &Path| {
            let path = path.to_owned();
            move |source| EngineError::Io { path, source }
        };
        let (hash, size) = blocking({
            let (session, file) = (session.clone(), file.clone());
            move || -> io::Result<(Sha256, u64)> {
                // a session's NAR runs to hundreds of megabytes, which small writes make the
                // kernel's work, not the hash's.
                let out = io::BufWriter::with_capacity(1 << 20, File::create(&file)?);
                let mut hashing = shikumi_derivation::Hashing::new(out);
                shikumi_derivation::dump_into(&session, &mut hashing)?;
                let (hash, size, out) = hashing.finish();
                out.into_inner().map_err(io::IntoInnerError::into_error)?;
                Ok((hash, size))
            }
        })
        .await
        .map_err(io_error(&session))?;
        let added = async {
            let snapshot_name = snapshot_name(name.as_str())
                .map_err(|error| EngineError::Plan(format!("a snapshot's name: {error}")))?;
            let address = self
                .dir
                .source_address(&snapshot_name, hash, References::default())
                .map_err(|error| EngineError::Plan(format!("a snapshot's address: {error}")))?;
            let path = address.path().clone();
            let valid = self
                .store
                .hold(context.hold, std::slice::from_ref(&path))
                .await?;
            if !valid.contains(&path)
                && let Some(handing) = context.handing
                && handing.reserve(size)
            {
                handing.begin().await?;
                let at = handing.dir().join(format!("{}.nar", path.base_name()));
                let staged = shikumi_state::Staged::Snapshot {
                    nar: at.clone(),
                    key: dir.warm.key,
                    reads: reads.clone(),
                    shareable,
                };
                let pending = shikumi_state::Pending {
                    path: path.clone(),
                    nar_hash: hash,
                    nar_size: size,
                    references: Vec::new(),
                    staged,
                };
                // recorded before its bytes move, so a crash between leaves a record the owner
                // discards, never a file no record names.
                handing.record(context.database, vec![pending]).await?;
                let from = file.clone();
                blocking(move || move_file(&from, &at))
                    .await
                    .map_err(io_error(&file))?;
                return Ok::<_, EngineError>((path, false));
            }
            if !valid.contains(&path) {
                let reader = tokio::fs::File::open(&file)
                    .await
                    .map_err(io_error(&file))?;
                self.store
                    .add_sources(vec![SourceNar {
                        nar_size: size,
                        nar: Box::new(reader),
                        address,
                    }])
                    .await?;
                crate::added(context.trace, &self.dir, [&path]);
            }
            Ok::<_, EngineError>((path, true))
        }
        .await;
        let removed = file.clone();
        blocking(move || match fs::remove_file(&removed) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        })
        .await
        .map_err(io_error(&file))?;
        let (path, present) = added?;
        // a handed-over snapshot is recorded by the owner, once it's in the store.
        if !present {
            return Ok(path);
        }
        let snapshot = Snapshot {
            key: dir.warm.key,
            path: path.clone(),
            reads,
            shareable,
        };
        self.database
            .write_blocking(move |write| write.record_snapshot(&snapshot))
            .await?;
        Ok(path)
    }
}

/// moves the file `from` to `to`, by a rename where both are on one filesystem, and by a copy
/// and a removal where they aren't, as a worktree's sessions and the state directory can be. the
/// copy isn't synced: it's a staged snapshot, which the store takes only under the NAR hash it
/// was recorded with.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(error) if error.raw_os_error() == Some(libc::EXDEV) => {
            fs::copy(from, to)?;
            fs::remove_file(from)
        }
        moved => moved,
    }
}

#[cfg(test)]
mod tests {
    use shikumi_testing::runtime;

    use super::*;

    /// [`super::record`], timed by a clock beside `kept`, as a build's keep is by its own.
    fn record(kept: &Path) -> io::Result<()> {
        super::record(kept, &clock_in(kept.parent().unwrap())?).map(drop)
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

    // a dropped build's run directory and its leftovers both bring a lent session home, in either
    // order: here the leftovers read the pointer, the run directory takes the session back and
    // removes the pointer, and then the leftovers carry on. the session is home, and bringing it
    // home isn't a failure that would leave the run unreturned to its slot.
    #[test]
    fn a_session_both_drops_bring_home_is_home_whichever_finishes_first() {
        let directory = tempfile::tempdir().unwrap();
        let run = directory.path().join("run");
        let output = directory.path().join("out");
        fs::create_dir_all(run.join(SESSION)).unwrap();
        fs::write(run.join(SESSION).join("state"), "seed").unwrap();
        fs::create_dir(&output).unwrap();
        let loan = Loan {
            run: run.clone(),
            in_output: PathBuf::from(".session"),
        };
        loan.lend(&output).unwrap();
        let pointed = read_if_there(&beside(&run, LENT)).unwrap().unwrap();
        loan.take_back(&output).unwrap();
        come_home(&run, Path::new(&pointed)).unwrap();
        assert_eq!(
            fs::read_to_string(run.join(SESSION).join("state")).unwrap(),
            "seed"
        );
        assert!(!beside(&run, LENT).exists());
    }

    /// a slot for `key` as a keep leaves one, holding `state`.
    fn slot(sessions: &Path, key: &str, state: &str) {
        let slot = sessions.join(key);
        fs::create_dir_all(slot.join(SESSION)).unwrap();
        fs::write(slot.join(SESSION).join("state"), state).unwrap();
        record(&slot).unwrap();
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
        slot(&sessions, &key, "seed");
        let kept = sessions.join(&key).join(SESSION);
        fs::create_dir_all(kept.join("krate/s-old")).unwrap();
        fs::write(kept.join("krate/s-old/query"), "old").unwrap();
        fs::write(kept.join("reads"), "env").unwrap();
        record(&sessions.join(&key)).unwrap();
        let reads = Path::new("reads");
        let failed = sessions.join(RUNS).join(next_name(""));
        let found = take(&sessions, &key, &failed, reads, true, &|| {}).unwrap();
        assert!(matches!(found, Found::Session(Some(_), ref seeded) if !seeded.is_empty()));
        fs::remove_file(failed.join(SESSION).join("reads")).unwrap();
        let working = failed.join(SESSION).join("krate/s-new-working");
        fs::create_dir_all(&working).unwrap();
        fs::hard_link(
            failed.join(SESSION).join("krate/s-old/query"),
            working.join("query"),
        )
        .unwrap();
        fs::write(working.join("partial"), "half").unwrap();
        give_back(Some(&sessions), &failed).unwrap();
        assert!(!failed.exists(), "the failed run's directory stayed");
        let next = sessions.join(RUNS).join(next_name(""));
        let found = take(&sessions, &key, &next, reads, true, &|| {}).unwrap();
        assert!(
            matches!(found, Found::Session(Some(ref read), _) if read == "env"),
            "a session given back after a failed run didn't seed the next with its reads"
        );
        let state = fs::read_to_string(next.join(SESSION).join("state")).unwrap();
        assert_eq!(state, "seed");
        give_back(Some(&sessions), &next).unwrap();
        fs::write(sessions.join(&key).join(SESSION).join("state"), "written").unwrap();
        let after = sessions.join(RUNS).join(next_name(""));
        let found = take(&sessions, &key, &after, reads, true, &|| {}).unwrap();
        assert!(
            matches!(found, Found::Unusable(_)),
            "a session written after it was given back seeded a run"
        );
        slot(&sessions, &key, "seed");
        let finishing = sessions.join(RUNS).join(next_name(""));
        take(&sessions, &key, &finishing, reads, true, &|| {}).unwrap();
        fs::create_dir_all(finishing.join(SESSION).join("krate/s-new")).unwrap();
        give_back(Some(&sessions), &finishing).unwrap();
        assert!(
            !sessions.join(&key).exists(),
            "a session rustc finished in a failed run was given back as the seed"
        );
    }

    // a seed's record reads back as it was written, with a reads file whose text holds newlines and
    // without one, and one a crash cut short reads as cut short, never as another seed.
    #[test]
    fn a_seed_record_reads_back_whole_or_as_torn() {
        let directory = tempfile::tempdir().unwrap();
        for record in [
            SeedRecord {
                key: "ab".repeat(32),
                sessions: vec!["c-0/s-1-2-3".to_owned(), "c-0/s-4-5-6".to_owned()],
                reads: Some(("env-reads".to_owned(), "A=1\nB\n".to_owned())),
            },
            SeedRecord {
                key: "cd".repeat(32),
                sessions: Vec::new(),
                reads: None,
            },
        ] {
            record.write(directory.path()).unwrap();
            assert_eq!(SeedRecord::read(directory.path()).unwrap(), Some(record));
        }
        let whole = fs::read_to_string(directory.path().join(SEED)).unwrap();
        fs::write(directory.path().join(SEED), &whole[..whole.len() - 3]).unwrap();
        let torn = SeedRecord::read(directory.path()).unwrap_err();
        assert_eq!(torn.kind(), io::ErrorKind::InvalidData);
        fs::remove_file(directory.path().join(SEED)).unwrap();
        assert_eq!(SeedRecord::read(directory.path()).unwrap(), None);
    }

    // a dead process's run directory goes, its session back to the slot it came from, and a live
    // process's stays whatever it holds.
    #[test]
    fn a_sweep_gives_back_what_ended_processes_left_and_leaves_live_ones() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let runs = sessions.join(RUNS);
        let key = Sha256::from_bytes([1; 32]).to_hex();
        // pid_max on Linux is at most 2^22, so this one never runs.
        let dead = runs.join("4194305-0");
        let live = runs.join(next_name(""));
        // whatever an ended run left beside its directory goes, under any name.
        let retired = beside(&runs.join("4194305-1"), "retired");
        let nar = beside(&runs.join("4194305-2"), NAR);
        let owner = claim(&live).unwrap();
        for dir in [&dead, &live, &retired] {
            fs::create_dir_all(dir.join(SESSION)).unwrap();
        }
        fs::write(&nar, "").unwrap();
        fs::write(dead.join(SESSION).join("state"), "seed").unwrap();
        // what taking the seed recorded: a session with no rustc session finished in it.
        SeedRecord {
            key: key.clone(),
            sessions: Vec::new(),
            reads: None,
        }
        .write(&dead)
        .unwrap();
        assert_eq!(sweep(&sessions).unwrap(), 3);
        assert!(!dead.exists() && !retired.exists() && !nar.exists() && live.exists());
        assert_eq!(
            fs::read_to_string(sessions.join(&key).join(SESSION).join("state")).unwrap(),
            "seed",
            "a killed run's session wasn't given back"
        );
        assert!(checked(&sessions.join(&key)).unwrap());
        drop(owner);
    }

    // a run killed while its session was lent to its output left the session there, named by
    // the pointer beside the run: the sweep takes it home, gives it back, and leaves the output
    // without it.
    #[test]
    fn a_sweep_takes_a_killed_run_s_lent_session_home_before_giving_it_back() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let key = Sha256::from_bytes([1; 32]).to_hex();
        let dead = sessions.join(RUNS).join("4194305-0");
        let output = directory.path().join("work").join("output");
        fs::create_dir_all(&dead).unwrap();
        fs::create_dir_all(output.join(".session")).unwrap();
        fs::write(output.join(".session").join("state"), "seed").unwrap();
        SeedRecord {
            key: key.clone(),
            sessions: Vec::new(),
            reads: None,
        }
        .write(&dead)
        .unwrap();
        let loan = Loan {
            run: dead.clone(),
            in_output: PathBuf::from(".session"),
        };
        fs::write(
            beside(&dead, LENT),
            output.join(".session").as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        sweep(&sessions).unwrap();
        assert_eq!(
            fs::read_to_string(sessions.join(&key).join(SESSION).join("state")).unwrap(),
            "seed",
            "a session lent to a killed run's output wasn't given back"
        );
        assert!(!output.join(".session").exists() && !beside(&dead, LENT).exists());
        // a program that removed the session it was lent leaves nothing to take back, and its
        // output nothing of it. the pointer stays for the run's finish, which finds nothing to
        // bring home and removes it.
        fs::create_dir_all(&dead).unwrap();
        let lent = output.join(".session");
        fs::write(beside(&dead, LENT), lent.as_os_str().as_encoded_bytes()).unwrap();
        loan.take_back(&output).unwrap();
        assert!(beside(&dead, LENT).exists() && !dead.join(SESSION).exists());
        come_home(&dead, &lent).unwrap();
        assert!(!beside(&dead, LENT).exists() && !dead.join(SESSION).exists());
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
        let warm = WarmStore::new(Some(sessions.clone()), directory.path().join("scratch"));
        runtime().block_on(warm.tidy(false)).unwrap();
        assert!(sessions.join(&key).exists());
        runtime().block_on(warm.tidy(true)).unwrap();
        assert!(!sessions.join(&key).exists());
    }

    // a slot that changed, or can't be read, is a miss with a reason, and it's gone afterwards, so
    // it never fails a build and warns once: on the path that takes it and the one that copies it.
    #[test]
    fn an_unusable_slot_is_a_miss_once_on_either_path() {
        for keeps in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let sessions = directory.path().join("sessions");
            let key = Sha256::from_bytes([2; 32]).to_hex();
            slot(&sessions, &key, "s");
            fs::write(sessions.join(&key).join(SESSION).join("state"), "changed").unwrap();
            let run = sessions.join(RUNS).join("run");
            let found = take(&sessions, &key, &run, Path::new("reads"), keeps, &|| {}).unwrap();
            assert!(matches!(found, Found::Unusable(_)), "keeps {keeps}");
            assert!(!sessions.join(&key).exists(), "keeps {keeps}");
            let again = take(&sessions, &key, &run, Path::new("reads"), keeps, &|| {}).unwrap();
            assert!(matches!(again, Found::None), "keeps {keeps}");
            // stats that don't read are unusable too, not an error.
            slot(&sessions, &key, "s");
            fs::write(sessions.join(&key).join(STATS), [0xff, 0xfe]).unwrap();
            let found = take(&sessions, &key, &run, Path::new("reads"), keeps, &|| {}).unwrap();
            assert!(matches!(found, Found::Unusable(_)), "keeps {keeps}");
        }
    }

    // a run whose lock another process holds is that process's, whatever its pid looks like from
    // here: a build in another pid namespace has a pid this one can't see. the sweep leaves it
    // while the lock is held, and takes it once its holder has ended.
    #[test]
    fn a_sweep_leaves_a_run_whose_owner_holds_its_lock_and_takes_it_once_released() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        // a pid no process here has, as one in another namespace looks.
        let run = sessions.join(RUNS).join("4194305-7");
        fs::create_dir_all(run.join(SESSION)).unwrap();
        let lock = beside(&run, OWNER);
        fs::write(&lock, "").unwrap();
        // the shell takes the lock on a descriptor of its own and becomes `sleep`, so the one
        // process holds it, and killing that process is what releases it.
        let busybox = shikumi_testing::busybox();
        let mut holder = std::process::Command::new(&busybox)
            .args([
                "sh",
                "-c",
                r#"exec 9>"$1"; "$0" flock -x 9; exec "$0" sleep 60"#,
            ])
            .arg(&busybox)
            .arg(&lock)
            .spawn()
            .unwrap();
        // the child holds the lock once taking it here would block.
        let held = (0..500).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            let probe = File::options().write(true).open(&lock).unwrap();
            matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock))
        });
        assert!(held, "the child never took the run's lock");
        assert_eq!(sweep(&sessions).unwrap(), 0);
        assert!(
            run.exists(),
            "a sweep took a run another process still owns"
        );
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert_eq!(sweep(&sessions).unwrap(), 1);
        assert!(
            !run.exists() && !lock.exists(),
            "a run whose owner ended was left"
        );
    }

    // a keep of the same key landing while a run copies the slot leaves the copy with one
    // session's digest and another's files; that's the slot being replaced, not changed, so the
    // copy starts again and no one's told their session was modified.
    #[test]
    fn a_keep_landing_mid_copy_is_copied_again_not_called_a_change() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let key = Sha256::from_bytes([3; 32]).to_hex();
        slot(&sessions, &key, "old");
        let landed = std::cell::Cell::new(false);
        let keep = || {
            if !landed.replace(true) {
                let aside = sessions.join(RUNS).join("aside");
                fs::create_dir_all(sessions.join(RUNS)).unwrap();
                fs::rename(sessions.join(&key), &aside).unwrap();
                slot(&sessions, &key, "new");
            }
        };
        let run = sessions.join(RUNS).join("run");
        let found = copy_slot(&sessions, &key, &run, Path::new("reads"), &keep).unwrap();
        assert!(
            matches!(found, Found::Session(..)),
            "a keep landing mid-copy was taken for a changed session"
        );
        assert_eq!(
            fs::read_to_string(run.join(SESSION).join("state")).unwrap(),
            "new"
        );
        assert!(
            sessions.join(&key).exists(),
            "the newly kept slot was dropped"
        );
    }

    // two engines in one process, each with its own store over one sessions directory, as a
    // long-lived process running two builds has, never make the same run directory or retired
    // slot.
    #[test]
    fn two_engines_in_one_process_never_share_a_run_directory() {
        let directory = tempfile::tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let (a, b) = (
            WarmStore::new(Some(sessions.clone()), directory.path().join("a")),
            WarmStore::new(Some(sessions), directory.path().join("b")),
        );
        assert_ne!(a.run_dir(), b.run_dir());
        assert_ne!(next_name("retired-"), next_name("retired-"));
    }

    // every seed publishes and keeps by one rule each.
    #[test]
    fn only_a_run_without_its_worktrees_session_publishes() {
        assert_eq!(Seed::Empty.publishes(), Some(Shareable::Yes));
        assert_eq!(Seed::Snapshot.publishes(), Some(Shareable::Local));
        assert_eq!(Seed::Own.publishes(), None);
        assert!(!Seed::OwnCopy.keeps() && Seed::Own.keeps());
    }
}
