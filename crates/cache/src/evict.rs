//! eviction from the disk tier: which landed paths go to keep its bound, and letting each one go.
//! docs/architecture/cache.md#eviction says how the bound is read and what's never chosen.

use std::collections::{BTreeSet, HashMap};

use shikumi_derivation::StorePath;
use shikumi_state::{Database, lock};

use crate::index::{CacheRead, CacheWrite};
use crate::lease::releasing;
use crate::{Cache, CacheError};
use shikumi_tree::remove_tree;

/// what eviction did: the paths it let go of, and those it handed to the store because the store
/// holds them.
#[derive(Debug, Default)]
pub struct Evicted {
    pub forgotten: Vec<StorePath>,
    pub to_store: Vec<StorePath>,
}

/// one path eviction lets go of: its copy as the plan read it, its last use then, and whether the
/// store held it then, which makes it the store's rather than forgotten.
#[derive(Debug, Clone)]
pub struct Evicting {
    pub copy: crate::CachedCopy,
    pub used: Option<i64>,
    pub to_store: bool,
}

/// which landed paths eviction lets go of to keep the cache's disk tier within its bound, which
/// `bound` overrides, with the warnings it has to give. the store is asked which of them it
/// holds. the owner's upkeep lets each go, in its lane, as [`evict_one`] does.
/// docs/architecture/cache.md#eviction says how the bound is read, the order paths go in, what's
/// never chosen and what's warned of.
pub async fn plan_eviction<T: shikumi_transport::StoreTransport>(
    store: &T,
    Cache {
        dir: cache,
        database,
    }: &Cache,
    bound: Option<u64>,
) -> Result<(Vec<Evicting>, Vec<String>), CacheError> {
    let (rows, worktrees, warm) = database
        .read_blocking(|read| Ok((read.landed_copies()?, read.worktrees()?, read.warm()?)))
        .await?;
    let total: u64 = rows.iter().map(|row| row.bytes).sum();
    let at = cache.root().to_owned();
    let (kept, gone_worktrees, room) = shikumi_parallel::blocking(move || {
        let mut kept = BTreeSet::new();
        let mut gone = Vec::new();
        for roots in worktrees {
            if !roots.exists() {
                gone.push(roots);
                continue;
            }
            let generations =
                shikumi_outputs::Generations::new(&roots, std::num::NonZeroUsize::MIN);
            kept.extend(generations.kept_local());
        }
        (kept, gone, shikumi_state::memory::space_at(&at))
    })
    .await;
    if !gone_worktrees.is_empty() {
        database
            .write_blocking(move |write| {
                gone_worktrees
                    .iter()
                    .try_for_each(|roots| write.forget_worktree(roots))
            })
            .await?;
    }
    let bound = bound
        .or_else(|| room.map(|space| (space.size / 10).min(space.free.saturating_add(total) / 2)));
    let Some(bound) = bound.filter(|bound| total > *bound) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let last_used: HashMap<StorePath, i64> = warm.into_iter().collect();
    let mut candidates: Vec<crate::CachedCopy> = rows
        .into_iter()
        .filter(|row| !kept.contains(&row.path))
        .collect();
    candidates.sort_by(|a, b| {
        let used = |row: &crate::CachedCopy| last_used.get(&row.path).copied().unwrap_or(0);
        (used(a), &a.path).cmp(&(used(b), &b.path))
    });
    let mut over = total - bound;
    let mut chosen = Vec::new();
    for row in candidates {
        if over == 0 {
            break;
        }
        over = over.saturating_sub(row.bytes);
        chosen.push(row);
    }
    let mut warnings = Vec::new();
    if over > 0 {
        warnings.push(format!(
            "the cache at {} keeps {over} bytes past its bound of {bound}, which the worktrees' kept generations list",
            cache.root().display()
        ));
    }
    let paths: Vec<StorePath> = chosen.iter().map(|row| row.path.clone()).collect();
    let hold = T::Hold::default();
    // with nothing to let go there's nothing to ask, and no connection to open.
    let held = if paths.is_empty() {
        BTreeSet::new()
    } else {
        store.hold(&hold, &paths).await?
    };
    Ok((
        chosen
            .into_iter()
            .map(|copy| {
                let to_store = held.contains(&copy.path);
                let used = last_used.get(&copy.path).copied();
                Evicting {
                    copy,
                    used,
                    to_store,
                }
            })
            .collect(),
        warnings,
    ))
}

/// lets `evicting` go, unless a live build leases it or it isn't what the plan chose any more.
/// its record becomes the store's, or goes with the action rows naming it, and its row goes, all
/// under the leases' whole lock. then its copy and its stable name are removed. its path's lock
/// is held throughout, taken before the leases' as a landing takes them, so no landing or name of
/// it runs meanwhile. says whether it went.
pub(crate) fn evict_one(
    Cache {
        dir: cache,
        database,
    }: &Cache,
    evicting: &Evicting,
) -> Result<bool, CacheError> {
    let row = &evicting.copy;
    let _locked = lock::take(&cache.lock(&row.path), |_| {})
        .map_err(CacheError::io(&cache.lock(&row.path)))?;
    let gone = releasing(cache, |leased| {
        if leased.holds(row.path.base_name()) || !as_planned(database, evicting)? {
            return Ok(false);
        }
        let (path, to_store) = (row.path.clone(), evicting.to_store);
        database.write(move |write| {
            let one = std::slice::from_ref(&path);
            if to_store {
                let references = write
                    .cached(one)?
                    .remove(&path)
                    .map(|row| row.references)
                    .unwrap_or_default();
                write.home_in_store(&[(path.clone(), references)])?;
            } else {
                write.forget_outputs(one)?;
            }
            write.forget_cached(one)
        })?;
        Ok(true)
    })?;
    if gone {
        let (copy, named) = (row.copy(cache), cache.named(&row.path));
        remove_tree(&copy).map_err(CacheError::io(&copy))?;
        remove_tree(&named).map_err(CacheError::io(&named))?;
    }
    Ok(gone)
}

/// whether `evicting` is still what the plan chose, read under its lock. it is when its row is
/// the landed copy the plan read, nothing has used it since, and no registered worktree's kept
/// generations, or set named for an owner, list it. the plan is made before the lane, so a build
/// or another worktree's owner may have changed any of them by the time its step runs.
fn as_planned(database: &Database, evicting: &Evicting) -> Result<bool, CacheError> {
    let path = &evicting.copy.path;
    let (row, used, worktrees) = database.read(|read| {
        Ok((
            read.cached(std::iter::once(path))?.remove(path),
            read.last_used(path)?,
            read.worktrees()?,
        ))
    })?;
    let landed = row.is_some_and(|row| row.front.is_none() && row.bytes == evicting.copy.bytes);
    if !landed || used != evicting.used {
        return Ok(false);
    }
    Ok(!worktrees.iter().any(|roots| {
        shikumi_outputs::Generations::new(roots, std::num::NonZeroUsize::MIN)
            .kept_local()
            .contains(path)
    }))
}
