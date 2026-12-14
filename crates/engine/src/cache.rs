//! Shikumi's own cache as the engine reads and fills it: the leases readers hold, and the lock
//! that keeps a release from passing a lease, stable names, the hand-over's record of rows, the
//! owner's landing, eviction and sweep, and publishing to the store what something asks it for.
//! the cache's layout and index are `shikumi-state`'s `cache` module; the two tiers, who writes
//! what and when, and what each lock keeps are in
//! docs/architecture/cache.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use shikumi_derivation::{Hashing, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{CacheDir, Cached, CachedKind, CopyStats, Database, lock};

use crate::{EngineError, Plan};

/// a lease on the cache's copies, held from before its holder reads where they are until it's done
/// with them: one file named for no path, listing the paths, so a build leasing thousands holds one
/// descriptor. the file is locked before it's renamed into the leases directory, so the owner finds
/// only whole lists, each locked while its holder lives.
#[derive(Debug)]
pub(crate) struct Lease {
    held: File,
    at: PathBuf,
}

/// one writer's own directory in the cache's landing directory, where it makes what it then
/// renames to a stable name or into the leases. it's locked for as long as the writer lives, so
/// the sweep removes only what a writer that's gone left; it's made and locked under the
/// landing's shared lock, which the sweep takes whole, so the sweep never finds one not yet
/// locked. what's still in it when the writer is done goes with it.
#[derive(Debug)]
pub(crate) struct Writing {
    dir: PathBuf,
    _held: File,
}

impl Writing {
    pub(crate) fn new(cache: &CacheDir) -> io::Result<Self> {
        cache.make()?;
        let _making = lock::share(&cache.landing_lock())?;
        let dir = cache.landing().join(crate::unique_name(""));
        std::fs::create_dir(&dir)?;
        let held = File::open(&dir)?;
        held.lock()?;
        Ok(Self { dir, _held: held })
    }

    /// a temporary name in the writer's directory.
    pub(crate) fn join(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        // what a writer left is the sweep's once its lock is gone.
        let _ = remove(&self.dir);
    }
}

impl Lease {
    fn new(cache: &CacheDir, lines: impl IntoIterator<Item = String>) -> io::Result<Self> {
        let name = crate::unique_name("");
        let temporary = Writing::new(cache)?;
        let writing = temporary.join("lease");
        let mut held = File::create_new(&writing)?;
        held.lock()?;
        held.write_all(listed(lines).as_bytes())?;
        let at = cache.leases().join(name);
        std::fs::rename(&writing, &at)?;
        Ok(Self { held, at })
    }

    /// adds `lines` to the list, in one write. the caller holds the leases directory's shared
    /// lock, which a release takes whole, so no release reads the list halfway through it.
    fn add(&mut self, lines: impl IntoIterator<Item = String>) -> io::Result<()> {
        self.held.write_all(listed(lines).as_bytes())
    }
}

fn listed(lines: impl IntoIterator<Item = String>) -> String {
    let mut listed = String::new();
    for line in lines {
        listed.push_str(&line);
        listed.push('\n');
    }
    listed
}

impl Drop for Lease {
    fn drop(&mut self) {
        // a lease left behind by a holder that couldn't remove it holds nothing once its lock is
        // gone, and the sweep removes it then.
        let _ = std::fs::remove_file(&self.at);
    }
}

/// leases the build directories `dirs` in the front tier while their build hands them over, so
/// the sweep leaves each until the rows naming its copies are in. a directory's line is its whole
/// path, which no path's base name can be.
pub(crate) fn lease_dirs(cache: &CacheDir, dirs: &[PathBuf]) -> io::Result<Lease> {
    cache.make()?;
    Lease::new(
        cache,
        dirs.iter().map(|dir| dir.to_string_lossy().into_owned()),
    )
}

