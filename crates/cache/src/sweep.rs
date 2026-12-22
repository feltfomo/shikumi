//! the sweep of what no row needs, from the cache's own directories and from the front tier.
//! docs/architecture/cache.md#the-sweep says how it passes over live writers.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use shikumi_derivation::StorePath;
use shikumi_state::lock;
use shikumi_tree::remove_tree;

use crate::index::{CacheRead, links_to, moved};
use crate::lease::leased;
use crate::{Cache, CacheError};

/// removes what no row needs from the cache's own directories. that's what a writer that's gone
/// left in the landing directory, and every stable name no row names, whether a crash left it
/// before its record or eviction let its row go. writers, another worktree's owner among them,
/// may be at work while it runs. docs/architecture/cache.md#the-sweep says how it passes over
/// them.
pub(crate) fn sweep(
    Cache {
        dir: cache,
        database,
    }: &Cache,
) -> Result<(), CacheError> {
    let listed = |dir: &Path| shikumi_state::listed(dir).map_err(CacheError::io(dir));
    cache.make().map_err(CacheError::io(cache.root()))?;
    {
        let _whole = lock::take(&cache.landing_lock(), |_| {})
            .map_err(CacheError::io(&cache.landing_lock()))?;
        for at in listed(&cache.landing())? {
            if at.is_dir() {
                let dir = File::open(&at).map_err(CacheError::io(&at))?;
                match dir.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => continue,
                    Err(std::fs::TryLockError::Error(error)) => {
                        return Err(CacheError::io(&at)(error));
                    }
                }
            }
            remove_tree(&at).map_err(CacheError::io(&at))?;
        }
    }
    let names = listed(&cache.names())?;
    let read = |paths: &[StorePath]| -> Result<HashMap<StorePath, Option<PathBuf>>, CacheError> {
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
            remove_tree(&at).map_err(CacheError::io(&at))?;
            continue;
        };
        if needed(&at, copies.get(&path)) {
            continue;
        }
        // a writer puts a name and records it under the path's lock, so one held now may be
        // mid-way. one that's free is read again under it.
        let Some(_locked) =
            lock::try_take(&cache.lock(&path)).map_err(CacheError::io(&cache.lock(&path)))?
        else {
            continue;
        };
        if needed(&at, read(std::slice::from_ref(&path))?.get(&path)) {
            continue;
        }
        remove_tree(&at).map_err(CacheError::io(&at))?;
    }
    leased(cache).map_err(CacheError::io(&cache.leases()))?;
    Ok(())
}

/// whether the stable name at `at` is one its row, `front` as read, needs. a landed row's copy is
/// its stable name, and a row in the front tier has the link to its copy there, or the copy itself
/// where a landing moved it and never recorded it.
fn needed(at: &Path, front: Option<&Option<PathBuf>>) -> bool {
    match front {
        Some(None) => true,
        Some(Some(front)) => links_to(at, front) || moved(front, at),
        None => false,
    }
}

/// each build's directory in the front tiers at `handed` that holds no copy a row names and that
/// no build is handing over, which the owner removes. docs/architecture/cache.md#the-sweep says
/// why it lists the directories, then reads the leases, then the rows.
pub(crate) fn unnamed_builds(
    cache: &Cache,
    handed: &[PathBuf],
) -> Result<Vec<PathBuf>, CacheError> {
    unnamed_builds_after(cache, handed, || {})
}

/// [`unnamed_builds`], with `between` run after the leases are read and before the rows are.
fn unnamed_builds_after(
    Cache {
        dir: cache,
        database,
    }: &Cache,
    handed: &[PathBuf],
    between: impl FnOnce(),
) -> Result<Vec<PathBuf>, CacheError> {
    let mut builds = Vec::new();
    for dir in handed {
        builds.extend(shikumi_state::listed(dir).map_err(CacheError::io(dir))?);
    }
    let leased = leased(cache).map_err(CacheError::io(&cache.leases()))?;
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
    builds
        .retain(|build| !leased.holds(build.to_string_lossy().as_ref()) && !named.contains(build));
    Ok(builds)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::landing::Writing;
    use crate::lease::lease_dirs;
    use crate::testing::planted::fixture;
    use crate::testing::{path, record};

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
        let unnamed = unnamed_builds_after(&fixture.both(), std::slice::from_ref(&handed), || {
            record(&fixture.database, &build.join("0"), "handing");
            drop(handing);
        })
        .unwrap();
        assert_eq!(unnamed, vec![left], "only the directory nothing names goes");
    }

    // the sweep takes only what a writer that's gone left. a live writer's temporary stays. so
    // does a stable name its writer still holds the path's lock over between the rename and the
    // record, as an owner landing a copy does. once each writer lets go, the sweep takes what no
    // row names.
    #[test]
    fn the_sweep_leaves_what_a_live_writer_holds() {
        let (fixture, _) = fixture();
        let writing = Writing::new(&fixture.cache).unwrap();
        let temporary = writing.join("copy");
        std::fs::write(&temporary, "half written").unwrap();
        let unrecorded = path("unrecorded");
        let named = fixture.cache.named(&unrecorded);
        std::fs::write(&named, "renamed, not yet recorded").unwrap();
        let holding = lock::take(&fixture.cache.lock(&unrecorded), |_| {}).unwrap();
        sweep(&fixture.both()).unwrap();
        assert!(
            temporary.exists(),
            "the sweep took a live writer's temporary"
        );
        assert!(named.exists(), "the sweep took a name its writer holds");
        drop((holding, writing));
        // a writer that died left its directory with nothing holding its lock.
        let dead = fixture.cache.landing().join("dead");
        std::fs::create_dir(&dead).unwrap();
        std::fs::write(dead.join("copy"), "never finished").unwrap();
        sweep(&fixture.both()).unwrap();
        assert!(
            !named.exists(),
            "the sweep left a name no row names once its writer let go"
        );
        assert!(!dead.exists(), "the sweep left what a dead writer left");
    }
}
