//! a store held in memory, for testing what a crate does with a transport's answers without a
//! daemon. it keeps paths with their NARs and references, counts the NAR bytes it's sent, makes
//! and registers roots as the worker protocol does, and collects garbage the way a daemon does, so
//! a test can check what a collection would keep. it builds a derivation it was given by
//! registering each output it's asked for, with the derivation's path as its only content, so a
//! test can drive one derivation per unit without a sandbox. it's behind the `memory` feature,
//! which only tests turn on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use shikumi_derivation::{NarNode, OutputName, Sha256, StoreDerivation, StoreDir, StorePath};
use tokio::io::AsyncReadExt;
use tokio::sync::{Notify, OnceCell};

use crate::{
    BuildTarget, ClientOptions, GcRoot, NarReader, PathInfo, SourceNar, StoreTransport, Told,
    TransportError, Trust,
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
    /// what each build was told, as a daemon would apply it.
    told: Mutex<BTreeSet<Option<Told>>>,
    /// set by [`MemoryStore::elsewhere`].
    elsewhere: AtomicBool,
}

/// an operation a test can count, slow down or stop part way, so it can force the interleaving it
/// checks rather than hope for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Operation {
    AddDerivations,
    AddSources,
    Build,
    Hold,
    QueryValid,
    QueryPathInfo,
    AddRoots,
}

#[derive(Debug, Default)]
struct Hook {
    calls: usize,
    delay: Option<Duration>,
    pause: Option<Pause>,
}

/// the next call of an operation, stopped before it does anything: `entered` is notified when it
/// gets there, and it goes on once `release` is.
#[derive(Debug, Clone, Default)]
pub struct Pause {
    pub entered: Arc<Notify>,
    pub release: Arc<Notify>,
}

/// a [`MemoryStore`]'s hold: its paths stay roots until it's dropped.
#[derive(Debug, Default)]
pub struct MemoryHold {
    held: OnceCell<Held>,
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
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .insert(path, (info, nar));
    }

    /// replaces a path's bytes and leaves what the store recorded for it, as a file changed in a
    /// real store's directory would: a reader held to the recorded hash refuses them.
    pub fn tamper(&self, path: &StorePath, nar: Vec<u8>) {
        if let Some((_, held)) = self
            .paths
            .lock()
            .expect("the store's lock is never poisoned")
            .get_mut(path)
        {
            *held = nar;
        }
    }

    /// drops a path as something other than a collection would, such as another user's.
    pub fn remove(&self, path: &StorePath) {
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .remove(path);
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

    /// what an engine over a store held in memory tells its builds beside their cores: there's no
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

    /// stops the next call of `operation` until the returned pause is released.
    pub fn pause(&self, operation: Operation) -> Pause {
        let pause = Pause::default();
        self.hooks().entry(operation).or_default().pause = Some(pause.clone());
        pause
    }

    fn hooks(&self) -> std::sync::MutexGuard<'_, HashMap<Operation, Hook>> {
        self.hooks
            .lock()
            .expect("the store's lock is never poisoned")
    }

    /// counts a call of `operation`, then waits as its hook says.
    async fn called(&self, operation: Operation) {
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

    /// how many paths the store holds.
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
    /// link still names a valid path keeps that path's closure; a root whose link is gone is
    /// dropped, as the daemon drops a dangling entry in `gcroots/auto`; everything else goes.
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
        roots.retain(|link| match std::fs::read_link(link) {
            Ok(target) => {
                if let Some(path) = target.to_str().and_then(|t| self.dir.parse(t).ok()) {
                    pending.push(path);
                }
                true
            }
            Err(_) => false,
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
        dead
    }
}

impl StoreTransport for MemoryStore {
    type Hold = MemoryHold;

    async fn trust(&self) -> Result<Trust, TransportError> {
        Ok(Trust::Untrusted)
    }

    fn local(&self) -> bool {
        !self.elsewhere.load(Ordering::Relaxed)
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        self.called(Operation::AddDerivations).await;
        let mut added = Vec::with_capacity(derivations.len());
        for drv in derivations {
            self.insert(
                drv.path().clone(),
                drv.references(),
                drv.aterm().as_bytes().to_vec(),
            );
            self.derivations
                .lock()
                .expect("the store's lock is never poisoned")
                .insert(drv.path().clone(), (*drv).clone());
            added.push(drv.path().clone());
        }
        Ok(added)
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        self.called(Operation::AddSources).await;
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
            // a daemon registers a path only when its references are valid, earlier in the batch
            // included, which this batch's are by the time they're reached.
            if let Some(missing) = source
                .address
                .references()
                .iter()
                .find(|reference| !self.holds(reference))
            {
                return Err(TransportError::Unsupported(format!(
                    "'{}' refers to '{}', which isn't valid",
                    self.dir.display(source.address.path()),
                    self.dir.display(missing)
                )));
            }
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
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        self.called(Operation::Build).await;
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
            let mut outputs = BTreeMap::new();
            for name in &target.outputs {
                let path = drv.output(name.as_str()).cloned().ok_or_else(|| {
                    TransportError::Unsupported(format!(
                        "'{}' has no output '{}'",
                        self.dir.display(drv.path()),
                        name.as_str()
                    ))
                })?;
                if !self.holds(&path) {
                    let nar = NarNode::regular(false, drv.path().to_string().into_bytes())
                        .to_nar()
                        .expect("a regular file serializes")
                        .bytes;
                    self.insert_built(path.clone(), BTreeSet::new(), Some(drv.path().clone()), nar);
                }
                outputs.insert(name.clone(), path);
            }
            built.push(outputs);
        }
        Ok(built)
    }

    async fn hold(
        &self,
        hold: &MemoryHold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        self.called(Operation::Hold).await;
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
        self.called(Operation::QueryValid).await;
        self.valid(paths)
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        self.called(Operation::QueryPathInfo).await;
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
        self.called(Operation::AddRoots).await;
        let links = crate::links::make_links(
            roots
                .iter()
                .map(|root| (root.link.clone(), self.dir.display(&root.path)))
                .collect(),
        )
        .await?;
        self.roots
            .lock()
            .expect("the store's lock is never poisoned")
            .extend(links);
        Ok(())
    }
}
