//! publishing to the store what something asks it for, from the cache's copies.
//! docs/architecture/cache.md#publishing says who asks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use shikumi_derivation::StorePath;
use shikumi_parallel::batch::Graph;

use crate::{Cache, CacheDir, CacheError, Cached, Leasing};

/// publishes in the store each of `wanted` the store lacks and Shikumi's cache holds, from its
/// copy. what it refers to that the cache holds goes too, in one add, every path after those it
/// refers to. `wanted` is what something asks the store for, such as a confirmation's inputs,
/// and it's held in `hold` first. returns what it added, and what of `wanted` neither the store
/// nor the cache has.
pub async fn publish<T: shikumi_transport::StoreTransport>(
    store: &T,
    (cache, dir): (&Cache, &shikumi_derivation::StoreDir),
    hold: &T::Hold,
    wanted: Vec<StorePath>,
) -> Result<(Vec<StorePath>, Vec<StorePath>), CacheError> {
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
    let ordered = refers_first(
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
        sources.push(source_nar(&row, &cache.dir, dir)?);
        added.push(path);
    }
    if !sources.is_empty() {
        store.add_sources(sources).await?;
    }
    drop(leasing);
    Ok((added, missing))
}

/// `items` with each path after those among them it refers to, and otherwise in path order, so the
/// order doesn't depend on the order they were asked for. it's a batch's one rule for that,
/// [`Graph`]'s. paths in a cycle, which can't be addressed, are left in path order, for the store
/// to refuse.
pub fn refers_first<T>(
    mut items: Vec<(StorePath, BTreeSet<StorePath>, T)>,
) -> Vec<(StorePath, BTreeSet<StorePath>, T)> {
    items.sort_by(|one, other| one.0.cmp(&other.0));
    let index: HashMap<&StorePath, usize> = items
        .iter()
        .enumerate()
        .map(|(at, (path, ..))| (path, at))
        .collect();
    let refers_to: Vec<Vec<usize>> = items
        .iter()
        .enumerate()
        .map(|(at, (_, references, _))| {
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

/// `row`'s copy in `cache` as what the store adds: the address it's cached under, and its NAR,
/// dumped from the output's tree.
pub fn source_nar(
    row: &Cached,
    cache: &CacheDir,
    dir: &shikumi_derivation::StoreDir,
) -> Result<shikumi_transport::SourceNar, CacheError> {
    let name = shikumi_derivation::StoreName::new(row.path.name()).map_err(CacheError::Name)?;
    let address = dir
        .source_address(
            &name,
            row.nar_hash,
            shikumi_derivation::References::new(row.references.iter().cloned().collect()),
        )
        .map_err(CacheError::SelfReference)?;
    let copy = row.copy(cache);
    let nar =
        shikumi_transport::produced(move |mut out| shikumi_derivation::dump_into(&copy, &mut out));
    Ok(shikumi_transport::SourceNar {
        address,
        nar_size: row.bytes,
        nar,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::testing::path;

    // what a publish sends goes after what it refers to among the same publish, whatever order it
    // was asked in, since a store takes a path only once its references are there.
    #[test]
    fn a_publish_sends_each_path_after_what_it_refers_to() {
        let (a, b, c) = (path("a"), path("b"), path("c"));
        let items = vec![
            (a.clone(), BTreeSet::from([b.clone()]), ()),
            (c.clone(), BTreeSet::new(), ()),
            (b.clone(), BTreeSet::from([c.clone()]), ()),
        ];
        let order: Vec<StorePath> = refers_first(items)
            .into_iter()
            .map(|(path, ..)| path)
            .collect();
        assert_eq!(order, [c, b, a]);
    }
}
