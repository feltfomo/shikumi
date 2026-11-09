//! eviction: the warm manifest, one rooted manifest per user naming every output some command hit
//! recently, so an output one worktree built stays alive for the others while it's in use. the
//! last-used times are in the state database; the daemon's collector, which knows nothing of
//! recent use, takes whatever expired and nothing else roots.
//!
//! a hit is a few indexed writes. a refresh expires old entries, checks the rest are still valid,
//! and writes the next generation of the manifest, which re-adds only the parts of its tree whose
//! membership changed. it reads the whole warm set, so it's linear in it, and belongs to an
//! eviction pass rather than to every build.

use std::fmt;
use std::num::NonZeroUsize;
use std::time::Duration;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_state::{Database, StateDir, StateError};
use shikumi_transport::{StoreTransport, TransportError};

use crate::roots::{Generation, Generations};

#[derive(Debug)]
pub enum EvictionError {
    State(StateError),
    Transport(TransportError),
}

impl fmt::Display for EvictionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::State(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for EvictionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::State(error) => Some(error),
            Self::Transport(error) => Some(error),
        }
    }
}

impl From<StateError> for EvictionError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<TransportError> for EvictionError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

/// what a refresh did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refreshed {
    /// the generation now rooting the warm set.
    pub generation: Generation,
    /// outputs the manifest names.
    pub kept: usize,
    /// outputs dropped for going unused longer than the expiry.
    pub expired: usize,
    /// outputs dropped because the store no longer held them.
    pub gone: usize,
}

#[derive(Debug, Clone)]
pub struct WarmManifest {
    database: Database,
    generations: Generations,
    expiry: Duration,
}

impl WarmManifest {
    /// the warm manifest of the user whose state is in `state`, which drops an output once it has
    /// gone unused for `expiry`. it keeps one generation: the moment a refresh roots the new one,
    /// what only the old one held is collectable.
    pub fn new(database: Database, state: &StateDir, expiry: Duration) -> Self {
        Self {
            database,
            generations: Generations::new(state.warm_roots(), NonZeroUsize::MIN),
            expiry,
        }
    }

    /// records that `paths` were used at `now_ms`, in milliseconds since the Unix epoch.
    pub async fn hit(&self, paths: Vec<StorePath>, now_ms: i64) -> Result<(), StateError> {
        self.database
            .write_blocking(move |write| write.touch_warm(&paths, now_ms))
            .await
    }

    /// drops what expired by `now_ms` and what the store no longer holds, and roots the rest as
    /// the manifest's next generation.
    pub async fn refresh<T: StoreTransport>(
        &self,
        store: &T,
        dir: &StoreDir,
        now_ms: i64,
    ) -> Result<Refreshed, EvictionError> {
        let cutoff =
            now_ms.saturating_sub(i64::try_from(self.expiry.as_millis()).unwrap_or(i64::MAX));
        // the expiry commits on its own and the listing reads beside other commands' writes, so
        // a scan of a large warm set never holds the write lock their hits wait on. a hit landing
        // between the two is listed; one landing after the listing is rooted by the next refresh.
        let expired = self
            .database
            .write_blocking(move |write| write.expire_warm(cutoff))
            .await?;
        let warm = self
            .database
            .read_blocking(|read| read.warm_paths())
            .await?;
        // held, not just checked: a warm output no worktree roots could otherwise be collected
        // between this answer and the root naming it below.
        let (_hold, valid) = store.hold(&warm).await?;
        let gone: Vec<StorePath> = warm
            .into_iter()
            .filter(|path| !valid.contains(path))
            .collect();
        let gone_count = gone.len();
        if !gone.is_empty() {
            self.database
                .write_blocking(move |write| write.forget_warm(&gone))
                .await?;
        }
        let kept = valid.len();
        let generation = self.generations.write(store, dir, valid).await?;
        Ok(Refreshed {
            generation,
            kept,
            expired,
            gone: gone_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use shikumi_derivation::{NarNode, References, StoreName};
    use shikumi_transport::MemoryStore;

    use super::*;

    const MINUTE: i64 = 60_000;

    fn output(store: &MemoryStore, name: &str) -> StorePath {
        let nar = NarNode::regular(false, name.as_bytes().to_vec())
            .to_nar()
            .unwrap();
        let path = StoreDir::default()
            .source_address(
                &StoreName::new(name).unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap()
            .path()
            .clone();
        store.insert(path.clone(), BTreeSet::new(), nar.bytes);
        path
    }

    // the state changes eviction rests on, against a store that collects as a daemon does: a
    // hit keeps an output past the expiry of its first use, an expired one leaves the manifest
    // and goes at the next collection, and one the store lost leaves the warm set.
    #[test]
    fn a_hit_keeps_an_output_and_an_expired_one_becomes_collectable() {
        let state = tempfile::tempdir().unwrap();
        let state = StateDir::new(state.path());
        let database = Database::open(&state.database()).unwrap();
        let warm = WarmManifest::new(database, &state, Duration::from_secs(10 * 60));
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let (hit, expired, lost) = (
            output(&store, "hit"),
            output(&store, "expired"),
            output(&store, "lost"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            warm.hit(vec![hit.clone(), expired.clone(), lost.clone()], 0)
                .await
                .unwrap();
            let first = warm.refresh(&store, &dir, MINUTE).await.unwrap();
            assert_eq!((first.kept, first.expired, first.gone), (3, 0, 0));
            store.collect_garbage();
            assert!(store.holds(&hit) && store.holds(&expired) && store.holds(&lost));

            // twenty minutes on: the hit at fifteen keeps one; the other two were last used at
            // zero, and one of them has left the store some other way meanwhile.
            warm.hit(vec![hit.clone()], 15 * MINUTE).await.unwrap();
            store.remove(&lost);
            let second = warm.refresh(&store, &dir, 20 * MINUTE).await.unwrap();
            assert_eq!((second.kept, second.expired, second.gone), (1, 2, 0));
            store.collect_garbage();
            assert!(store.holds(&hit));
            assert!(!store.holds(&expired), "an expired output stayed rooted");

            // a path the warm set holds but the store lost is forgotten, not rooted.
            warm.hit(vec![lost.clone()], 20 * MINUTE).await.unwrap();
            let third = warm.refresh(&store, &dir, 21 * MINUTE).await.unwrap();
            assert_eq!((third.kept, third.expired, third.gone), (1, 0, 1));
        });
    }

    // a recently hit output no worktree roots, found valid by a refresh and collected by another
    // user's collection before the refresh roots it. the refresh has to keep what it found, or
    // fail without rooting a manifest that names a missing path.
    #[test]
    fn a_collection_between_a_refresh_s_check_and_its_root_takes_nothing_it_found() {
        let state = tempfile::tempdir().unwrap();
        let state = StateDir::new(state.path());
        let database = Database::open(&state.database()).unwrap();
        let warm = WarmManifest::new(database, &state, Duration::from_secs(10 * 60));
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let hit = output(&store, "hit");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(warm.hit(vec![hit.clone()], 0)).unwrap();
        store.collect_after_next_query();
        let refreshed = runtime.block_on(warm.refresh(&store, &dir, MINUTE));
        assert!(
            store.holds(&hit),
            "the collection took an output the refresh had found valid: {refreshed:?}"
        );
        assert_eq!(refreshed.unwrap().kept, 1);
    }
}
