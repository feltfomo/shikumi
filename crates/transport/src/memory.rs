//! a store held in memory, for testing what a crate does with a transport's answers without a
//! daemon. it keeps paths with their NARs and references and counts the NAR bytes it's sent. it
//! makes and registers roots as the worker protocol does. it collects garbage the way a daemon
//! does, so a test can check what a collection would keep. it's behind the `memory` feature,
//! which only tests turn on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shikumi_derivation::{
    ContentAddress, NarNode, References, Sha256, SourceAddress, StoreDerivation, StoreDir,
    StoreName, StorePath,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, OnceCell};

use crate::{
    Answer, BuildLog, BuildTarget, Checked, ClientOptions, Did, GcRoot, NarReader, PathInfo,
    SourceNar, StoreTransport, Told, TransportError, Trust,
};

#[derive(Debug, Default)]
pub struct MemoryStore {
    dir: StoreDir,
    paths: Mutex<BTreeMap<StorePath, (PathInfo, Vec<u8>)>>,
    /// the links registered as indirect roots, as a daemon keeps them in `gcroots/auto`.
    roots: Mutex<BTreeSet<PathBuf>>,
    received: AtomicU64,
    /// set by [`MemoryStore::collect_after_next_query`].
    collect_after_query: AtomicBool,
    /// what each live hold keeps, as a daemon keeps each connection's temporary roots.
    holds: Arc<Mutex<BTreeMap<u64, Vec<StorePath>>>>,
    next_hold: AtomicU64,
    hooks: Mutex<HashMap<Operation, Hook>>,
    /// the derivations added so far, which a build reads its outputs from.
    derivations: Mutex<BTreeMap<StorePath, StoreDerivation>>,
    /// set by [`MemoryStore::rebuilds_differently`].
    irreproducible: Mutex<BTreeSet<StorePath>>,
    /// how many builds of those derivations ran, which each build's bytes name.
    irreproducible_runs: AtomicU64,
    /// set by [`MemoryStore::says`]. none is a sandboxed build's word.
    word: Mutex<Option<Option<String>>>,
    /// set by [`MemoryStore::prints`].
    printing: Mutex<BTreeMap<StorePath, Vec<String>>>,
    /// set by [`MemoryStore::fails`].
    failing: Mutex<BTreeSet<StorePath>>,
    /// what each build was told, as a daemon would apply it.
    told: Mutex<BTreeSet<Option<Told>>>,
    /// set by [`MemoryStore::elsewhere`].
    elsewhere: AtomicBool,
    /// where every path it holds is on disk too, when it was made with one.
    disk: Option<Disk>,
    /// see [`MemoryStore::opens`].
    opens: std::sync::atomic::AtomicUsize,
    /// set by [`MemoryStore::stop_after`]: the calls left to run, and who's told of the first past
    /// them.
    stop: Mutex<Option<(usize, Arc<Notify>)>>,
    /// see [`MemoryStore::unreachable`].
    unreachable: AtomicBool,
    /// set by [`MemoryStore::bound_operations`]. it runs any number at once until then.
    operations: Mutex<Option<NonZeroUsize>>,
}

/// a store directory of a [`MemoryStore`]'s own, inside a temporary directory, removed with it.
#[derive(Debug)]
struct Disk {
    /// the store directory, `store` inside `_root`.
    dir: PathBuf,
    /// where it registers each indirect root as a daemon does, `auto` inside `_root`.
    auto: PathBuf,
    _root: tempfile::TempDir,
}

impl Drop for Disk {
    fn drop(&mut self) {
        // a store path's directories are read-only, as a daemon leaves them, and the temporary
        // directory's own removal can't empty them. it removes only what's left once this has gone.
        let _ = shikumi_tree::remove_tree(&self.dir);
    }
}

shikumi_closed::closed_set! {
    /// an operation a test can count, slow down or stop part way, so it can force the interleaving
    /// it checks rather than hope for it.
    pub enum Operation {
        AddDerivations,
        AddSources,
        Build,
        Hold,
        QueryValid,
        QueryPathInfo,
        AddRoots,
    }
}

#[derive(Debug, Default)]
struct Hook {
    calls: usize,
    delay: Option<Duration>,
    pause: Option<Pause>,
    unheard: Option<Unheard>,
}