/// every path a live lease names. a lease whose lock is free was left by a holder that's gone,
/// and is removed.
pub(crate) fn leased(cache: &CacheDir) -> io::Result<HashSet<String>> {
    let mut leased = HashSet::new();
    let entries = match std::fs::read_dir(cache.leases()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(leased),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let at = entry?.path();
        let Ok(mut file) = File::open(&at) else {
            continue;
        };
        match file.try_lock_shared() {
            Ok(()) => {
                std::fs::remove_file(&at)?;
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                let mut listed = String::new();
                file.read_to_string(&mut listed)?;
                leased.extend(listed.lines().map(str::to_owned));
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(leased)
}

/// one reader of the cache, such as a build, with its one lease, which grows as the reader finds
/// more: every copy a row it read names stays where the row says for as long as this lives, or
/// until [`Leasing::release`].
#[derive(Debug)]
pub struct Leasing {
    cache: CacheDir,
    lease: std::sync::Mutex<Option<Lease>>,
}

impl Leasing {
    pub fn new(cache: CacheDir) -> Self {
        Self {
            cache,
            lease: std::sync::Mutex::new(None),
        }
    }

    pub fn cache(&self) -> &CacheDir {
        &self.cache
    }

    /// the rows of whichever of `paths` the cache is home to, each added to the lease. both are
    /// done under the leases directory's shared lock, which the owner takes whole to release a
    /// copy: a release either comes first, and the read finds where the copy went, or sees the
    /// lease and keeps the copy the read found.
    pub fn read(
        &self,
        database: &Database,
        paths: &[StorePath],
    ) -> Result<HashMap<StorePath, Cached>, EngineError> {
        let io = |source| EngineError::Io {
            path: self.cache.leases(),
            source,
        };
        let _shared = self.shared().map_err(io)?;
        let rows = database.read(|read| read.cached(paths))?;
        self.add(rows.keys()).map_err(io)?;
        Ok(rows)
    }

    /// each of `paths`' home, as [`shikumi_state::Read::homes`] resolves it, with every row it
    /// found added to the lease under the same shared lock [`Leasing::read`] takes.
    pub fn homes(
        &self,
        database: &Database,
        paths: &[StorePath],
    ) -> Result<HashMap<StorePath, shikumi_state::Homed>, EngineError> {
        let io = |source| EngineError::Io {
            path: self.cache.leases(),
            source,
        };
        let _shared = self.shared().map_err(io)?;
        let homes = database.read(|read| read.homes(paths))?;
        self.add(homes.values().filter_map(|home| match home {
            shikumi_state::Homed::Cache(Some(row)) => Some(&row.path),
            _ => None,
        }))
        .map_err(io)?;
        Ok(homes)
    }

    /// the leases directory's shared lock, held as long as what it returns lives.
    fn shared(&self) -> io::Result<File> {
        self.cache.make()?;
        let leases = File::open(self.cache.leases())?;
        leases.lock_shared()?;
        Ok(leases)
    }

    /// adds `paths` to the lease, made now if this reader has none yet and there's one to add.
    fn add<'a>(&self, paths: impl IntoIterator<Item = &'a StorePath>) -> io::Result<()> {
        let mut lines = paths
            .into_iter()
            .map(|path| path.base_name().to_owned())
            .peekable();
        if lines.peek().is_none() {
            return Ok(());
        }
        let mut lease = self.lease.lock().expect("no panic holds a lease");
        match &mut *lease {
            Some(lease) => lease.add(lines),
            None => Lease::new(&self.cache, lines).map(|new| *lease = Some(new)),
        }
    }

    /// lets every copy this read go, once nothing reads them.
    pub fn release(&self) {
        self.lease.lock().expect("no panic holds a lease").take();
    }
}

/// runs `release` with the leases directory's lock held whole, given every path a live lease
/// names, so no build leases a path and reads its row while a copy of it is let go.
pub(crate) fn releasing<R>(
    cache: &CacheDir,
    release: impl FnOnce(&HashSet<String>) -> Result<R, EngineError>,
) -> Result<R, EngineError> {
    let io = |source| EngineError::Io {
        path: cache.leases(),
        source,
    };
    cache.make().map_err(io)?;
    let leases = File::open(cache.leases()).map_err(io)?;
    leases.lock().map_err(io)?;
    release(&leased(cache).map_err(io)?)
}

/// `cached`'s stable name, made now if it has none: a link to its front-tier copy, until the
/// owner lands it there. it's made under the path's lock, so two builds that name one path name
/// it once. whatever else is there for a row in the front tier is replaced by the link: a link an
/// earlier build left to a copy since replaced, or a copy landed for a row since forgotten,
/// whose bytes failed their check.
pub fn name(cache: &CacheDir, cached: &Cached) -> io::Result<PathBuf> {
    cache.make()?;
    let named = cache.named(&cached.path);
    let _locked = lock::take(&cache.lock(&cached.path), |_| {})?;
    let Some(front) = &cached.front else {
        return Ok(named);
    };
    if std::fs::read_link(&named).is_ok_and(|target| target == *front) {
        return Ok(named);
    }
    let temporary = Writing::new(cache)?;
    let writing = temporary.join("link");
    std::os::unix::fs::symlink(front, &writing)?;
    put_named(&writing, &named)?;
    Ok(named)
}

/// puts what's at `made`, under a temporary name in a writer's landing directory, at the stable
/// name `named`, under its path's lock, which the caller holds. whatever is there, a link to a
/// front-tier copy or a copy no row stands for, is swapped for it whole, so the name's readers
/// never see it gone. this is the one way anything reaches a stable name: what's put here is the
/// whole copy, and where a record follows, the caller has synced it and syncs the names
/// directory after the rename, so no record ever precedes its bytes.
pub(crate) fn put_named(made: &Path, named: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(named) {
        Ok(_) => {
            rustix::fs::renameat_with(
                rustix::fs::CWD,
                made,
                rustix::fs::CWD,
                named,
                rustix::fs::RenameFlags::EXCHANGE,
            )?;
            remove(made)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => std::fs::rename(made, named),
        Err(error) => Err(error),
    }
}

/// what landing one path came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Landing {
    /// its copy is at its stable name, recorded; `front`, the copy it came from, no lease names
    /// and no build can read there any more, so the caller removes it. `synced` is how many of
    /// the copy's files and directories were synced before its name: that the landing reached
    /// each one's sync, not that the kernel wrote it.
    Landed { front: PathBuf, synced: usize },
    /// it had landed already, a later build's copy replaced the one asked for, or a live build's
    /// lease names it, so it stays in the front tier for a later landing.
    Nothing,
    /// its front-tier copy doesn't hold its recorded stats or the hash it's addressed with, so
    /// it's forgotten, and its unit runs again where a build wants it.
    Changed,
    /// the disk tier's filesystem has no room for it; it stays in the front tier.
    Full(PathBuf),
}

/// what a batch's landing came to: each path's, in the order asked, and the landing directory a
/// whole-filesystem sync ran over, none when every copy was synced on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Landed {
    pub(crate) each: Vec<Landing>,
    pub(crate) whole_filesystem: Option<PathBuf>,
}

/// where a landing stopped, in a test of what a crash there leaves.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Copied,
    Renamed,
}

/// lands each of `paths` whose row still names a front-tier copy in the disk tier, as one batch,
/// returning what each came to in `paths`' order. under the paths' locks it reads their rows
/// again, then checks each copy holds its stats, copies it under a temporary name, hashing it
/// against the hash it's addressed with, and syncs that copy's files and directories, all side by
/// side, each in its own copy's thread; then puts every copy no live lease names at its stable
/// name, syncs the names, and only then records them landed, in one write. what a crash leaves, a
/// temporary name or a stable name no row names as landed, the sweep removes.
pub(crate) fn land(
    cache: &CacheDir,
    database: &Database,
    paths: &[StorePath],
) -> Result<Landed, EngineError> {
    land_until(cache, database, paths, None)
}

/// what checking and copying one path's front-tier copy came to.
enum Copied {
    /// the checked copy, under its temporary name, and how many of its files and directories
    /// were synced.
    To(PathBuf, usize),
    Changed,
    Full,
}

