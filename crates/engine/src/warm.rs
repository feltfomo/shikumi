//! the owned sandbox's warm state: where a unit's warm directory comes from before its program
//! runs, and what's done with the one it leaves. the order a build seeds from, what's published and
//! when, and the bounds on the sessions directory are in docs/explanation/architecture.md, under
//! Rust below the crate.
//!
//! a worktree's sessions sit in its sessions directory, one per key, each a `session` directory
//! and the `digest` recorded when it was kept, under a lock file of the key's own. a run's
//! directory is made beside them, under `.runs`, so taking and keeping a session are renames on one
//! filesystem. the digest is what makes a session that changed since it was kept a miss: rustc
//! 1.99.0 loads whatever session directory it's given without checking its contents
//! (`rustc_incremental/src/persist/load.rs` checks only the compiler and its options).
//!
//! every run claims its directory with a lock held for as long as it runs, `<run>.lock` beside it,
//! which also covers its streamed NAR and the slot it retires. the kernel drops the lock when its
//! holder ends, killed or not, so whatever finds a run's lock free knows its owner is gone,
//! whichever pid namespace either is in, and a pid used again changes nothing.
//!
//! a run that took the worktree's session holds a copy of it made of hard links, `held`, with the
//! key in a file beside it, until the run finishes: the program writes new files and unlinks old
//! ones rather than writing any in place, so the linked copy keeps the seed's bytes. however the
//! run ends short of finishing, by its own failure, a sibling's, a dropped build or a killed
//! process, the held copy goes back to the worktree, through [`give_back`]: at once, at the end of
//! the build, or at the next build's sweep. warm state is a cache, so nothing here fails a build:
//! what goes wrong is a warning, and the unit runs without what it would have been seeded with.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use shikumi_derivation::{References, Sha256, StoreName, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{Shareable, Snapshot};
use shikumi_trace::{Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;

use crate::plan::{Plan, Warm};
use crate::{Core, EngineError, blocking};

/// in a kept session's directory, the session itself.
const SESSION: &str = "session";
/// in a kept session's directory, the hex digest of `session`, recorded when it was kept.
const DIGEST: &str = "digest";
/// in a run's directory, the seed it took, linked, to give back if the run doesn't finish.
const HELD: &str = "held";
/// in a run's directory, the hex key of the slot its seed came from, so whatever finds the
/// directory later knows where to give it back.
const KEY: &str = "key";
/// in a sessions directory, where runs' directories are made, out of the way of the keys.
const RUNS: &str = ".runs";
/// beside a run's directory, its lock, held for the run's life, and the name a new one is locked
/// under before it's renamed into place, so no sweep ever sees an unlocked claim.
const OWNER: &str = "lock";
const CLAIM: &str = "claim";
/// beside a run's directory, its session's NAR while it's streamed to the store, and the slot it
/// replaced while that's removed: both the run's, under its lock.
const NAR: &str = "nar";
const RETIRED: &str = "retired";
/// beside a key's slot, the file whose lock covers taking, keeping and removing it.
const LOCK: &str = ".lock";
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
    pub(crate) warm: Warm,
    leftovers: Arc<Leftovers>,
}

impl WarmDir {
    fn run(&self) -> &Path {
        self.run
            .as_deref()
            .expect("a warm directory is set until it's kept or given back")
    }

