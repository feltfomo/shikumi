//! a store held in memory, for testing what a crate does with a transport's answers without a
//! daemon. it keeps paths with their NARs and references, counts the NAR bytes it's sent, makes
//! and registers roots as the worker protocol does, and collects garbage the way a daemon does, so
//! a test can check what a collection would keep. it's behind the `memory` feature, which only
//! tests turn on.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use shikumi_derivation::{OutputName, Sha256, StoreDerivation, StoreDir, StorePath};
use tokio::io::AsyncReadExt;

use crate::{
    BuildTarget, GcRoot, Hold, NarReader, PathInfo, SourceNar, StoreTransport, TransportError,
    Trust,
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
}

/// a memory store's hold: its paths stay roots until it's dropped.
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

    /// drops a path as something other than a collection would, such as another user's.
    pub fn remove(&self, path: &StorePath) {
        self.paths
            .lock()
            .expect("the store's lock is never poisoned")
            .remove(path);
    }

    /// makes the next validity query or hold collect garbage right after it answers, as another user's
    /// collection landing between a caller's check and its use of what it found valid would..
    pub fn collect_after_next_query(&self) {
        self.collect_after_query.store(true, Ordering::Relaxed);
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
    async fn trust(&self) -> Result<Trust, TransportError> {
        Ok(Trust::Untrusted)
    }

    async fn add_derivations(
        &self,
        _derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        Err(TransportError::Unsupported(
            "the in-memory store doesn't add derivations".to_owned(),
        ))
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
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
        _targets: &[BuildTarget],
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        Err(TransportError::Unsupported(
            "the in-memory store doesn't build".to_owned(),
        ))
    }

    async fn hold(
        &self,
        paths: &[StorePath],
    ) -> Result<(Hold, BTreeSet<StorePath>), TransportError> {
        let id = self.next_hold.fetch_add(1, Ordering::Relaxed);
        self.holds
            .lock()
            .expect("the store's lock is never poisoned")
            .insert(id, paths.to_vec());
        let held = Held {
            holds: self.holds.clone(),
            id,
        };
        let valid = self.query_valid(paths).await?;
        Ok((Hold::new(held), valid))
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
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

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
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
        Box::new(std::io::Cursor::new(nar))
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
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
