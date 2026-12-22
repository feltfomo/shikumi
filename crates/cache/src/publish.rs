//! publishing to the store what something asks it for, from the cache's copies.
//! docs/architecture/cache.md#publishing says who asks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use shikumi_derivation::{Ingestion, SourceAddress, StoreDir, StorePath};
use shikumi_parallel::batch::Graph;
use shikumi_parallel::rayon::prelude::*;
use shikumi_transport::SourceNar;

use crate::{Cache, CacheDir, CacheError, Cached, Leasing};

/// a path to publish, with where its bytes are.
#[derive(Debug)]
pub enum Publishing {
    /// in the cache, at the copy its row names. its address is worked out from its bytes.
    Copy(Cached),
    /// already addressed, its bytes ready to be read.
    Nar(SourceNar),
}

impl Publishing {
    pub fn path(&self) -> &StorePath {
        match self {
            Self::Copy(row) => &row.path,
            Self::Nar(source) => source.address.path(),
        }
    }

    pub fn references(&self) -> Vec<StorePath> {
        match self {
            Self::Copy(row) => row.references.clone(),
            Self::Nar(source) => source.address.references().iter().cloned().collect(),
        }
    }
}

/// what a publish came to.
#[derive(Debug, PartialEq, Eq)]
pub struct Published {
    pub added: Vec<StorePath>,
    /// what was wanted that neither the store nor the cache has.
    pub missing: Vec<StorePath>,
}

/// publishes in the store each of `wanted` the store lacks and Shikumi's cache holds, from its
/// copy. what it refers to that the cache holds goes too, in one add, every path after those it
/// refers to. `wanted` is what something asks the store for, such as a confirmation's inputs,
/// and it's held in `hold` first.
pub async fn publish<T: shikumi_transport::StoreTransport>(
    store: &T,
    (cache, dir): (&Cache, &StoreDir),
    hold: &T::Hold,
    wanted: Vec<StorePath>,
) -> Result<Published, CacheError> {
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
            let leasing = leasing.clone();
            let round = std::mem::take(&mut asked);
            move || leasing.read(&round).map(|found| (found, round))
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
    let publishing = rows.into_values().map(Publishing::Copy).collect();
    let sources = sources(publishing, &cache.dir, dir).await?;
    let added = sources
        .iter()
        .map(|source| source.address.path().clone())
        .collect();
    if !sources.is_empty() {
        store.add_sources(sources).await?;
    }
    drop(leasing);
    Ok(Published { added, missing })
}

/// `publishing` as what the store adds, each path after those among them it refers to. a copy is in
/// `cache`, and its NAR is dumped from its tree. a downloaded file is hashed for its address, so
/// it's the pool's work.
pub async fn sources(
    publishing: Vec<Publishing>,
    cache: &CacheDir,
    dir: &StoreDir,
) -> Result<Vec<SourceNar>, CacheError> {
    let (cache, dir) = (cache.clone(), dir.clone());
    shikumi_parallel::run(move || {
        refers_first(publishing)
            .into_par_iter()
            .map(|one| {
                let row = match one {
                    Publishing::Nar(source) => return Ok(source),
                    Publishing::Copy(row) => row,
                };
                let copy = row.copy(&cache);
                let address = address(&row, &copy, &dir)?;
                let nar = shikumi_transport::produced(move |mut out| {
                    shikumi_derivation::dump_into(&copy, &mut out)
                });
                Ok(SourceNar {
                    address,
                    nar_size: row.bytes,
                    nar,
                })
            })
            .collect()
    })
    .await
}

/// `items` with each path after those among them it refers to, and otherwise in path order, so the
/// order doesn't depend on the order they were asked for. it's a batch's one rule for that,
/// [`Graph`]'s. paths in a cycle, which can't be addressed, are left in path order, for the store
/// to refuse.
fn refers_first(mut items: Vec<Publishing>) -> Vec<Publishing> {
    items.sort_by(|one, other| one.path().cmp(other.path()));
    let index: HashMap<&StorePath, usize> = items
        .iter()
        .enumerate()
        .map(|(at, one)| (one.path(), at))
        .collect();
    let refers_to: Vec<Vec<usize>> = items
        .iter()
        .enumerate()
        .map(|(at, one)| {
            let references = one.references();
            let among = references.iter().filter_map(|path| index.get(path));
            among.copied().filter(|&below| below != at).collect()
        })
        .collect();
    let Ok(order) = Graph::new(&refers_to).order() else {
        return items;
    };
    let mut slots: Vec<Option<_>> = items.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|at| slots[at].take().expect("each path is ordered once"))
        .collect()
}