fn land_until(
    cache: &CacheDir,
    database: &Database,
    paths: &[StorePath],
    #[cfg(test)] stop: Option<Stop>,
    #[cfg(not(test))] _stop: Option<()>,
) -> Result<Landed, EngineError> {
    let io = |at: &Path| {
        let at = at.to_owned();
        move |source| EngineError::Io { path: at, source }
    };
    let mut landings = vec![Landing::Nothing; paths.len()];
    let done = |each: Vec<Landing>| Landed {
        each,
        whole_filesystem: None,
    };
    cache.make().map_err(io(cache.root()))?;
    // taken in one order, so two owners never wait on each other's.
    let mut locking: Vec<&StorePath> = paths.iter().collect();
    locking.sort();
    locking.dedup();
    let _locked = locking
        .into_iter()
        .map(|path| lock::take(&cache.lock(path), |_| {}).map_err(io(&cache.lock(path))))
        .collect::<Result<Vec<_>, _>>()?;
    let rows = database.read(|read| read.cached(paths))?;
    // checked again before the rename, under the leases' lock; this one spares the copy.
    let leased = leased(cache).map_err(io(&cache.leases()))?;
    let landing: Vec<(usize, &Cached, &PathBuf)> = paths
        .iter()
        .enumerate()
        .filter_map(|(at, path)| {
            let row = rows.get(path)?;
            let front = row.front.as_ref()?;
            (!leased.contains(path.base_name())).then_some((at, row, front))
        })
        .collect();
    let temporary = Writing::new(cache).map_err(io(&cache.landing()))?;
    let copied = landing
        .par_iter()
        .map(|(_, row, front)| {
            if !row.stats.hold(front) {
                return Ok(Copied::Changed);
            }
            let copy = temporary.join(&crate::unique_name(&format!("{}.", row.path.base_name())));
            // a copy that holds its hash is synced here, in its own thread, before anything
            // names it.
            let synced = copy_hashing(front, &copy)
                .and_then(|hash| (hash == row.nar_hash).then(|| sync_copy(&copy)).transpose());
            match synced {
                Ok(Some(synced)) => Ok(Copied::To(copy, synced)),
                Ok(None) => remove(&copy).map(|()| Copied::Changed).map_err(io(&copy)),
                Err(error) => {
                    let _ = remove(&copy);
                    if error.raw_os_error() == Some(libc::ENOSPC) {
                        return Ok(Copied::Full);
                    }
                    Err(io(front)(error))
                }
            }
        })
        .collect::<Vec<Result<Copied, EngineError>>>();
    let mut changed = Vec::new();
    let mut checked = Vec::new();
    let mut failed = None;
    for ((at, row, front), copied) in landing.into_iter().zip(copied) {
        match copied {
            Ok(Copied::To(copy, synced)) => checked.push((at, row, front, copy, synced)),
            Ok(Copied::Changed) => {
                changed.push(row.path.clone());
                landings[at] = Landing::Changed;
            }
            Ok(Copied::Full) => landings[at] = Landing::Full(cache.root().to_owned()),
            Err(error) => failed = failed.or(Some(error)),
        }
    }
    if let Some(error) = failed {
        // the sweep takes the checked copies' temporary names.
        return Err(error);
    }
    if !changed.is_empty() {
        database.write(move |write| write.forget_cached(&changed))?;
    }
    if checked.is_empty() {
        return Ok(done(landings));
    }
    #[cfg(test)]
    if stop == Some(Stop::Copied) {
        return Ok(done(landings));
    }
    let landed: Vec<(usize, PathBuf, usize)> = releasing(cache, |leased| {
        let mut put = Vec::with_capacity(checked.len());
        for (at, row, front, copy, synced) in &checked {
            if leased.contains(row.path.base_name()) {
                remove(copy).map_err(io(copy))?;
                continue;
            }
            let named = cache.named(&row.path);
            put_named(copy, &named).map_err(io(&named))?;
            put.push((*at, row.path.clone(), (*front).clone(), named, *synced));
        }
        #[cfg(test)]
        if stop == Some(Stop::Renamed) {
            return Ok(Vec::new());
        }
        if !put.is_empty() {
            sync_names(cache).map_err(io(&cache.names()))?;
        }
        let stats = put
            .par_iter()
            .map(|(_, _, _, named, _)| CopyStats::of(named).map_err(io(named)))
            .collect::<Result<Vec<_>, _>>()?;
        let recording: Vec<(StorePath, PathBuf, CopyStats)> = put
            .iter()
            .zip(stats)
            .map(|((_, path, front, _, _), stats)| (path.clone(), front.clone(), stats))
            .collect();
        #[cfg(test)]
        durable::note("recorded");
        let recorded = database.write(move |write| {
            recording
                .iter()
                .map(|(path, front, stats)| write.land_cached(path, front, stats))
                .collect::<Result<Vec<bool>, _>>()
        })?;
        Ok(put
            .into_iter()
            .zip(recorded)
            .filter(|(_, recorded)| *recorded)
            .map(|((at, _, front, _, synced), _)| (at, front, synced))
            .collect::<Vec<_>>())
    })?;
    for (at, front, synced) in landed {
        landings[at] = Landing::Landed { front, synced };
    }
    Ok(done(landings))
}

/// syncs every file and directory of the copy at `copy`, deepest first, so its bytes are on disk
/// before anything names it, and returns how many it synced. a symlink has nothing of its own to
/// sync: the directory holding it is synced. each copy is synced in the thread that made it, side
/// by side with the others, rather than the whole filesystem at once, which would wait on every
/// other program's writes too.
fn sync_copy(copy: &Path) -> io::Result<usize> {
    let kind = std::fs::symlink_metadata(copy)?.file_type();
    if kind.is_symlink() {
        return Ok(0);
    }
    let mut synced = 0;
    if kind.is_dir() {
        for entry in std::fs::read_dir(copy)? {
            synced += sync_copy(&entry?.path())?;
        }
    }
    File::open(copy)?.sync_all()?;
    Ok(synced + 1)
}

/// syncs the stable names' directory, so a rename into it is on disk before a record naming what
/// it put there: syncing each copy first makes the copy's bytes durable, not the directory entry
/// the rename makes after.
pub(crate) fn sync_names(cache: &CacheDir) -> io::Result<()> {
    File::open(cache.names())?.sync_all()?;
    #[cfg(test)]
    durable::note("names synced");
    Ok(())
}

/// the order a test sees a landing's durability steps in, on its own thread.
#[cfg(test)]
pub(crate) mod durable {
    use std::cell::RefCell;

    thread_local! {
        static STEPS: RefCell<Vec<&'static str>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn note(step: &'static str) {
        STEPS.with(|steps| steps.borrow_mut().push(step));
    }

    pub(crate) fn take() -> Vec<&'static str> {
        STEPS.with(|steps| std::mem::take(&mut *steps.borrow_mut()))
    }
}

/// copies the tree at `from` to `to` by streaming its NAR into a restore of it, hashing the NAR
/// on the way, so the hash is of exactly the bytes the copy was made from.
fn copy_hashing(from: &Path, to: &Path) -> io::Result<shikumi_derivation::Sha256> {
    let (reader, writer) = io::pipe()?;
    std::thread::scope(|scope| {
        let dumping = scope.spawn(move || {
            let _site = shikumi_parallel::thread_site();
            let mut out = io::BufWriter::new(writer);
            shikumi_derivation::dump_into(from, &mut out)?;
            out.flush()
        });
        let restored = restore_hashing(reader, to);
        dumping.join().expect("a NAR's dump never panics")?;
        restored
    })
}

/// restores the NAR `nar` reads into `to`, hashing every byte it reads, what follows the NAR's
/// end included, so the hash is of exactly what was read; the one way a copy or a seed is made
/// from a NAR and held to its hash.
pub(crate) fn restore_hashing(nar: impl Read, to: &Path) -> io::Result<shikumi_derivation::Sha256> {
    let mut reading = HashingReader {
        inner: io::BufReader::with_capacity(1 << 20, nar),
        hashing: Hashing::new(io::sink()),
    };
    shikumi_derivation::restore(&mut reading, to)?;
    io::copy(&mut reading, &mut io::sink())?;
    Ok(reading.hashing.finish().0)
}

/// a reader that hashes what it reads.
struct HashingReader<R> {
    inner: R,
    hashing: Hashing<io::Sink>,
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.hashing.write_all(&buffer[..read])?;
        Ok(read)
    }
}

