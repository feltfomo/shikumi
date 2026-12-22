//! a build's hand-over of what it made to the cache: its directories into the front tier, and the
//! rows that name their copies, over the ones earlier builds left for the same paths.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use shikumi_derivation::StorePath;
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{StateError, Write, WriteTimes};

use crate::index::{CacheRead, CacheWrite};
use crate::lease::lease_dirs;
use crate::{Cache, CacheError, Cached};

/// one build's hand-over. its steps go in one order, which [`HandOver::run`] alone holds:
///
/// 1. the directories are leased, so the cache's sweep leaves them;
/// 2. they're moved into the front tier;
/// 3. the rows earlier builds left are checked, outside the write, which holds the user's database;
/// 4. the rows and everything recorded with them are committed at once, so no row names a copy that
///    isn't there;
/// 5. the lease goes, since the rows now keep the directories.
#[derive(Debug)]
pub struct HandOver {
    pub cache: Cache,
    /// where the build's directories will be in the front tier.
    pub dirs: Vec<PathBuf>,
    /// a row for each output, naming its copy there.
    pub rows: Vec<Cached>,
}

impl HandOver {
    /// hands the build's directories over: `moving` moves them, and `records` writes in the same
    /// transaction what goes with the rows. it returns the row each path has now, an earlier
    /// build's where its copy still holds, and when the commit's parts ran.
    pub async fn run<E: From<CacheError> + Send + 'static>(
        self,
        moving: impl FnOnce() -> Result<(), E> + Send + 'static,
        records: impl FnOnce(&Write<'_>) -> Result<(), StateError> + Send + 'static,
    ) -> Result<(BTreeMap<StorePath, Cached>, WriteTimes), E> {
        let Self { cache, dirs, rows } = self;
        let database = cache.database.clone();
        let (lease, holding, rows) = shikumi_parallel::blocking(move || {
            let lease = lease_dirs(&cache.dir, &dirs)
                .map_err(CacheError::io(&cache.dir.leases()))
                .map_err(E::from)?;
            moving()?;
            let holding = holding_earlier(&cache, &rows)?;
            Ok::<_, E>((lease, holding, rows))
        })
        .await?;
        let handed = database
            .write_blocking_timed(move |write| {
                records(write)?;
                record_over(write, rows, &holding)
            })
            .await
            .map_err(|error| E::from(CacheError::State(error)))?;
        drop(lease);
        Ok(handed)
    }
}

/// the rows already recorded for `rows`' paths with the same hash whose copies hold, read and
/// checked before the hand-over's write, so its transaction never walks a tree.
fn holding_earlier(
    Cache {
        dir: cache,
        database,
    }: &Cache,
    rows: &[Cached],
) -> Result<HashMap<StorePath, Cached>, CacheError> {
    let hashes: HashMap<&StorePath, shikumi_derivation::Sha256> =
        rows.iter().map(|row| (&row.path, row.nar_hash)).collect();
    let earlier = database.read(|read| read.cached(rows.iter().map(|row| &row.path)))?;
    Ok(earlier
        .into_par_iter()
        .filter(|(path, earlier)| {
            hashes.get(path) == Some(&earlier.nar_hash) && earlier.holds(cache)
        })
        .collect())
}

/// records `rows` in `write`'s transaction, apart from each whose path's row is still the one
/// `holding` found holding, which stays: the copy its readers have stays where they found it,
/// and the later copy, which no row names, goes with the cache's sweep. returns the row each
/// path has now.
fn record_over(
    write: &Write<'_>,
    rows: Vec<Cached>,
    holding: &HashMap<StorePath, Cached>,
) -> Result<BTreeMap<StorePath, Cached>, StateError> {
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
            let holding = holding_earlier(&fixture.both(), &rows).unwrap();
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
        // the landing moved the first copy, so there's another to change.
        std::fs::create_dir_all(&fixture.front).unwrap();
        std::fs::write(fixture.front.join("lib.rlib"), "!<arch>\n").unwrap();
        record(&fixture.database, &fixture.front, "out");
        std::fs::write(fixture.front.join("lib.rlib"), "changed\n").unwrap();
        let now = over(&fixture, false);
        assert_eq!(now[&first.path], second, "a changed copy's row stayed");
        assert_eq!(row(&fixture, &first.path).unwrap(), second);
    }
}