/// the address that gives `row`'s path. it's a source's, as every output's is, or for a download
/// the one its fetch declared, by the hash of the bytes at `copy`. a row whose path neither gives
/// isn't one to add.
fn address(row: &Cached, copy: &Path, dir: &StoreDir) -> Result<SourceAddress, CacheError> {
    let name = shikumi_derivation::StoreName::new(row.path.name()).map_err(CacheError::Name)?;
    let references = shikumi_derivation::References::new(row.references.iter().cloned().collect());
    let source = dir
        .source_address(&name, row.nar_hash, references)
        .map_err(CacheError::SelfReference)?;
    if *source.path() == row.path {
        return Ok(source);
    }
    if row.references.is_empty()
        && let Some(sha256) = Ingestion::Flat.hash(copy).map_err(CacheError::io(copy))?
    {
        let flat = dir.flat_address(&name, sha256, row.nar_hash);
        if *flat.path() == row.path {
            return Ok(flat);
        }
    }
    Err(CacheError::Unaddressed(row.path.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testing::planted::fixture;
    use crate::testing::{path, record};
    use shikumi_derivation::{FixedHash, Sha256};
    use shikumi_transport::{MemoryHold, MemoryStore};

    // a downloaded crate's path is its own bytes' hash's, and that's the path the units built from
    // it name, so it goes to the store under that one.
    #[test]
    fn a_downloaded_file_is_published_under_its_fetch_s_path() {
        let (fixture, _) = fixture();
        let (dir, bytes) = (StoreDir::default(), b"a crate");
        let hash = FixedHash {
            ingestion: Ingestion::Flat,
            sha256: Sha256::digest(bytes),
        };
        let fetched = dir.fixed_output_path("served-1.0.0.crate", &hash);
        let file = fixture.front.with_file_name("served");
        std::fs::write(&file, bytes).unwrap();
        crate::testing::record_at(&fixture.database, &file, &fetched);
        let (store, hold) = (MemoryStore::default(), MemoryHold::default());
        let cache = fixture.both();
        let publishing = publish(&store, (&cache, &dir), &hold, vec![fetched.clone()]);
        let published = shikumi_testing::runtime().block_on(publishing).unwrap();
        assert_eq!(published.added, std::slice::from_ref(&fetched));
        assert_eq!(published.missing, []);
        assert!(store.holds(&fetched), "it went to another path");
    }

    // a row whose bytes give another path than its own never reaches the store.
    #[test]
    fn a_row_its_bytes_don_t_address_is_refused() {
        let (fixture, cached) = fixture();
        let (store, hold) = (MemoryStore::default(), MemoryHold::default());
        let (cache, dir) = (fixture.both(), StoreDir::default());
        let publishing = publish(&store, (&cache, &dir), &hold, vec![cached.path.clone()]);
        let refused = shikumi_testing::runtime().block_on(publishing).unwrap_err();
        assert!(matches!(&refused, CacheError::Unaddressed(path) if *path == cached.path));
        assert!(store.is_empty());
    }

    // what a publish sends goes after what it refers to among the same publish, whatever order it
    // was asked in, since a store takes a path only once its references are there.
    #[test]
    fn a_publish_sends_each_path_after_what_it_refers_to() {
        let (a, b, c) = (path("a"), path("b"), path("c"));
        let (fixture, _) = fixture();
        let row = |path: &StorePath, refers_to: &[&StorePath]| {
            let mut row = record(&fixture.database, &fixture.front, "any");
            row.path = path.clone();
            row.references = refers_to.iter().map(|path| (*path).clone()).collect();
            Publishing::Copy(row)
        };
        let items = vec![row(&a, &[&b]), row(&c, &[]), row(&b, &[&c])];
        let order: Vec<StorePath> = refers_first(items)
            .iter()
            .map(|one| one.path().clone())
            .collect();
        assert_eq!(order, [c, b, a]);
    }
}