/// publishes in the store each of `wanted` the store lacks that Shikumi's cache holds, with what
/// it refers to that the cache holds too, each from its copy, in one add, each path after those it
/// refers to: what something asks the store for, such as a confirmation's inputs. `wanted` is held
/// in `hold` first. returns what it added and what of `wanted` neither the store nor the cache
/// has.
pub(crate) async fn publish<T: shikumi_transport::StoreTransport>(
    store: &T,
    (database, cache, dir): (&Database, &CacheDir, &shikumi_derivation::StoreDir),
    hold: &T::Hold,
    wanted: Vec<StorePath>,
) -> Result<(Vec<StorePath>, Vec<StorePath>), EngineError> {
    let valid = store.hold(hold, &wanted).await?;
    let mut asked: Vec<StorePath> = wanted
        .iter()
        .filter(|path| !valid.contains(*path))
        .cloned()
        .collect();
    let wanting: HashSet<&StorePath> = wanted.iter().collect();
    let mut rows: BTreeMap<StorePath, Cached> = BTreeMap::new();
    let mut missing = Vec::new();
    // every round's copies stay where its rows say until the add has read them.
    let leasing = std::sync::Arc::new(Leasing::new(cache.clone()));
    while !asked.is_empty() {
        let found = shikumi_parallel::blocking({
            let (leasing, database) = (leasing.clone(), database.clone());
            let round = std::mem::take(&mut asked);
            move || leasing.read(&database, &round).map(|found| (found, round))
        })
        .await;
        let (found, round) = found?;
        let mut next = Vec::new();
        for path in round {
            match found.get(&path) {
                Some(row) => {
                    next.extend(
                        row.references
                            .iter()
                            .filter(|reference| {
                                !rows.contains_key(*reference) && **reference != path
                            })
                            .cloned(),
                    );
                    rows.insert(path, row.clone());
                }
                None if wanting.contains(&path) => missing.push(path),
                None => {}
            }
        }
        // what a cached path refers to is held as well, so what the store has of it stays.
        let held = store.hold(hold, &next).await?;
        asked = next
            .into_iter()
            .filter(|path| !held.contains(path))
            .collect();
    }
    let ordered = crate::schedule::refers_first(
        rows.into_values()
            .map(|row| {
                let references = row.references.iter().cloned().collect();
                (row.path.clone(), references, row)
            })
            .collect(),
    );
    let mut sources = Vec::with_capacity(ordered.len());
    let mut added = Vec::with_capacity(ordered.len());
    for (path, _, row) in ordered {
        sources.push(source_nar(&row, cache, dir)?);
        added.push(path);
    }
    if !sources.is_empty() {
        store.add_sources(sources).await?;
    }
    drop(leasing);
    Ok((added, missing))
}

/// makes valid in the store each binary `unit`'s output runs at its store path, as an
/// integration test starts the binary `CARGO_BIN_EXE_<name>` names, before it runs: an owned
/// build homes a fresh output in Shikumi's cache, never at its store path, so the path names
/// nothing until it's published from its copy. `outputs` are the build's, by unit; `hold` keeps
/// what's published while the caller runs the unit. a binary the store has is left as it is, so
/// this is a test run's cost, once per binary's bytes, never a build's. returns what it added.
pub async fn ready_to_run<T: shikumi_transport::StoreTransport + Send + Sync + 'static, P: Plan>(
    engine: &crate::Engine<T>,
    plan: &P,
    unit: usize,
    outputs: &[StorePath],
    hold: &T::Hold,
) -> Result<Vec<StorePath>, EngineError> {
    let wanted = plan
        .runs(unit)
        .into_iter()
        .map(|input| outputs[input].clone())
        .collect();
    let core = &engine.core;
    let (added, missing) = publish(
        &*core.store,
        (&core.database, &core.cache.dir, &core.dir),
        hold,
        wanted,
    )
    .await?;
    if !missing.is_empty() {
        return Err(EngineError::Unrunnable {
            unit: plan.units()[unit].name.clone(),
            missing,
        });
    }
    Ok(added)
}

/// `row`'s copy in `cache` as what the store adds: the address it's cached under, and its NAR,
/// dumped from an output's tree or streamed from a snapshot's file, which is a NAR already.
pub(crate) fn source_nar(
    row: &Cached,
    cache: &CacheDir,
    dir: &shikumi_derivation::StoreDir,
) -> Result<shikumi_transport::SourceNar, EngineError> {
    let name = shikumi_derivation::StoreName::new(row.path.name())
        .map_err(|error| EngineError::Plan(format!("a cached path's name: {error}")))?;
    let address = dir
        .source_address(
            &name,
            row.nar_hash,
            shikumi_derivation::References::new(row.references.iter().cloned().collect()),
        )
        .map_err(|error| EngineError::self_reference(row.path.name(), error))?;
    let copy = row.copy(cache);
    let nar = match row.kind {
        CachedKind::Output => shikumi_transport::produced(move |mut out| {
            shikumi_derivation::dump_into(&copy, &mut out)
        }),
        CachedKind::Snapshot => {
            shikumi_transport::produced(move |out| io::copy(&mut File::open(&copy)?, out).map(drop))
        }
    };
    Ok(shikumi_transport::SourceNar {
        address,
        nar_size: row.bytes,
        nar,
    })
}

/// what eviction did: the paths it let go of, and those it handed to the store because the store
/// holds them.
#[derive(Debug, Default)]
pub struct Evicted {
    pub forgotten: Vec<StorePath>,
    pub to_store: Vec<StorePath>,
}

/// one path eviction lets go of: its copy as the plan read it, its last use then, and whether the
/// store held it then, which makes it the store's rather than forgotten.
#[derive(Debug, Clone)]
pub struct Evicting {
    pub copy: shikumi_state::CachedCopy,
    pub used: Option<i64>,
    pub to_store: bool,
}

/// which landed paths eviction lets go of, to keep the cache's disk tier within its bound, the
/// smaller of a tenth of its filesystem's size and half of what's free there counting the disk
/// tier's own bytes as free, unless `bound` overrides it: least recently used first, by the times
/// in the state database, never a path a registered worktree's kept generations, or the set a
/// build named for its owner, list. the store is asked which of them it holds. a worktree whose
/// generations directory is gone leaves the registry first. what's kept past the bound because
/// generations list it is said by name, and fails nothing. the owner's upkeep lets each go, in its
/// lane, as [`evict_one`] does.
pub async fn plan_eviction<T: shikumi_transport::StoreTransport>(
    store: &T,
    database: &Database,
    cache: &CacheDir,
    bound: Option<u64>,
) -> Result<(Vec<Evicting>, Vec<String>), EngineError> {
    let (rows, worktrees, warm) = database
        .read_blocking(|read| Ok((read.landed_copies()?, read.worktrees()?, read.warm()?)))
        .await?;
    let total: u64 = rows.iter().map(|row| row.bytes).sum();
    let at = cache.root().to_owned();
    let (kept, gone_worktrees, room) = shikumi_parallel::blocking(move || {
        let mut kept = BTreeSet::new();
        let mut gone = Vec::new();
        for roots in worktrees {
            if !roots.exists() {
                gone.push(roots);
                continue;
            }
            let generations =
                shikumi_outputs::Generations::new(&roots, std::num::NonZeroUsize::MIN);
            kept.extend(generations.kept_local());
        }
        (kept, gone, shikumi_state::memory::space_at(&at))
    })
    .await;
    if !gone_worktrees.is_empty() {
        database
            .write_blocking(move |write| {
                gone_worktrees
                    .iter()
                    .try_for_each(|roots| write.forget_worktree(roots))
            })
            .await?;
    }
    let bound = bound
        .or_else(|| room.map(|space| (space.size / 10).min(space.free.saturating_add(total) / 2)));
    let Some(bound) = bound.filter(|bound| total > *bound) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let last_used: HashMap<StorePath, i64> = warm.into_iter().collect();
    let mut candidates: Vec<shikumi_state::CachedCopy> = rows
        .into_iter()
        .filter(|row| !kept.contains(&row.path))
        .collect();
    candidates.sort_by(|a, b| {
        let used = |row: &shikumi_state::CachedCopy| last_used.get(&row.path).copied().unwrap_or(0);
        (used(a), &a.path).cmp(&(used(b), &b.path))
    });
    let mut over = total - bound;
    let mut chosen = Vec::new();
    for row in candidates {
        if over == 0 {
            break;
        }
        over = over.saturating_sub(row.bytes);
        chosen.push(row);
    }
    let mut warnings = Vec::new();
    if over > 0 {
        warnings.push(format!(
            "the cache at {} keeps {over} bytes past its bound of {bound}, which the worktrees' kept generations list",
            cache.root().display()
        ));
    }
    let paths: Vec<StorePath> = chosen.iter().map(|row| row.path.clone()).collect();
    let hold = T::Hold::default();
    let held = store.hold(&hold, &paths).await?;
    Ok((
        chosen
            .into_iter()
            .map(|copy| {
                let to_store = held.contains(&copy.path);
                let used = last_used.get(&copy.path).copied();
                Evicting {
                    copy,
                    used,
                    to_store,
                }
            })
            .collect(),
        warnings,
    ))
}