/// the next add, as a daemon takes one whose client hangs up once every byte is sent. the call
/// never answers. its paths become valid only when [`MemoryStore::land`] is given it, as a daemon
/// registers them after the connection has gone.
#[derive(Debug, Clone, Default)]
pub struct Unheard {
    /// notified once the add has read every NAR it carries.
    pub entered: Arc<Notify>,
    read: Arc<Mutex<Vec<Read>>>,
}

/// a path an [`Unheard`] add read: its references and its NAR.
type Read = (StorePath, BTreeSet<StorePath>, Vec<u8>);

/// the next call of an operation, stopped before it does anything. `entered` is notified when it
/// gets there, and it goes on once `release` is.
#[derive(Debug, Clone, Default)]
pub struct Pause {
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// the flat hash of the file `nar` holds, if it's one that has one.
fn flat_hash(nar: &[u8]) -> std::io::Result<Option<Sha256>> {
    let directory = tempfile::tempdir()?;
    let at = directory.path().join("file");
    shikumi_derivation::restore(&mut &nar[..], &at)?;
    shikumi_derivation::Ingestion::Flat.hash(&at)
}

/// a [`MemoryStore`]'s hold: its paths stay roots until it's dropped.
#[derive(Debug, Default)]
pub struct MemoryHold {
    held: OnceCell<Held>,
    /// set when a call on the hold stopped part way through, as a worker hold's connection is
    /// then unreadable. every later call on it fails, so a caller that cuts one short shows.
    broken: std::sync::atomic::AtomicBool,
}

/// marks a hold broken unless the call it guards finishes.
struct Calling<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Calling<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug)]
struct Held {
    holds: Arc<Mutex<BTreeMap<u64, Vec<StorePath>>>>,
    id: u64,
}

impl Drop for Held {
    fn drop(&mut self) {
        self.holds
            .lock()
            .expect("the store's lock is never poisoned")
            .remove(&self.id);
    }
}

