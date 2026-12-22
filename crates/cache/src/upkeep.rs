//! the cache's parts of an owner's upkeep, each a step at a time while none of the user's builds
//! runs. the caller owns the parts' order, the lane they run in and how a tree is removed.

use std::io;
use std::path::{Path, PathBuf};

use shikumi_derivation::StorePath;
use shikumi_state::lane::{Halt, Quiet};

use crate::evict::evict_one;
use crate::index::CacheRead;
use crate::landing::{Landing, land};
use crate::sweep::{sweep, unnamed_builds};
use crate::{Cache, Downloads, Evicted, Evicting};

/// the cache an owner's upkeep lands, sweeps and evicts from.
#[derive(Debug, Clone, Copy)]
pub struct Caching<'a> {
    pub cache: &'a Cache,
    /// the front tier's directories, each holding each build's handed copies in one of its own.
    pub handed: &'a [PathBuf],
    /// where the user's builds put what they download, on each filesystem.
    pub downloads: &'a [Downloads],
    /// what [`crate::plan_eviction`] chose to let go.
    pub evicting: &'a [Evicting],
}

impl Caching<'_> {
    /// lands each path the cache holds in its front tier in its disk tier, a batch a step, as
    /// [`land`] does, and removes each front-tier copy it landed through `remove`, a download's
    /// as the downloads' sweep does. one a live build's lease names stays in the front tier for a
    /// later upkeep. a disk tier that's full leaves the rest in the front tier, said by name. the
    /// NAR bytes it copied are added to `copied`, and one it moved there adds none.
    pub fn land(
        &self,
        quiet: &Quiet,
        remove: impl Fn(&Path) -> Result<(), Halt>,
        copied: &mut u64,
    ) -> Result<(), Halt> {
        let rows = quiet.step(|| {
            self.cache
                .database
                .read(|read| read.cached_in_front())
                .map_err(io::Error::other)
        })?;
        // a batch per step, one copy for each of the pool's threads. a build that starts meanwhile
        // finds at most one batch beside it.
        for batch in rows.chunks(shikumi_parallel::threads()) {
            let paths: Vec<StorePath> = batch.iter().map(|row| row.path.clone()).collect();
            let landings = quiet
                .step(|| land(self.cache, self.downloads, &paths).map_err(io::Error::other))?;
            for (row, landing) in batch.iter().zip(landings) {
                match landing {
                    Landing::Copied { front } => {
                        *copied = copied.saturating_add(row.bytes);
                        match Downloads::holding(self.downloads, &front) {
                            Some(downloads) => {
                                downloads.let_go(self.cache, quiet, &front, &remove)?;
                            }
                            None => remove(&front)?,
                        }
                    }
                    Landing::Full(at) => {
                        return Err(Halt::Failed(io::Error::other(format!(
                            "the filesystem holding {} has no room, so what's left stays in the front tier",
                            at.display()
                        ))));
                    }
                    Landing::Moved | Landing::Changed | Landing::Nothing => {}
                }
            }
        }
        Ok(())
    }

    /// lets each path the plan chose go, one a step, as [`evict_one`] does. a path a live build
    /// leases stays for a later owner. what went is added to `evicted`.
    pub fn evict(&self, quiet: &Quiet, evicted: &mut Evicted) -> Result<(), Halt> {
        for evicting in self.evicting {
            let gone = quiet.step(|| evict_one(self.cache, evicting).map_err(io::Error::other))?;
            if gone {
                let path = evicting.copy.path.clone();
                if evicting.to_store {
                    evicted.to_store.push(path);
                } else {
                    evicted.forgotten.push(path);
                }
            }
        }
        Ok(())
    }

    /// removes from the cache what no row needs, as [`sweep`] does, and, through `remove`, each
    /// build's directory in the front tier that holds no copy a row names.
    pub fn sweep(
        &self,
        quiet: &Quiet,
        remove: impl Fn(&Path) -> Result<(), Halt>,
    ) -> Result<(), Halt> {
        quiet.step(|| sweep(self.cache).map_err(io::Error::other))?;
        let unnamed =
            quiet.step(|| unnamed_builds(self.cache, self.handed).map_err(io::Error::other))?;
        for build in unnamed {
            remove(&build)?;
        }
        for downloads in self.downloads {
            downloads.sweep(self.cache, quiet, &remove)?;
        }
        Ok(())
    }
}