/// lets `evicting` go, unless a live build leases it or it isn't what the plan chose any more:
/// its record becomes the store's, or goes with the action rows naming it, and its row goes, with
/// no build able to lease it and read its row meanwhile; then its copy and its stable name are
/// removed. its lock is held throughout, taken before the leases' as a landing takes them, so no
/// landing or name of it runs meanwhile. says whether it went.
pub(crate) fn evict_one(
    cache: &CacheDir,
    database: &Database,
    evicting: &Evicting,
) -> Result<bool, EngineError> {
    let row = &evicting.copy;
    let io = |at: PathBuf| move |source| EngineError::Io { path: at, source };
    let _locked = lock::take(&cache.lock(&row.path), |_| {}).map_err(io(cache.lock(&row.path)))?;
    let gone = releasing(cache, |leased| {
        if leased.contains(row.path.base_name()) || !as_planned(database, evicting)? {
            return Ok(false);
        }
        let (path, to_store) = (row.path.clone(), evicting.to_store);
        database.write(move |write| {
            let one = std::slice::from_ref(&path);
            if to_store {
                write.home_in_store(one)?;
            } else {
                write.forget_outputs(one)?;
            }
            write.forget_cached(one)
        })?;
        Ok(true)
    })?;
    if gone {
        let (copy, named) = (row.copy(cache), cache.named(&row.path));
        remove(&copy).map_err(io(copy))?;
        remove(&named).map_err(io(named))?;
    }
    Ok(gone)
}

/// whether `evicting` is still what the plan chose, read under its lock: its row is the landed
/// copy the plan read, nothing has used it since, and no registered worktree's kept generations,
/// or set named for an owner, list it. the plan is made before the lane, so a build or another
/// worktree's owner may have changed any of them by the time its step runs.
fn as_planned(database: &Database, evicting: &Evicting) -> Result<bool, EngineError> {
    let path = &evicting.copy.path;
    let (row, used, worktrees) = database.read(|read| {
        Ok((
            read.cached(std::iter::once(path))?.remove(path),
            read.last_used(path)?,
            read.worktrees()?,
        ))
    })?;
    let landed = row.is_some_and(|row| row.front.is_none() && row.bytes == evicting.copy.bytes);
    if !landed || used != evicting.used {
        return Ok(false);
    }
    Ok(!worktrees.iter().any(|roots| {
        shikumi_outputs::Generations::new(roots, std::num::NonZeroUsize::MIN)
            .kept_local()
            .contains(path)
    }))
}

/// removes the file or tree at `at`, if anything is there.
pub(crate) fn remove(at: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(at) {
        Ok(metadata) if metadata.is_dir() => shikumi_tree::remove_tree(at),
        Ok(_) => std::fs::remove_file(at),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// removes what no row needs from the cache's own directories: what a writer that's gone left in
/// the landing directory, and every stable name no row names, whether a crash left it before its
/// record or eviction let its row go. a writer anywhere, another worktree's owner copying a
/// snapshot included, may be at work while it runs: a live writer's directory is locked, and a
/// name being put and recorded is under its path's lock, so the sweep passes over both.
pub(crate) fn sweep(cache: &CacheDir, database: &Database) -> Result<(), EngineError> {
    let io = |at: &Path| {
        let at = at.to_owned();
        move |source| EngineError::Io { path: at, source }
    };
    let listed = |dir: &Path| -> Result<Vec<PathBuf>, EngineError> {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.path()).map_err(io(dir)))
                .collect(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(io(dir)(error)),
        }
    };
    cache.make().map_err(io(cache.root()))?;
    {
        let _whole =
            lock::take(&cache.landing_lock(), |_| {}).map_err(io(&cache.landing_lock()))?;
        for at in listed(&cache.landing())? {
            if at.is_dir() {
                let dir = File::open(&at).map_err(io(&at))?;
                match dir.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => continue,
                    Err(std::fs::TryLockError::Error(error)) => return Err(io(&at)(error)),
                }
            }
            remove(&at).map_err(io(&at))?;
        }
    }
    let names = listed(&cache.names())?;
    let read = |paths: &[StorePath]| -> Result<HashMap<StorePath, Option<PathBuf>>, EngineError> {
        Ok(database
            .read(|read| read.cached(paths))?
            .into_iter()
            .map(|(path, row)| (path, row.front))
            .collect())
    };
    let paths: Vec<StorePath> = names
        .iter()
        .filter_map(|at| StorePath::from_base_name(at.file_name()?.to_str()?).ok())
        .collect();
    let copies = read(&paths)?;
    for at in names {
        let Some(path) = at
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| StorePath::from_base_name(name).ok())
        else {
            remove(&at).map_err(io(&at))?;
            continue;
        };
        if needed(&at, copies.get(&path)) {
            continue;
        }
        // a writer puts a name and records it under the path's lock, so one held now may be
        // mid-way; one that's free is read again under it.
        let Some(_locked) = lock::try_take(&cache.lock(&path)).map_err(io(&cache.lock(&path)))?
        else {
            continue;
        };
        if needed(&at, read(std::slice::from_ref(&path))?.get(&path)) {
            continue;
        }
        remove(&at).map_err(io(&at))?;
    }
    leased(cache).map_err(io(&cache.leases()))?;
    Ok(())
}

/// whether the stable name at `at` is the copy its row, `front` as read, names: a landed row's
/// copy is its stable name, and a row in the front tier names the link to its copy there.
fn needed(at: &Path, front: Option<&Option<PathBuf>>) -> bool {
    match front {
        Some(None) => true,
        Some(front) => std::fs::read_link(at).ok() == *front,
        None => false,
    }
}

/// the rows already recorded for `rows`' paths with the same hash whose copies hold their stats,
/// read and statted before the hand-over's write, so its transaction never walks a tree.
pub(crate) fn holding_earlier(
    cache: &CacheDir,
    database: &Database,
    rows: &[Cached],
) -> Result<HashMap<StorePath, Cached>, EngineError> {
    let hashes: HashMap<&StorePath, shikumi_derivation::Sha256> =
        rows.iter().map(|row| (&row.path, row.nar_hash)).collect();
    let earlier = database.read(|read| read.cached(rows.iter().map(|row| &row.path)))?;
    Ok(earlier
        .into_par_iter()
        .filter(|(path, earlier)| {
            hashes.get(path) == Some(&earlier.nar_hash) && earlier.stats.hold(&earlier.copy(cache))
        })
        .collect())
}

