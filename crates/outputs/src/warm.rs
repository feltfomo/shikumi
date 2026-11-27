//! eviction: the warm manifest, one rooted manifest per user naming every output some command hit
//! recently, so an output one worktree built stays alive for the others while it's in use. the
//! last-used times are in the state database; the daemon's collector, which knows nothing of
//! recent use, takes whatever expired and nothing else roots.
//!
//! a refresh expires old entries, checks the rest are still valid, and writes the next generation
//! of the manifest. what it costs, and why it belongs to an eviction pass rather than to every
//! build, is in docs/explanation/architecture.md, under Scale.

use std::collections::BTreeSet;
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
    /// action index rows dropped because the store no longer held their output.
    pub stale_actions: usize,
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
    /// the manifest's next generation. the action index's rows whose output the store no longer
    /// holds go too; the rest stay, unrooted, since only a hit makes an output warm. the store is
    /// asked only about paths whose home is the store: a path Shikumi's cache is home to stays,
    /// unrooted, and goes only when the cache evicts it.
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
        let (warm, actions, cache_homed) = self
            .database
            .read_blocking(|read| {
                let (warm, actions) = (read.warm_paths()?, read.action_entries()?);
                let paths: BTreeSet<StorePath> = warm
                    .iter()
                    .chain(actions.iter().map(|(_, output)| output))
                    .cloned()
                    .collect();
                let paths: Vec<StorePath> = paths.into_iter().collect();
                let cache_homed: BTreeSet<StorePath> = read
                    .homes(&paths)?
                    .into_iter()
                    .filter(|(_, home)| matches!(home, shikumi_state::Homed::Cache(_)))
                    .map(|(path, _)| path)
                    .collect();
                Ok((warm, actions, cache_homed))
            })
            .await?;
        let warm: Vec<StorePath> = warm
            .into_iter()
            .filter(|path| !cache_homed.contains(path))
            .collect();
        let actions: Vec<(StorePath, StorePath)> = actions
            .into_iter()
            .filter(|(_, output)| !cache_homed.contains(output))
            .collect();
        // one validity call answers for both. held, not just checked: a warm output no worktree
        // roots could otherwise be collected between this answer and the root naming it below.
        let asked: Vec<StorePath> = warm
            .iter()
            .chain(actions.iter().map(|(_, output)| output))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .cloned()
            .collect();
        let hold = T::Hold::default();
        let valid = store.hold(&hold, &asked).await?;
        let (live, gone): (Vec<StorePath>, Vec<StorePath>) =
            warm.into_iter().partition(|path| valid.contains(path));
        let stale: Vec<(StorePath, StorePath)> = actions
            .into_iter()
            .filter(|(_, output)| !valid.contains(output))
            .collect();
        // a build that re-adds a stale row's output and records it again before this write loses
        // that row: the index is a hint, and the cost is one more run of that unit.
        let (gone_count, stale_count) = (gone.len(), stale.len());
        if gone_count + stale_count > 0 {
            self.database
                .write_blocking(move |write| {
                    write.forget_warm(&gone)?;
                    write.forget_actions(&stale)
                })
                .await?;
        }
        let kept = live.len();
        let generation = self
            .generations
            .write(store, dir, live.into_iter().collect(), &hold)
            .await?;
        Ok(Refreshed {
            generation,
            kept,
            expired,
            gone: gone_count,
            stale_actions: stale_count,
        })
    }
}

#[cfg(test)]
mod tests {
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

    // an action whose output the store lost is a hint no build can use, so a refresh drops it,
    // and keeps one whose output is valid. neither output was hit, so the manifest roots neither.
    #[test]
    fn a_refresh_drops_the_actions_whose_output_is_gone() {
        let state = tempfile::tempdir().unwrap();
        let state = StateDir::new(state.path());
        let database = Database::open(&state.database()).unwrap();
        let warm = WarmManifest::new(database.clone(), &state, Duration::from_secs(10 * 60));
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let (valid, lost) = (output(&store, "valid"), output(&store, "lost"));
        let derivation = |name: &str| {
            StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}.drv"))
                .unwrap()
        };
        let (valid_drv, lost_drv) = (derivation("valid"), derivation("lost"));
        let entries = [
            (valid_drv.clone(), valid.clone()),
            (lost_drv.clone(), lost.clone()),
        ];
        database
            .write(move |write| write.record_actions(&entries))
            .unwrap();
        store.remove(&lost);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let refreshed = runtime
            .block_on(warm.refresh(&store, &dir, MINUTE))
            .unwrap();
        assert_eq!(refreshed.stale_actions, 1);
        let found = database
            .read(|read| read.actions(&[valid_drv.clone(), lost_drv.clone()]))
            .unwrap();
        assert_eq!(
            found,
            std::collections::HashMap::from([(valid_drv, valid.clone())])
        );
        store.collect_garbage();
        assert!(
            !store.holds(&valid),
            "the warm manifest rooted an output nothing hit"
        );
    }

    // an action whose output's home is Shikumi's cache isn't the store's to answer for: a refresh
    // asks the store nothing about it and keeps its row, which only the cache's eviction drops,
    // while a row whose store-homed output is gone still goes.
    #[test]
    fn a_cache_homed_row_survives_refresh() {
        let state = tempfile::tempdir().unwrap();
        let state = StateDir::new(state.path());
        let database = Database::open(&state.database()).unwrap();
        let warm = WarmManifest::new(database.clone(), &state, Duration::from_secs(10 * 60));
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let derivation = |name: &str| {
            StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}.drv"))
                .unwrap()
        };
        let (cached, lost) = (
            StorePath::from_base_name("1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-cached").unwrap(),
            StorePath::from_base_name("2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-lost").unwrap(),
        );
        let record = |path: &StorePath, home| shikumi_state::OutputRecord {
            path: path.clone(),
            facts: shikumi_state::Facts {
                provenance: shikumi_state::Provenance::Asserted,
                nar_hash: shikumi_derivation::Sha256::from_bytes([1; 32]),
                redistribution: shikumi_state::Redistribution::Allowed,
                family: None,
                home,
            },
        };
        let records = [
            record(&cached, shikumi_state::Home::Cache),
            record(&lost, shikumi_state::Home::Store),
        ];
        let entries = [
            (derivation("cached"), cached.clone()),
            (derivation("lost"), lost.clone()),
        ];
        database
            .write(move |write| {
                write.record_outputs(&records)?;
                write.record_actions(&entries)
            })
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let held = store.calls(shikumi_transport::Operation::Hold);
        let refreshed = runtime
            .block_on(warm.refresh(&store, &dir, MINUTE))
            .unwrap();
        assert_eq!(refreshed.stale_actions, 1, "the store-homed row stayed");
        let found = database
            .read(|read| read.actions(&[derivation("cached"), derivation("lost")]))
            .unwrap();
        assert_eq!(
            found,
            std::collections::HashMap::from([(derivation("cached"), cached.clone())]),
            "a cache-homed row was forgotten"
        );
        assert!(store.calls(shikumi_transport::Operation::Hold) > held);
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
