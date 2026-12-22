//! the rows a build's hand-over records, over the ones earlier builds left for the same paths.

use std::collections::{BTreeMap, HashMap};

use shikumi_derivation::StorePath;
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::Database;

use crate::index::{CacheRead, CacheWrite};
use crate::{CacheDir, CacheError, Cached};

/// the rows already recorded for `rows`' paths with the same hash whose copies hold their stats,
/// read and statted before the hand-over's write, so its transaction never walks a tree.
pub fn holding_earlier(
    cache: &CacheDir,
    database: &Database,
    rows: &[Cached],
) -> Result<HashMap<StorePath, Cached>, CacheError> {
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
pub fn record_over(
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

#[cfg(test)]
mod tests {
    use super::*;

    use crate::CopyStats;
    use crate::testing::planted::{Fixture, fixture, land_one, row};
    use crate::testing::record;

    // a second build that makes an output whose copy the cache holds whole keeps the row its
    // readers found, and its own copy is the one no row names. a row that changed since its copy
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
}