/// records `rows` in `write`'s transaction, apart from each whose path's row is still the one
/// `holding` found holding, which stays: the copy its readers have stays where they found it,
/// and the later copy, which no row names, goes with the cache's sweep. returns the row each
/// path has now.
pub(crate) fn record_over(
    write: &shikumi_state::Write<'_>,
    rows: Vec<Cached>,
    holding: &HashMap<StorePath, Cached>,
) -> Result<BTreeMap<StorePath, Cached>, shikumi_state::StateError> {
    let earlier = write.cached(rows.iter().map(|row| &row.path))?;
    let mut now = BTreeMap::new();
    let mut recording = Vec::with_capacity(rows.len());
    for row in rows {
        match earlier.get(&row.path) {
            Some(earlier) if holding.get(&row.path) == Some(earlier) => {
                now.insert(row.path, earlier.clone());
            }
            _ => recording.push(row),
        }
    }
    write.record_cached(&recording)?;
    now.extend(recording.into_iter().map(|row| (row.path.clone(), row)));
    Ok(now)
}

/// each build's directory in the front tiers at `handed` that holds no copy a row names and that
/// no build is handing over, which the owner removes. a build leases its directory before it
/// moves it in and lets the lease go once its rows are in, so the directories are listed first,
/// then the leases read, then the rows: a directory listed was leased before, and either its
/// lease is still there or its rows are.
pub(crate) fn unnamed_builds(
    (cache, handed): (&CacheDir, &[PathBuf]),
    database: &Database,
) -> Result<Vec<PathBuf>, EngineError> {
    unnamed_builds_after((cache, handed), database, || {})
}

/// [`unnamed_builds`], with `between` run after the leases are read and before the rows are.
fn unnamed_builds_after(
    (cache, handed): (&CacheDir, &[PathBuf]),
    database: &Database,
    between: impl FnOnce(),
) -> Result<Vec<PathBuf>, EngineError> {
    let mut builds = Vec::new();
    for dir in handed {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(EngineError::Io {
                    path: dir.clone(),
                    source,
                });
            }
        };
        for entry in entries {
            builds.push(
                entry
                    .map_err(|source| EngineError::Io {
                        path: dir.clone(),
                        source,
                    })?
                    .path(),
            );
        }
    }
    let leased = leased(cache).map_err(|source| EngineError::Io {
        path: cache.leases(),
        source,
    })?;
    between();
    // each front-tier copy is inside the directory of the build that handed it over, which is
    // one entry of a front tier.
    let named: HashSet<PathBuf> = database
        .read(|read| read.cached_in_front())?
        .into_iter()
        .filter_map(|row| {
            let front = row.front?;
            handed.iter().find_map(|dir| {
                let first = front.strip_prefix(dir).ok()?.components().next()?;
                Some(dir.join(first))
            })
        })
        .collect();
    builds.retain(|build| {
        !leased.contains(build.to_string_lossy().as_ref()) && !named.contains(build)
    });
    Ok(builds)
}

#[cfg(test)]
mod tests {
    use super::*;

    use shikumi_derivation::Sha256;