impl MemoryStore {
    /// a store that keeps every path it holds on disk too, in a store directory of its own, which
    /// [`MemoryStore::dir`] names. a test then reads or binds a valid path where production
    /// would. it registers its roots there as a daemon does, so [`StoreTransport::local_roots`]
    /// reads both. a path collected or removed is gone from memory and disk alike, and the
    /// directory goes with the store.
    pub fn on_disk() -> std::io::Result<Self> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("store");
        let auto = root.path().join("auto");
        std::fs::create_dir(&dir)?;
        std::fs::create_dir(&auto)?;
        let named = dir
            .to_str()
            .and_then(|dir| StoreDir::new(dir).ok())
            .ok_or_else(|| {
                std::io::Error::other(format!("{} can't be a store directory", dir.display()))
            })?;
        Ok(Self {
            dir: named,
            disk: Some(Disk {
                dir,
                auto,
                _root: root,
            }),
            ..Self::default()
        })
    }

    /// how many times [`StoreTransport::open`] was called, which a daemon's store answers by
    /// opening its connections.
    pub fn opens(&self) -> usize {
        self.opens.load(Ordering::Relaxed)
    }

    /// the path a daemon works out for `nar` from what `address` tells it the content is. none
    /// where the bytes aren't that content.
    fn addressed(
        &self,
        address: &SourceAddress,
        nar: &[u8],
    ) -> Result<Option<StorePath>, TransportError> {
        let Ok(name) = StoreName::new(address.path().name()) else {
            return Ok(None);
        };
        let nar_hash = Sha256::digest(nar);
        Ok(match address.content_address() {
            ContentAddress::Recursive(hash) if hash == nar_hash => self
                .dir
                .source_address(&name, hash, References::new(address.references().clone()))
                .ok()
                .map(|given| given.path().clone()),
            ContentAddress::Flat(hash) if address.references().is_empty() => {
                let given = flat_hash(nar).map_err(TransportError::io(Path::new("a flat file")))?;
                (given == Some(hash))
                    .then(|| self.dir.flat_address(&name, hash, nar_hash).path().clone())
            }
            _ => None,
        })
    }

    /// the daemon's registrations, read as a daemon's collection reads them, when the store is on
    /// disk.
    fn registrations(&self) -> Option<crate::LocalRoots> {
        self.disk
            .as_ref()
            .map(|disk| crate::LocalRoots::new(&disk.dir, &disk.auto))
    }

    /// the store directory its paths are named under.
    pub fn dir(&self) -> &StoreDir {
        &self.dir
    }

    /// inserts the tree at `host`, a path of another store such as the host's, under its own name
    /// in this one, with its bytes and no references, and returns its path here. a test gives its
    /// store a program whose closure is itself this way, such as a static busybox.
    pub fn insert_copy(&self, host: &Path) -> StorePath {
        let name = host
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_else(|| panic!("{} names no store path", host.display()));
        let path = self
            .dir
            .parse(&format!("{}/{name}", self.dir.as_str()))
            .unwrap_or_else(|error| panic!("{} isn't a store path: {error}", host.display()));
        let nar = shikumi_derivation::dump(host)
            .unwrap_or_else(|error| panic!("reading {}: {error}", host.display()));
        self.insert(path.clone(), BTreeSet::new(), nar);
        path
    }

    /// puts `path`'s bytes where its name says when the store is on disk, replacing what was
    /// there. it leaves them read-only, as a daemon's store leaves a path. the caller holds the
    /// paths' lock, so the disk changes with what's held.
    fn write(&self, path: &StorePath, nar: &[u8]) {
        let Some(disk) = &self.disk else {
            return;
        };
        let at = disk.dir.join(path.base_name());
        shikumi_tree::remove_tree(&at)
            .and_then(|()| shikumi_derivation::restore(&mut &nar[..], &at))
            .and_then(|()| match std::fs::symlink_metadata(&at) {
                Ok(metadata) if metadata.is_dir() => shikumi_tree::canonical_within(&at),
                Ok(_) => Ok(()),
                Err(error) => Err(error),
            })
            .and_then(|()| shikumi_tree::canonical(&at))
            .unwrap_or_else(|error| {
                panic!("a store on disk writes its path {}: {error}", at.display())
            });
    }

    /// removes `path` from disk, when the store is on disk.
    fn erase(&self, path: &StorePath) {
        if let Some(disk) = &self.disk {
            let at = disk.dir.join(path.base_name());
            shikumi_tree::remove_tree(&at).unwrap_or_else(|error| {
                panic!("a store on disk removes its path {}: {error}", at.display())
            });
        }
    }

    pub fn insert(&self, path: StorePath, references: BTreeSet<StorePath>, nar: Vec<u8>) {
        self.insert_built(path, references, None, nar);
    }

    /// inserts a path as a build registers it, naming the derivation that built it.
    pub fn insert_built(
        &self,
        path: StorePath,
        references: BTreeSet<StorePath>,
        deriver: Option<StorePath>,
        nar: Vec<u8>,
    ) {
        let info = PathInfo {
            path: path.clone(),
            nar_hash: Sha256::digest(&nar),
            nar_size: nar.len() as u64,
            references,
            deriver,
        };
        let mut paths = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned");
        self.write(&path, &nar);
        paths.insert(path, (info, nar));
    }

    /// replaces a path's bytes and leaves what the store recorded for it, as a file changed in a
    /// real store's directory would. a reader held to the recorded hash refuses them.
    pub fn tamper(&self, path: &StorePath, nar: Vec<u8>) {
        let mut paths = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned");
        if let Some((_, held)) = paths.get_mut(path) {
            self.write(path, &nar);
            *held = nar;
        }
    }

    /// drops a path as something other than a collection would, such as another user's.
    pub fn remove(&self, path: &StorePath) {
        let mut paths = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned");
        if paths.remove(path).is_some() {
            self.erase(path);
        }
    }

    /// makes the next validity query or hold collect garbage right after it answers, as another
    /// user's collection landing between a caller's check and its use of what it found valid would.
    pub fn collect_after_next_query(&self) {
        self.collect_after_query.store(true, Ordering::Relaxed);
    }

    /// how many holds are open, as a daemon counts the connections keeping temporary roots.
    pub fn open_holds(&self) -> usize {
        self.holds
            .lock()
            .expect("the store's lock is never poisoned")
            .len()
    }

    /// what an engine over a store held in memory tells its builds beside their cores. there's no
    /// Nix configuration to read, so these are Nix's defaults.
    pub const OPTIONS: ClientOptions = ClientOptions {
        keep_failed: false,
        keep_going: false,
        fallback: false,
        max_silent_time: 0,
        substitute: true,
    };

    /// makes the store answer as a daemon on another machine does, one reached over `ssh-ng`.
    pub fn elsewhere(&self) {
        self.elsewhere.store(true, Ordering::Relaxed);
    }

    /// what builds were told, each once.
    pub fn told(&self) -> BTreeSet<Option<Told>> {
        self.told
            .lock()
            .expect("the store's lock is never poisoned")
            .clone()
    }

    /// makes every build of `derivation` give other bytes, and a check of it find other bytes, as
    /// a daemon does for a build that writes the clock.
    pub fn rebuilds_differently(&self, derivation: &StorePath) {
        self.irreproducible
            .lock()
            .expect("the store's lock is never poisoned")
            .insert(derivation.clone());
    }

    /// makes every build here say `word` first where its derivation starts with the witness, as one
    /// under another sandbox would, or nothing for none. it starts as a daemon that sandboxes.
    pub fn says(&self, word: Option<&str>) {
        *self
            .word
            .lock()
            .expect("the store's lock is never poisoned") = Some(word.map(str::to_owned));
    }

    /// makes every build of `derivation` print its lines and fail, as a daemon says it: the end of
    /// the log quoted in its message, and again beside it.
    pub fn fails(&self, derivation: &StorePath) {
        self.failing
            .lock()
            .expect("the store's lock is never poisoned")
            .insert(derivation.clone());
    }

    /// makes every build of `derivation` print `lines`, a check of it included.
    pub fn prints(&self, derivation: &StorePath, lines: &[&str]) {
        self.printing
            .lock()
            .expect("the store's lock is never poisoned")
            .insert(
                derivation.clone(),
                lines.iter().map(|&line| line.to_owned()).collect(),
            );
    }

    fn log_of(&self, derivation: &StorePath) -> BuildLog {
        let mut log = BuildLog::default();
        let witnessed = self
            .derivations
            .lock()
            .expect("the store's lock is never poisoned")
            .get(derivation)
            .is_some_and(|drv| drv.builder().ends_with(shikumi_witness::PROGRAM));
        let word = self
            .word
            .lock()
            .expect("the store's lock is never poisoned")
            .clone()
            .unwrap_or_else(|| Some(shikumi_witness::line(&[], &[])));
        if let Some(word) = word.filter(|_| witnessed) {
            log.push(&word);
        }
        let printing = self
            .printing
            .lock()
            .expect("the store's lock is never poisoned");
        for line in printing.get(derivation).into_iter().flatten() {
            log.push(line);
        }
        log
    }

    /// the paths of every derivation added so far.
    pub fn derivation_paths(&self) -> BTreeSet<StorePath> {
        self.derivations
            .lock()
            .expect("the store's lock is never poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// how many times `operation` has been called.
    pub fn calls(&self, operation: Operation) -> usize {
        self.hooks().get(&operation).map_or(0, |hook| hook.calls)
    }

    /// makes every later call of `operation` wait `delay` before it answers.
    pub fn delay(&self, operation: Operation, delay: Duration) {
        self.hooks().entry(operation).or_default().delay = Some(delay);
    }

    /// says the store runs at most `operations` at once, as a daemon store's pool does, so a
    /// caller that takes part of them can be checked against the bound. nothing here makes an
    /// operation wait.
    pub fn bound_operations(&self, operations: NonZeroUsize) {
        *self
            .operations
            .lock()
            .expect("the store's lock is never poisoned") = Some(operations);
    }

    /// stops the next call of `operation` until the returned pause is released.
    pub fn pause(&self, operation: Operation) -> Pause {
        let pause = Pause::default();
        self.hooks().entry(operation).or_default().pause = Some(pause.clone());
        pause
    }

    /// makes the next add one its caller never hears from, as [`Unheard`] says.
    pub fn unheard_add(&self) -> Unheard {
        let unheard = Unheard::default();
        self.hooks()
            .entry(Operation::AddSources)
            .or_default()
            .unheard = Some(unheard.clone());
        unheard
    }

    /// registers what `unheard`'s add read, each path once what it refers to is valid, as a
    /// daemon would have registered it.
    pub fn land(&self, unheard: &Unheard) {
        let read = std::mem::take(
            &mut *unheard
                .read
                .lock()
                .expect("the store's lock is never poisoned"),
        );
        for (path, references, nar) in read {
            if let Some(missing) = references.iter().find(|reference| !self.holds(reference)) {
                panic!("{path} landed before {missing}, which it refers to");
            }
            self.insert(path, references, nar);
        }
    }

    fn hooks(&self) -> std::sync::MutexGuard<'_, HashMap<Operation, Hook>> {
        self.hooks
            .lock()
            .expect("the store's lock is never poisoned")
    }

    /// counts a call of `operation`, then waits as its hook says. it fails while the store is
    /// [`MemoryStore::unreachable`].
    async fn called(&self, operation: Operation) -> Result<(), TransportError> {
        if self.unreachable.load(Ordering::Relaxed) {
            return Err(TransportError::Io {
                path: "/the/daemon's/socket".into(),
                source: std::io::ErrorKind::ConnectionRefused.into(),
            });
        }
        let stopped = {
            let mut stop = self
                .stop
                .lock()
                .expect("the store's lock is never poisoned");
            match &mut *stop {
                Some((0, told)) => Some(told.clone()),
                Some((left, _)) => {
                    *left -= 1;
                    None
                }
                None => None,
            }
        };
        if let Some(told) = stopped {
            told.notify_one();
            return std::future::pending().await;
        }
        let (delay, pause) = {
            let mut hooks = self.hooks();
            let hook = hooks.entry(operation).or_default();
            hook.calls += 1;
            (hook.delay, hook.pause.take())
        };
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
        }
        Ok(())
    }

    /// NAR bytes received by every add so far.
    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub fn holds(&self, path: &StorePath) -> bool {
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .contains_key(path)
    }

    /// refuses `path` when the store lacks one of its `references`, as a daemon does. one added
    /// earlier in the same batch is there by the time it's reached.
    fn registers(
        &self,
        path: &StorePath,
        references: &BTreeSet<StorePath>,
    ) -> Result<(), TransportError> {
        match references.iter().find(|reference| !self.holds(reference)) {
            None => Ok(()),
            Some(missing) => Err(TransportError::Unsupported(format!(
                "'{}' refers to '{}', which isn't valid",
                self.dir.display(path),
                self.dir.display(missing)
            ))),
        }
    }

    /// the paths whose references include `path`.
    pub fn referrers(&self, path: &StorePath) -> BTreeSet<StorePath> {
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .iter()
            .filter(|(_, (info, _))| info.references.contains(path))
            .map(|(referrer, _)| referrer.clone())
            .collect()
    }

    /// runs the next `calls` operations and never answers one after them, telling what it returns
    /// of the first. a caller that then drops what it was doing has died right after the last of
    /// them.
    pub fn stop_after(&self, calls: usize) -> Arc<Notify> {
        let told = Arc::new(Notify::new());
        *self
            .stop
            .lock()
            .expect("the store's lock is never poisoned") = Some((calls, told.clone()));
        told
    }

    /// has every operation fail from here on, as on a daemon that isn't there, or none.
    pub fn unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::Relaxed);
    }

    /// every valid path.
    pub fn paths(&self) -> BTreeSet<StorePath> {
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .keys()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// the registered roots whose links still exist.
    pub fn roots(&self) -> BTreeSet<PathBuf> {
        self.roots
            .lock()
            .expect("the store's lock is never poisoned")
            .iter()
            .filter(|link| std::fs::symlink_metadata(link).is_ok())
            .cloned()
            .collect()
    }

    /// which of `paths` are valid, collecting right after if a test asked for that.
    fn valid(&self, paths: &[StorePath]) -> Result<BTreeSet<StorePath>, TransportError> {
        let valid = {
            let held = self
                .paths
                .lock()
                .expect("the store's lock is never poisoned");
            paths
                .iter()
                .filter(|path| held.contains_key(path))
                .cloned()
                .collect()
        };
        if self.collect_after_query.swap(false, Ordering::Relaxed) {
            self.collect_garbage();
        }
        Ok(valid)
    }

    /// collects garbage as a daemon does and returns what it deleted. each registered root whose
    /// link still names a valid path keeps that path's closure, and so does each hold. a root
    /// whose link is gone is dropped, as the daemon drops a dangling entry in `gcroots/auto`.
    /// everything else goes.
    pub fn collect_garbage(&self) -> BTreeSet<StorePath> {
        let mut roots = self
            .roots
            .lock()
            .expect("the store's lock is never poisoned");
        let mut paths = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned");
        let mut live = BTreeSet::new();
        let mut pending: Vec<StorePath> = self
            .holds
            .lock()
            .expect("the store's lock is never poisoned")
            .values()
            .flatten()
            .cloned()
            .collect();
        let local = self.registrations();
        roots.retain(|link| match std::fs::read_link(link) {
            Ok(target) => {
                if let Some(path) = target.to_str().and_then(|t| self.dir.parse(t).ok()) {
                    pending.push(path);
                }
                true
            }
            Err(_) => {
                if let Some(local) = &local {
                    let _ = std::fs::remove_file(local.registration(link));
                }
                false
            }
        });
        while let Some(path) = pending.pop() {
            if let Some((info, _)) = paths.get(&path)
                && live.insert(path)
            {
                pending.extend(info.references.iter().cloned());
            }
        }
        let dead: BTreeSet<StorePath> = paths
            .keys()
            .filter(|path| !live.contains(*path))
            .cloned()
            .collect();
        paths.retain(|path, _| live.contains(path));
        for path in &dead {
            self.erase(path);
        }
        dead
    }
}