    /// the directory the program sees.
    pub(crate) fn session(&self) -> PathBuf {
        self.run().join(SESSION)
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

/// claims `run` before anything of it exists: its lock is made and locked under another name and
/// renamed into place, so a sweep that finds the lock finds it held.
fn claim(run: &Path) -> io::Result<Owner> {
    fs::create_dir_all(
        run.parent()
            .expect("a run directory is in the runs directory"),
    )?;
    let (claiming, lock) = (beside(run, CLAIM), beside(run, OWNER));
    let file = File::options()
        .create_new(true)
        .write(true)
        .open(&claiming)?;
    file.lock()?;
    fs::rename(&claiming, &lock)?;
    Ok(Owner { lock, _file: file })
}

/// what a run that's done leaves: its directory given back, its NAR and retired slot removed,
/// and then its lock, while still held, so nothing finds the run unowned with work left.
fn finish_run(sessions: Option<&Path>, run: &Path, owner: Owner) -> io::Result<()> {
    give_back(sessions, run)?;
    for leftover in [beside(run, NAR), beside(run, RETIRED)] {
        shikumi_tree::remove_tree(&leftover)?;
    }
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
}

impl<P, H> Context<'_, P, H> {
    fn warn(&self, warning: String) {
        self.warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .push(format!("{}: {warning}", self.unit));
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

/// gives a run directory's held seed back to the slot it came from, unless a session was kept for
/// the key since, and removes the directory. one with no held seed, such as a run that started
/// empty, is only removed.
fn give_back(sessions: Option<&Path>, run: &Path) -> io::Result<()> {
    let held = run.join(HELD);
    if let Some(sessions) = sessions
        && held.is_dir()
        && let Some(key) = read_if_there(&run.join(KEY))?
    {
        let key = key.trim();
        let lock = lock(sessions, key)?;
        if !sessions.join(key).exists() {
            fs::rename(&held, sessions.join(key))?;
        }
        drop(lock);
    }
    shikumi_tree::remove_tree(run)
}

impl WarmStore {
    pub(crate) fn new(sessions: Option<PathBuf>, scratch: PathBuf) -> Self {
        let slots = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        Self {
            sessions,
            scratch,
            publishing: Semaphore::new(slots),
        }
    }

    /// a new run directory's path, not yet made.
    fn run_dir(&self) -> PathBuf {
        let base = match &self.sessions {
            Some(sessions) => sessions.join(RUNS),
            None => self.scratch.clone(),
        };
        base.join(next_name(""))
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
    let mut names = std::collections::BTreeSet::new();
    for entry in entries {
        let name = entry?.file_name().to_string_lossy().into_owned();
        let base = name.split('.').next().unwrap_or(&name).to_owned();
        names.insert(base);
    }
    let mut swept = 0;
    for name in names {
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
        match owner {
            Some(owner) => finish_run(Some(sessions), &run, owner)?,
            None => {
                // a run whose lock is already gone was finishing; whatever it left goes.
                give_back(Some(sessions), &run)?;
                for leftover in [beside(&run, NAR), beside(&run, RETIRED)] {
                    let _ = shikumi_tree::remove_tree(&leftover);
                }
            }
        }
        swept += 1;
    }
    Ok(swept)
}

/// removes the slots nothing took, copied or kept within `unused` of `now`, then, past `cap`, the
/// ones used longest ago, each under its key's lock and with its lock file. a slot's use is its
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
        let used = fs::metadata(entry.path().join(DIGEST))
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
        shikumi_tree::remove_tree(&sessions.join(key))?;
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
    fs::create_dir_all(sessions)?;
    let path = sessions.join(format!("{key}{LOCK}"));
    loop {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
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

/// the digest of a session directory: every entry by its path from the top, in byte order, each
/// file by the sha256 of its contents and whether it's executable. files are hashed side by side
/// on the data-parallel pool's threads, each streamed through a buffer, which is what keeps the
/// check before a seed short on a large session; a NAR hash would be the same bytes hashed in
/// series. it catches any change to a file's bytes, an entry added, removed or renamed, and a
/// changed link; it doesn't see ownership, times or modes beyond the executable bit, which a
/// session's reader doesn't either.
pub(crate) fn digest(dir: &Path) -> io::Result<Sha256> {
    let mut entries = Vec::new();
    let bytes = walk(dir, Path::new(""), &mut entries)?;
    entries.sort_unstable_by(|a, b| a.0.as_os_str().cmp(b.0.as_os_str()));
    let line = |(rel, kind): &(PathBuf, Kind)| -> io::Result<String> {
        let rel_text = rel.to_string_lossy();
        Ok(match kind {
            Kind::Dir => format!("d {rel_text}\n"),
            Kind::Link(target) => format!("l {rel_text} {}\n", target.to_string_lossy()),
            Kind::File { executable } => {
                let mut hashing = shikumi_derivation::Hashing::new(io::sink());
                io::copy(&mut File::open(dir.join(rel))?, &mut hashing)?;
                let (hash, _, _) = hashing.finish();
                let x = if *executable { 'x' } else { '-' };
                format!("f {rel_text} {x} {}\n", hash.to_hex())
            }
        })
    };
    // waking the pool costs more than hashing a small session where it is.
    let lines: Vec<io::Result<String>> = if bytes >= shikumi_parallel::POOL_FROM as u64 {
        entries.par_iter().map(line).collect()
    } else {
        entries.iter().map(line).collect()
    };
    let mut all = String::new();
    for line in lines {
        all.push_str(&line?);
    }
    Ok(Sha256::digest(all.as_bytes()))
}

enum Kind {
    Dir,
    Link(PathBuf),
    File { executable: bool },
}

/// lists the entries under `top/rel` into `out`, returning their files' total size.
fn walk(top: &Path, rel: &Path, out: &mut Vec<(PathBuf, Kind)>) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(top.join(rel))? {
        let entry = entry?;
        let rel = rel.join(entry.file_name());
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            bytes += walk(top, &rel, out)?;
            out.push((rel, Kind::Dir));
        } else if meta.file_type().is_symlink() {
            out.push((rel, Kind::Link(fs::read_link(entry.path())?)));
        } else {
            let executable = meta.permissions().mode() & 0o100 != 0;
            bytes += meta.len();
            out.push((rel, Kind::File { executable }));
        }
    }
    Ok(bytes)
}

/// the inodes of every file under `dir`.
fn inodes(dir: &Path) -> io::Result<HashSet<u64>> {
    let mut entries = Vec::new();
    walk(dir, Path::new(""), &mut entries)?;
    entries
        .iter()
        .filter(|(_, kind)| matches!(kind, Kind::File { .. }))
        .map(|(rel, _)| fs::symlink_metadata(dir.join(rel)).map(|meta| meta.ino()))
        .collect()
}

/// copies a tree, each file by `link` (a hard link, or a copy) and each link and directory as it
/// is.
fn copy_tree(from: &Path, to: &Path, link: fn(&Path, &Path) -> io::Result<()>) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let meta = fs::symlink_metadata(&source)?;
        if meta.is_dir() {
            copy_tree(&source, &target, link)?;
        } else if meta.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&source)?, &target)?;
        } else {
            link(&source, &target)?;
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

fn hard_link(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

/// whether a kept slot's session matches the digest recorded with it.
fn checked(kept: &Path) -> io::Result<bool> {
    let Some(recorded) = read_if_there(&kept.join(DIGEST))? else {
        return Ok(false);
    };
    Ok(digest(&kept.join(SESSION))?.to_hex() == recorded.trim())
}

/// what looking for the worktree's own session found.
enum Found {
    /// a session that checks out, with what its run read, if it recorded that.
    Session(Option<String>),
    /// none for the key.
    None,
    /// one that changed since it was kept, or couldn't be read, and is gone now.
    Unusable(String),
}

/// takes the slot into `run`, or copies it there when `keeps` is false, and checks it. a slot that
/// doesn't check out, or can't be read, is removed, so it costs one miss and one warning, not one
/// a build.
fn take(
    sessions: &Path,
    key: &str,
    run: &Path,
    reads: &Path,
    keeps: bool,
    copying: &dyn Fn(),
) -> io::Result<Found> {
    fs::create_dir_all(sessions.join(RUNS))?;
    let slot = sessions.join(key);
    if !keeps {
        return copy_slot(sessions, key, run, reads, copying);
    }
    let present = {
        let lock = lock(sessions, key)?;
        let taken = match fs::rename(&slot, run) {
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
    let usable = match checked(run) {
        Ok(true) => Ok(()),
        Ok(false) => Err("it changed since it was kept".to_owned()),
        Err(error) => Err(format!("checking it: {error}")),
    };
    if let Err(why) = usable {
        shikumi_tree::remove_tree(run)?;
        return Ok(Found::Unusable(why));
    }
    fs::write(run.join(KEY), key)?;
    let held = run.join(HELD);
    copy_tree(&run.join(SESSION), &held.join(SESSION), hard_link)?;
    fs::copy(run.join(DIGEST), held.join(DIGEST))?;
    Ok(Found::Session(read_if_there(
        &run.join(SESSION).join(reads),
    )?))
}

/// which slot is at `slot` now: its directory's inode and its digest, which a keep replaces
/// together.
fn identity(slot: &Path) -> io::Result<Option<(u64, Option<Vec<u8>>)>> {
    match fs::metadata(slot) {
        Ok(meta) => {
            let digest = match fs::read(slot.join(DIGEST)) {
                Ok(bytes) => Some(bytes),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            Ok(Some((meta.ino(), digest)))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// how many times a copy starts again when a keep replaced the slot under it.
const COPY_ATTEMPTS: usize = 4;

/// copies the slot into `run` without its lock, for a run that leaves no session in its place. a
/// keep of the same key can replace the slot part way through, which leaves a copy of two
/// sessions that fails the digest; that's told apart from a slot that changed by the slot having
/// been replaced since the copy began, and the copy starts again. `copying` runs between the
/// digest's copy and the session's, where a test makes a keep land.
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
        let copied = fs::create_dir_all(run)
            .and_then(|()| copy(&slot.join(DIGEST), &run.join(DIGEST)))
            .and_then(|()| {
                copying();
                copy_tree(&slot.join(SESSION), &run.join(SESSION), copy)
            });
        let usable = match copied.and_then(|()| checked(run)) {
            Ok(true) => Ok(()),
            Ok(false) => Err("it changed since it was kept".to_owned()),
            Err(error) => Err(format!("copying it: {error}")),
        };
        match usable {
            Ok(()) => {
                // a copy is a use: the slot stays inside the bound while something copies it.
                if let Ok(file) = File::options().write(true).open(slot.join(DIGEST)) {
                    let _ = file.set_modified(SystemTime::now());
                }
                return Ok(Found::Session(read_if_there(
                    &run.join(SESSION).join(reads),
                )?));
            }
            Err(why) => {
                shikumi_tree::remove_tree(run)?;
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

/// removes a slot that can't be used, under its key's lock.
fn drop_slot(sessions: &Path, key: &str) -> io::Result<()> {
    let lock = lock(sessions, key)?;
    let removed = shikumi_tree::remove_tree(&sessions.join(key));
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
    /// build is told why.
    pub(crate) async fn seed<P: Plan>(
        &self,
        context: &Context<'_, P, T::Hold>,
        warm: Warm,
        keeps: bool,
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
            warm,
            leftovers: context.leftovers.clone(),
        };
        if let Some(sessions) = context.store.sessions.clone() {
            let (key, reads, taking) = (dir.warm.key.to_hex(), dir.warm.reads.clone(), run.clone());
            let found =
                blocking(move || take(&sessions, &key, &taking, &reads, keeps, &|| {})).await;
            match found {
                Ok(Found::Session(Some(read))) => match context.plan.suits(&dir.warm.env, &read) {
                    Ok(()) => dir.seed = if keeps { Seed::Own } else { Seed::OwnCopy },
                    Err(why) => {
                        context.warn(format!("its session wasn't seeded: {why}"));
                        self.clear(&dir, context).await;
                    }
                },
                Ok(Found::Session(None)) => self.clear(&dir, context).await,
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
        context.trace.record(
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
    async fn restore<P: Plan>(&self, dir: &WarmDir, context: &Context<'_, P, T::Hold>) -> bool {
        let key = dir.warm.key;
        let snapshot = match self
            .database
            .read_blocking(move |read| read.snapshot(&key))
            .await
        {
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
    pub(crate) async fn finish<P: Plan>(
        &self,
        context: &Context<'_, P, T::Hold>,
        dir: WarmDir,
        name: &StoreName,
    ) -> Option<StorePath> {
        let start = monotonic_ns();
        let reads_file = dir.session().join(&dir.warm.reads);
        let reads = match blocking(move || read_if_there(&reads_file)).await {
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
        let published = match dir.seed.publishes() {
            Some(shareable) => match self.publish(context, &dir, reads, shareable, name).await {
                Ok(path) => Some(path),
                Err(error) => {
                    context.warn(format!("publishing its session: {error}"));
                    None
                }
            },
            None => None,
        };
        self.keep(context, dir).await;
        context.trace.record(
            Step::IncrementalState,
            Some(context.unit),
            start,
            monotonic_ns(),
        );
        published
    }

    /// makes the run's session its worktree's for the key, replacing the one kept before, and
    /// counts the work products it kept from its seed: files of the new session that are the held
    /// seed's own, by inode, since rustc hard-links a reused one rather than writing it again.
    async fn keep<P, H>(&self, context: &Context<'_, P, H>, mut dir: WarmDir) {
        let Some(sessions) = context.store.sessions.clone().filter(|_| dir.seed.keeps()) else {
            self.give_back(context, dir).await;
            return;
        };
        let (run, owner) = dir.take();
        let key = dir.warm.key.to_hex();
        let kept = blocking({
            let run = run.clone();
            move || -> io::Result<usize> {
                let held = run.join(HELD);
                let reused = if held.is_dir() {
                    let seed = inodes(&held.join(SESSION))?;
                    let now = inodes(&run.join(SESSION))?;
                    now.intersection(&seed).count()
                } else {
                    0
                };
                shikumi_tree::remove_tree(&held)?;
                let _ = fs::remove_file(run.join(KEY));
                let digest = digest(&run.join(SESSION))?;
                fs::write(run.join(DIGEST), digest.to_hex())?;
                let slot = sessions.join(&key);
                let retired = beside(&run, RETIRED);
                let lock = lock(&sessions, &key)?;
                match fs::rename(&slot, &retired) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
                let moved = fs::rename(&run, &slot);
                drop(lock);
                moved?;
                // the run is in the slot now, so finishing it removes the slot it retired and its
                // lock.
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
    /// the run as it's hashed, and from there to the store, so it's never whole in memory.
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
                let out = io::BufWriter::new(File::create(&file)?);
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
            }
            Ok::<_, EngineError>(path)
        }
        .await;
        let removed = file.clone();
        blocking(move || match fs::remove_file(&removed) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        })
        .await
        .map_err(io_error(&file))?;
        let path = added?;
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

#[cfg(test)]
mod tests {
    use shikumi_testing::runtime;

    use super::*;

    // a kept session that changed after it was kept, in a file's bytes or by a file added, no
    // longer checks out; the one it was kept as does.
    #[test]
    fn a_session_changed_since_it_was_kept_no_longer_checks_out() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("kept");
        fs::create_dir_all(kept.join(SESSION).join("crate")).unwrap();
        fs::write(kept.join(SESSION).join("crate/dep-graph.bin"), "graph").unwrap();
        fs::write(
            kept.join(DIGEST),
            digest(&kept.join(SESSION)).unwrap().to_hex(),
        )
        .unwrap();
        assert!(checked(&kept).unwrap());
        fs::write(kept.join(SESSION).join("crate/dep-graph.bin"), "grapH").unwrap();
        assert!(!checked(&kept).unwrap());
        fs::write(kept.join(SESSION).join("crate/dep-graph.bin"), "graph").unwrap();
        fs::write(kept.join(SESSION).join("crate/extra"), "").unwrap();
        assert!(!checked(&kept).unwrap());
        fs::remove_file(kept.join(SESSION).join("crate/extra")).unwrap();
        assert!(checked(&kept).unwrap());
    }

    /// a slot for `key` as a keep leaves one, holding `state`.
    fn slot(sessions: &Path, key: &str, state: &str) {
        let slot = sessions.join(key);
        fs::create_dir_all(slot.join(SESSION)).unwrap();
        fs::write(slot.join(SESSION).join("state"), state).unwrap();
        fs::write(
            slot.join(DIGEST),
            digest(&slot.join(SESSION)).unwrap().to_hex(),
        )
        .unwrap();
    }

    // a dead process's run directory goes, its held seed back to the slot it came from, and a live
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
        let retired = beside(&runs.join("4194305-1"), RETIRED);
        let nar = beside(&runs.join("4194305-2"), NAR);
        let owner = claim(&live).unwrap();
        for dir in [&dead, &live, &retired] {
            fs::create_dir_all(dir.join(SESSION)).unwrap();
        }
        fs::write(&nar, "").unwrap();
        slot(&dead, HELD, "held seed");
        fs::write(dead.join(KEY), &key).unwrap();
        assert_eq!(sweep(&sessions).unwrap(), 3);
        assert!(!dead.exists() && !retired.exists() && !nar.exists() && live.exists());
        assert_eq!(
            fs::read_to_string(sessions.join(&key).join(SESSION).join("state")).unwrap(),
            "held seed",
            "a killed run's held seed wasn't given back"
        );
        assert!(checked(&sessions.join(&key)).unwrap());
        drop(owner);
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
                .open(sessions.join(key).join(DIGEST))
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
            .open(sessions.join(&key).join(DIGEST))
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
            // a digest that isn't text is unusable too, not an error.
            slot(&sessions, &key, "s");
            fs::write(sessions.join(&key).join(DIGEST), [0xff, 0xfe]).unwrap();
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
            matches!(found, Found::Session(_)),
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