    // a copy a live reading leased stays where its row says, and the row with it, until the
    // reading is gone; then it lands.
    #[test]
    fn a_leased_copy_isnt_landed_from_under_its_reader() {
        let (fixture, cached) = fixture();
        let reading = Leasing::new(fixture.cache.clone());
        let rows = reading
            .read(&fixture.database, std::slice::from_ref(&cached.path))
            .unwrap();
        assert_eq!(rows[&cached.path].front, Some(fixture.front.clone()));
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Nothing);
        assert_eq!(
            row(&fixture, &cached.path).unwrap().front,
            Some(fixture.front.clone())
        );
        assert!(cached.stats.hold(&fixture.front));
        drop(reading);
        assert_eq!(
            land_one(&fixture, &cached.path).unwrap(),
            Landing::Landed {
                front: fixture.front.clone(),
                synced: 2,
            }
        );
        consistent(&fixture);
    }

    // a second build that makes an output whose copy the cache holds whole keeps the row its
    // readers found, and its own copy is the one no row names; a row that changed since its copy
    // was checked, or whose copy doesn't hold, is replaced.
    #[test]
    fn a_later_copy_of_a_held_output_leaves_the_earlier_row() {
        let (fixture, first) = fixture();
        let later = fixture.front.parent().unwrap().join("later-out");
        std::fs::create_dir_all(&later).unwrap();
        std::fs::write(later.join("lib.rlib"), "!<arch>\n").unwrap();
        let mut second = first.clone();
        second.front = Some(later.clone());
        second.stats = CopyStats::of(&later).unwrap();
        let over = |fixture: &Fixture, changed_between: bool| {
            let rows = vec![second.clone()];
            let holding = holding_earlier(&fixture.cache, &fixture.database, &rows).unwrap();
            if changed_between {
                // the owner lands the earlier copy after the check and before the write.
                land_one(fixture, &first.path).unwrap();
            }
            fixture
                .database
                .write(move |write| record_over(write, rows, &holding))
                .unwrap()
        };
        let now = over(&fixture, false);
        assert_eq!(now[&first.path], first, "the earlier row was replaced");
        assert_eq!(row(&fixture, &first.path).unwrap(), first);
        let now = over(&fixture, true);
        assert_eq!(
            now[&first.path], second,
            "a row changed since the check stayed"
        );
        record(&fixture.database, &fixture.front, "out");
        std::fs::write(fixture.front.join("lib.rlib"), "changed\n").unwrap();
        let now = over(&fixture, false);
        assert_eq!(now[&first.path], second, "a changed copy's row stayed");
        assert_eq!(row(&fixture, &first.path).unwrap(), second);
    }

    // a build whose directory is in the front tier, leased, with its rows not yet in, records
    // them and lets its lease go while the owner looks for directories nothing names: the
    // directory stays, since the leases are read before the rows.
    #[test]
    fn a_build_handing_over_during_the_owners_sweep_keeps_its_directory() {
        let (fixture, _) = fixture();
        let handed = fixture
            .front
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("handed");
        let left = handed.join("1-0");
        std::fs::create_dir_all(&left).unwrap();
        let build = handed.join("1-1");
        std::fs::create_dir_all(build.join("0")).unwrap();
        std::fs::write(build.join("0").join("lib.rlib"), "!<arch>\n").unwrap();
        let handing = lease_dirs(&fixture.cache, std::slice::from_ref(&build)).unwrap();
        let unnamed = unnamed_builds_after(
            (&fixture.cache, std::slice::from_ref(&handed)),
            &fixture.database,
            || {
                record(&fixture.database, &build.join("0"), "handing");
                drop(handing);
            },
        )
        .unwrap();
        assert_eq!(unnamed, vec![left], "only the directory nothing names goes");
    }

    fn land_one(fixture: &Fixture, path: &StorePath) -> Result<Landing, EngineError> {
        land(
            &fixture.cache,
            &fixture.database,
            std::slice::from_ref(path),
        )
        .map(|mut landed| landed.each.remove(0))
    }

    // a batch lands each path as one landing would, in the order it was asked: a leased copy
    // stays, a changed one is forgotten, a path with no row is nothing, and the rest land, with
    // the one sync and the one record the batch makes.
    #[test]
    fn a_batch_lands_each_path_as_one_landing_would_in_order() {
        let (fixture, leased_row) = fixture();
        let other = |name: &str| {
            let front = fixture.front.parent().unwrap().join(name);
            std::fs::create_dir_all(&front).unwrap();
            std::fs::write(front.join("lib.rlib"), name).unwrap();
            (record(&fixture.database, &front, name), front)
        };
        let (landing, landing_front) = other("landing");
        let (changed, changed_front) = other("changed");
        shikumi_testing::after(
            &changed_front.join("lib.rlib"),
            fixture.front.parent().unwrap(),
        );
        std::fs::write(changed_front.join("lib.rlib"), "changes").unwrap();
        let reader = Leasing::new(fixture.cache.clone());
        reader
            .read(&fixture.database, std::slice::from_ref(&leased_row.path))
            .unwrap();
        let asked = [
            changed.path.clone(),
            path("none"),
            leased_row.path.clone(),
            landing.path.clone(),
        ];
        assert_eq!(
            land(&fixture.cache, &fixture.database, &asked)
                .unwrap()
                .each,
            [
                Landing::Changed,
                Landing::Nothing,
                Landing::Nothing,
                Landing::Landed {
                    synced: 2,
                    front: landing_front
                }
            ]
        );
        assert_eq!(row(&fixture, &changed.path), None);
        assert!(row(&fixture, &leased_row.path).unwrap().front.is_some());
        assert_eq!(row(&fixture, &landing.path).unwrap().front, None);
        consistent(&fixture);
    }

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        cache: CacheDir,
        database: Database,
        front: PathBuf,
    }

    /// a cache with one output recorded at a front-tier copy, `out`, holding one file.
    fn fixture() -> (Fixture, Cached) {
        let directory = tempfile::tempdir().unwrap();
        let cache = CacheDir::new(directory.path().join("cache"));
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let front = directory.path().join("front").join("out");
        std::fs::create_dir_all(&front).unwrap();
        std::fs::write(front.join("lib.rlib"), "!<arch>\n").unwrap();
        let row = record(&database, &front, "out");
        (
            Fixture {
                _directory: directory,
                cache,
                database,
                front,
            },
            row,
        )
    }

    fn record(database: &Database, front: &Path, name: &str) -> Cached {
        let row = Cached {
            path: path(name),
            kind: CachedKind::Output,
            nar_hash: nar_hash(front),
            bytes: 8,
            references: Vec::new(),
            stats: CopyStats::of(front).unwrap(),
            front: Some(front.to_owned()),
        };
        database
            .write({
                let row = row.clone();
                move |write| write.record_cached(std::slice::from_ref(&row))
            })
            .unwrap();
        row
    }

    fn nar_hash(at: &Path) -> Sha256 {
        let mut hashing = Hashing::new(io::sink());
        shikumi_derivation::dump_into(at, &mut hashing).unwrap();
        hashing.finish().0
    }

    fn row(fixture: &Fixture, path: &StorePath) -> Option<Cached> {
        fixture
            .database
            .read(|read| read.cached(std::iter::once(path)))
            .unwrap()
            .remove(path)
    }

    /// every row's copy is where it says, whole, and every stable name is a row's.
    fn consistent(fixture: &Fixture) {
        let rows = fixture.database.read(|read| read.all_cached()).unwrap();
        for row in &rows {
            let copy = row.copy(&fixture.cache);
            assert!(
                row.stats.hold(&copy),
                "{} is recorded at {}, which doesn't hold it",
                row.path,
                copy.display()
            );
        }
        if let Ok(entries) = std::fs::read_dir(fixture.cache.names()) {
            for entry in entries {
                let name = entry.unwrap().file_name();
                assert!(
                    rows.iter()
                        .any(|row| row.path.base_name() == name.to_string_lossy()),
                    "{name:?} is a stable name no row names"
                );
            }
        }
    }

    // a landed tree is synced copy by copy, never by a sync of its whole filesystem: its root, its
    // nested directory and its two files are each synced before its name, its symlink by the
    // directory holding it, and the batch says no whole-filesystem sync ran. the count says the
    // landing reached each sync, not that the kernel wrote it.
    #[test]
    fn a_landed_tree_syncs_each_of_its_entries_and_not_its_filesystem() {
        let (fixture, _) = fixture();
        let front = fixture.front.parent().unwrap().join("tree");
        std::fs::create_dir_all(front.join("nested")).unwrap();
        std::fs::write(front.join("lib.rlib"), "!<arch>\n").unwrap();
        std::fs::write(front.join("nested").join("lib.rmeta"), "rust").unwrap();
        std::os::unix::fs::symlink("lib.rlib", front.join("link")).unwrap();
        let tree = record(&fixture.database, &front, "tree");
        let landed = land(
            &fixture.cache,
            &fixture.database,
            std::slice::from_ref(&tree.path),
        )
        .unwrap();
        assert_eq!(landed.whole_filesystem, None);
        assert_eq!(
            landed.each,
            [Landing::Landed {
                front: front.clone(),
                synced: 4,
            }]
        );
        consistent(&fixture);
    }

    // a landing makes the stable name the checked copy and records it there, and a copy the owner
    // releases afterwards is no longer what anything reads.
    #[test]
    fn a_landed_output_is_read_at_its_stable_name() {
        let (fixture, cached) = fixture();
        let landed = land_one(&fixture, &cached.path).unwrap();
        assert_eq!(
            landed,
            Landing::Landed {
                front: fixture.front.clone(),
                synced: 2,
            }
        );
        let row = row(&fixture, &cached.path).unwrap();
        assert_eq!(row.front, None);
        assert_eq!(
            std::fs::read(fixture.cache.named(&cached.path).join("lib.rlib")).unwrap(),
            b"!<arch>\n"
        );
        remove(&fixture.front).unwrap();
        consistent(&fixture);
    }

    // a copy changed in the front tier between two builds, after its stats were recorded, is
    // never landed or read: its row goes, and its unit runs again where a build wants it.
    #[test]
    fn a_copy_changed_between_two_builds_is_forgotten() {
        let (fixture, cached) = fixture();
        shikumi_testing::after(
            &fixture.front.join("lib.rlib"),
            fixture.front.parent().unwrap(),
        );
        std::fs::write(fixture.front.join("lib.rlib"), "changed\n").unwrap();
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Changed);
        assert_eq!(row(&fixture, &cached.path), None);
        assert!(!fixture.cache.named(&cached.path).exists());
    }

    // a copy whose bytes don't give the hash it's addressed with, as one changed while the owner
    // copied it reads, is refused rather than landed, with its row.
    #[test]
    fn a_copy_that_doesnt_give_its_hash_is_refused() {
        let (fixture, mut cached) = fixture();
        cached.nar_hash = Sha256::from_bytes([9; 32]);
        fixture
            .database
            .write({
                let cached = cached.clone();
                move |write| write.record_cached(std::slice::from_ref(&cached))
            })
            .unwrap();
        assert_eq!(land_one(&fixture, &cached.path).unwrap(), Landing::Changed);
        assert_eq!(row(&fixture, &cached.path), None);
        assert!(!fixture.cache.named(&cached.path).exists());
        assert_eq!(
            std::fs::read_dir(fixture.cache.landing()).unwrap().count(),
            0
        );
    }

    // a landing's rename into the stable names is made durable before its record: a power cut
    // can't be planted here, so this holds the order the guarantee rests on, the names
    // directory's sync after the renames and before the row says landed.
    #[test]
    fn a_landing_syncs_its_names_before_it_records_them() {
        let (fixture, cached) = fixture();
        durable::take();
        assert!(matches!(
            land_one(&fixture, &cached.path).unwrap(),
            Landing::Landed { .. }
        ));
        assert_eq!(
            durable::take(),
            vec!["names synced", "recorded"],
            "the record came before its rename was durable"
        );
    }

    // a stable name left holding a copy that no longer stands for its row, as a landed copy that
    // failed its check and whose unit ran again leaves, is pointed at the row's checked copy in
    // the front tier, so nothing that names the path reads bytes nothing checked.
    #[test]
    fn a_name_holding_an_unchecked_copy_is_pointed_at_the_rows_copy() {
        let (fixture, cached) = fixture();
        let named = fixture.cache.named(&cached.path);
        fixture.cache.make().unwrap();
        std::fs::create_dir(&named).unwrap();
        std::fs::write(named.join("lib.rlib"), "bytes that failed their check").unwrap();
        assert_eq!(name(&fixture.cache, &cached).unwrap(), named);
        assert_eq!(
            std::fs::read_link(&named).ok().as_ref(),
            cached.front.as_ref(),
            "the stable name still holds a copy its row doesn't name"
        );
    }

    // the sweep takes only what a writer that's gone left: a live writer's temporary, and a
    // stable name its writer still holds the path's lock over between the rename and the record,
    // as an owner copying a snapshot outside the lane does, stay; once each writer lets go, the
    // sweep takes what no row names.
    #[test]
    fn the_sweep_leaves_what_a_live_writer_holds() {
        let (fixture, _) = fixture();
        let writing = Writing::new(&fixture.cache).unwrap();
        let temporary = writing.join("snapshot");
        std::fs::write(&temporary, "half written").unwrap();
        let unrecorded = path("unrecorded");
        let named = fixture.cache.named(&unrecorded);
        std::fs::write(&named, "renamed, not yet recorded").unwrap();
        let holding = lock::take(&fixture.cache.lock(&unrecorded), |_| {}).unwrap();
        sweep(&fixture.cache, &fixture.database).unwrap();
        assert!(
            temporary.exists(),
            "the sweep took a live writer's temporary"
        );
        assert!(named.exists(), "the sweep took a name its writer holds");
        drop((holding, writing));
        // a writer that died left its directory with nothing holding its lock.
        let dead = fixture.cache.landing().join("dead");
        std::fs::create_dir(&dead).unwrap();
        std::fs::write(dead.join("snapshot"), "never finished").unwrap();
        sweep(&fixture.cache, &fixture.database).unwrap();
        assert!(
            !named.exists(),
            "the sweep left a name no row names once its writer let go"
        );
        assert!(!dead.exists(), "the sweep left what a dead writer left");
    }

    // a crash at each step of a landing, followed by the sweep a later owner makes, leaves every
    // row with its bytes and every stable name a row's: the record is written only after the
    // rename, and what's renamed before it is only ever the checked copy.
    #[test]
    fn a_crash_at_each_step_of_a_landing_leaves_no_record_without_its_bytes() {
        for stop in [Stop::Copied, Stop::Renamed] {
            let (fixture, cached) = fixture();
            land_until(
                &fixture.cache,
                &fixture.database,
                std::slice::from_ref(&cached.path),
                Some(stop),
            )
            .unwrap();
            consistent(&fixture);
            sweep(&fixture.cache, &fixture.database).unwrap();
            consistent(&fixture);
            assert_eq!(
                std::fs::read_dir(fixture.cache.landing()).unwrap().count(),
                0,
                "{stop:?} left a temporary name after the sweep"
            );
            assert!(
                row(&fixture, &cached.path).is_some_and(|row| row.front.is_some()),
                "{stop:?}: a landing that never recorded itself changed the row"
            );
            // the next owner lands it whole.
            assert!(matches!(
                land_one(&fixture, &cached.path).unwrap(),
                Landing::Landed { .. }
            ));
            consistent(&fixture);
        }
    }

    // two builds that make one output each hand over a copy of it; whichever row is last, the
    // owner lands one copy at one stable name, and the name both builds made for it is that
    // name, so nothing is left with two copies or two names.
    #[test]
    fn two_builds_racing_on_one_output_leave_one_copy_and_one_name() {
        let (fixture, first) = fixture();
        let second_front = fixture.front.parent().unwrap().join("second-out");
        std::fs::create_dir_all(&second_front).unwrap();
        std::fs::write(second_front.join("lib.rlib"), "!<arch>\n").unwrap();
        let second = record(&fixture.database, &second_front, "out");
        let named = std::thread::scope(|scope| {
            let one = scope.spawn(|| name(&fixture.cache, &first).unwrap());
            let two = scope.spawn(|| name(&fixture.cache, &second).unwrap());
            (one.join().unwrap(), two.join().unwrap())
        });
        assert_eq!(named.0, named.1);
        let landed = land_one(&fixture, &first.path).unwrap();
        assert_eq!(
            landed,
            Landing::Landed {
                front: second_front.clone(),
                synced: 2,
            }
        );
        assert_eq!(land_one(&fixture, &first.path).unwrap(), Landing::Nothing);
        let names: Vec<_> = std::fs::read_dir(fixture.cache.names())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [std::ffi::OsString::from(first.path.base_name())]);
        assert!(
            !std::fs::symlink_metadata(&named.0)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        consistent(&fixture);
    }

    // a reader leases only what it found a row of, in one file however often it reads, which
    // names every row it read while it lives; a lease whose holder is gone is removed rather than
    // kept.
    #[test]
    fn a_reader_s_one_lease_names_every_row_it_read_while_it_lives() {
        let (fixture, cached) = fixture();
        let other = record(&fixture.database, &fixture.front, "other");
        let reader = Leasing::new(fixture.cache.clone());
        let files = || std::fs::read_dir(fixture.cache.leases()).unwrap().count();
        reader.read(&fixture.database, &[path("none")]).unwrap();
        assert_eq!(files(), 0, "a read that found no row leased");
        reader
            .read(&fixture.database, std::slice::from_ref(&cached.path))
            .unwrap();
        reader
            .read(&fixture.database, &[other.path.clone(), path("none")])
            .unwrap();
        assert_eq!(files(), 1);
        let leased_now = leased(&fixture.cache).unwrap();
        assert_eq!(
            leased_now,
            HashSet::from([
                cached.path.base_name().to_owned(),
                other.path.base_name().to_owned()
            ])
        );
        drop(reader);
        assert!(leased(&fixture.cache).unwrap().is_empty());
    }
}