impl StoreTransport for MemoryStore {
    type Hold = MemoryHold;

    async fn trust(&self) -> Result<Trust, TransportError> {
        Ok(Trust::Untrusted)
    }

    async fn open(&self) -> Result<(), TransportError> {
        self.opens.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn options(&self) -> Result<ClientOptions, TransportError> {
        Ok(Self::OPTIONS)
    }

    fn local(&self) -> bool {
        !self.elsewhere.load(Ordering::Relaxed)
    }

    fn operations(&self) -> Option<NonZeroUsize> {
        *self
            .operations
            .lock()
            .expect("the store's lock is never poisoned")
    }

    fn local_roots(&self) -> Option<crate::LocalRoots> {
        self.registrations()
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        self.called(Operation::AddDerivations).await?;
        let mut added = Vec::with_capacity(derivations.len());
        for drv in derivations {
            self.registers(drv.path(), &drv.references())?;
            // a `.drv` is a regular file holding its ATerm, and its NAR is that file's.
            let nar = NarNode::regular(false, drv.aterm().as_bytes().to_vec())
                .to_nar()
                .expect("a regular file serializes")
                .bytes;
            self.insert(drv.path().clone(), drv.references(), nar);
            self.derivations
                .lock()
                .expect("the store's lock is never poisoned")
                .insert(drv.path().clone(), (*drv).clone());
            added.push(drv.path().clone());
        }
        Ok(added)
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        self.called(Operation::AddSources).await?;
        let unheard = self
            .hooks()
            .entry(Operation::AddSources)
            .or_default()
            .unheard
            .take();
        if let Some(unheard) = unheard {
            for mut source in sources {
                let mut nar = Vec::new();
                source
                    .nar
                    .read_to_end(&mut nar)
                    .await
                    .map_err(|error| TransportError::Nar {
                        path: self.dir.display(source.address.path()),
                        source: error,
                    })?;
                unheard
                    .read
                    .lock()
                    .expect("the store's lock is never poisoned")
                    .push((
                        source.address.path().clone(),
                        source.address.references().clone(),
                        nar,
                    ));
            }
            unheard.entered.notify_one();
            return std::future::pending().await;
        }
        for mut source in sources {
            let mut nar = Vec::new();
            source
                .nar
                .read_to_end(&mut nar)
                .await
                .map_err(|error| TransportError::Nar {
                    path: self.dir.display(source.address.path()),
                    source: error,
                })?;
            self.received.fetch_add(nar.len() as u64, Ordering::Relaxed);
            if nar.len() as u64 != source.nar_size
                || &Sha256::digest(&nar) != source.address.nar_hash()
            {
                return Err(TransportError::Unsupported(format!(
                    "'{}' isn't the NAR its address was computed from",
                    self.dir.display(source.address.path())
                )));
            }
            if self.addressed(&source.address, &nar)?.as_ref() != Some(source.address.path()) {
                return Err(TransportError::Unsupported(format!(
                    "'{}' claims to be content-addressed but isn't",
                    self.dir.display(source.address.path())
                )));
            }
            self.registers(source.address.path(), source.address.references())?;
            self.insert(
                source.address.path().clone(),
                source.address.references().clone(),
                nar,
            );
        }
        Ok(())
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<Answer>, TransportError> {
        // a build registers each output it's asked for, with the derivation's path as its only
        // content, and its run's number where it's told to differ, so a test can drive one
        // derivation per unit without a sandbox.
        self.called(Operation::Build).await?;
        self.told
            .lock()
            .expect("the store's lock is never poisoned")
            .insert(told);
        let mut built = Vec::with_capacity(targets.len());
        for target in targets {
            // a daemon builds a derivation only while its `.drv` is valid, so one collected since
            // it was added can't be built, whatever this store still remembers of it.
            if !self.holds(&target.derivation) {
                return Err(TransportError::Unsupported(format!(
                    "cannot build missing derivation '{}'",
                    self.dir.display(&target.derivation)
                )));
            }
            let drv = self
                .derivations
                .lock()
                .expect("the store's lock is never poisoned")
                .get(&target.derivation)
                .cloned()
                .ok_or_else(|| {
                    TransportError::Unsupported(format!(
                        "'{}' wasn't added, so it can't be built",
                        self.dir.display(&target.derivation)
                    ))
                })?;
            if self
                .failing
                .lock()
                .expect("the store's lock is never poisoned")
                .contains(drv.path())
            {
                let log = self.log_of(drv.path());
                let quoted: String = log.text().lines().map(|l| format!("\n  > {l}")).collect();
                return Err(TransportError::Daemon {
                    endpoint: "a store in memory".to_owned(),
                    operation: "build",
                    message: format!("builder for '{}' failed;{quoted}", drv.path()),
                    log: log.text().lines().map(str::to_owned).collect(),
                    openings: log.first().map(str::to_owned).into_iter().collect(),
                });
            }
            let mut outputs = BTreeMap::new();
            let mut did = Did::Had;
            for name in &target.outputs {
                let path = drv.output(name.as_str()).cloned().ok_or_else(|| {
                    TransportError::Unsupported(format!(
                        "'{}' has no output '{}'",
                        self.dir.display(drv.path()),
                        name.as_str()
                    ))
                })?;
                if !self.holds(&path) {
                    did = Did::Built;
                    let mut bytes = drv.path().to_string().into_bytes();
                    if self
                        .irreproducible
                        .lock()
                        .expect("the store's lock is never poisoned")
                        .contains(drv.path())
                    {
                        let run = self.irreproducible_runs.fetch_add(1, Ordering::Relaxed);
                        bytes.extend(format!("\nrun {run}").into_bytes());
                    }
                    let nar = NarNode::regular(false, bytes)
                        .to_nar()
                        .expect("a regular file serializes")
                        .bytes;
                    self.insert_built(path.clone(), BTreeSet::new(), Some(drv.path().clone()), nar);
                }
                outputs.insert(name.clone(), path);
            }
            built.push(Answer {
                outputs,
                did,
                log: match did {
                    Did::Built => self.log_of(drv.path()),
                    Did::Substituted | Did::Had => BuildLog::default(),
                },
            });
        }
        Ok(built)
    }

    async fn check(&self, targets: &[BuildTarget]) -> Result<Vec<Checked>, TransportError> {
        self.called(Operation::Build).await?;
        let derivations = self
            .derivations
            .lock()
            .expect("the store's lock is never poisoned")
            .clone();
        let differ = self
            .irreproducible
            .lock()
            .expect("the store's lock is never poisoned")
            .clone();
        targets
            .iter()
            .map(|target| {
                // a daemon checks only outputs that are valid, since there's nothing to compare
                // with otherwise.
                let valid = derivations.get(&target.derivation).is_some_and(|drv| {
                    target.outputs.iter().all(|name| {
                        drv.output(name.as_str())
                            .is_some_and(|path| self.holds(path))
                    })
                });
                if !valid {
                    return Err(TransportError::Unsupported(format!(
                        "some outputs of '{}' are not valid, so checking is not possible",
                        self.dir.display(&target.derivation)
                    )));
                }
                Ok(Checked {
                    same: !differ.contains(&target.derivation),
                    log: self.log_of(&target.derivation),
                })
            })
            .collect()
    }

    async fn hold(
        &self,
        hold: &MemoryHold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        if hold.broken.load(Ordering::Relaxed) {
            return Err(TransportError::Unsupported(
                "a hold stopped part way through an earlier call can't be used again".to_owned(),
            ));
        }
        let calling = Calling(&hold.broken);
        self.called(Operation::Hold).await?;
        std::mem::forget(calling);
        let held = hold
            .held
            .get_or_init(|| async {
                let id = self.next_hold.fetch_add(1, Ordering::Relaxed);
                self.holds
                    .lock()
                    .expect("the store's lock is never poisoned")
                    .insert(id, Vec::new());
                Held {
                    holds: self.holds.clone(),
                    id,
                }
            })
            .await;
        self.holds
            .lock()
            .expect("the store's lock is never poisoned")
            .entry(held.id)
            .or_default()
            .extend_from_slice(paths);
        self.valid(paths)
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        self.called(Operation::QueryValid).await?;
        self.valid(paths)
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        self.called(Operation::QueryPathInfo).await?;
        let held = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned");
        paths
            .iter()
            .map(|path| {
                held.get(path).map(|(info, _)| info.clone()).ok_or_else(|| {
                    TransportError::Unsupported(format!("'{}' isn't valid", self.dir.display(path)))
                })
            })
            .collect()
    }

    fn read_nar(&self, info: &PathInfo) -> NarReader {
        let nar = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned")
            .get(&info.path)
            .map(|(_, nar)| nar.clone())
            .unwrap_or_default();
        // held to the recorded size and hash as every transport's reader is, so a test sees the
        // same failures a daemon's would give.
        Box::new(crate::nar::Verified::new(
            std::io::Cursor::new(nar),
            self.dir.display(&info.path),
            info,
        ))
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        self.called(Operation::AddRoots).await?;
        let links = crate::links::make_links(
            roots
                .iter()
                .map(|root| (root.link.clone(), self.dir.display(&root.path)))
                .collect(),
        )
        .await?;
        if let Some(local) = self.registrations() {
            for link in &links {
                let registration = local.registration(link);
                let _ = std::fs::remove_file(&registration);
                std::os::unix::fs::symlink(link, &registration)
                    .map_err(TransportError::io(&registration))?;
            }
        }
        self.roots
            .lock()
            .expect("the store's lock is never poisoned")
            .extend(links);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// every entry below `root`, by its path from there, with its type, mode and mtime, a link's
    /// own included.
    fn listing(root: &Path) -> Vec<(PathBuf, u32, i64)> {
        let mut found = Vec::new();
        let mut walking = vec![root.to_owned()];
        while let Some(at) = walking.pop() {
            let metadata = std::fs::symlink_metadata(&at).unwrap();
            found.push((
                at.strip_prefix(root).unwrap().to_owned(),
                metadata.mode(),
                metadata.mtime(),
            ));
            if metadata.is_dir() {
                walking.extend(std::fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()));
            }
        }
        found.sort();
        found
    }

    // a path a store on disk holds is laid out as the daemon's store lays out the same NAR, with
    // its modes and times, since a test binds it where production binds the daemon's. a path
    // collected or removed goes from the disk with it, and the directory goes with the store.
    #[test]
    fn a_store_on_disk_holds_each_path_as_a_daemon_s_store_does() {
        let host = shikumi_testing::busybox_package();
        let store = MemoryStore::on_disk().unwrap();
        let dir = store.dir().clone();
        let path = store.insert_copy(&host);
        let on_disk = PathBuf::from(dir.display(&path));
        assert_eq!(listing(&on_disk), listing(&host));
        let other = dir
            .parse(&format!(
                "{}/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-other",
                dir.as_str()
            ))
            .unwrap();
        let file = NarNode::regular(false, b"x".to_vec())
            .to_nar()
            .unwrap()
            .bytes;
        store.insert(other.clone(), BTreeSet::new(), file);
        assert!(Path::new(&dir.display(&other)).exists());
        store.remove(&other);
        assert!(
            !Path::new(&dir.display(&other)).exists(),
            "a removed path stayed"
        );
        let collected = store.collect_garbage();
        assert!(collected.contains(&path));
        assert!(!on_disk.exists(), "a collected path stayed on disk");
        store.insert(
            other,
            BTreeSet::new(),
            shikumi_derivation::dump(&host).unwrap(),
        );
        let root = PathBuf::from(dir.as_str());
        drop(store);
        assert!(!root.exists(), "the store's directory outlived it");
    }
}
