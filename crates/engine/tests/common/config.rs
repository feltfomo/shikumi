//! an engine's configuration as the engine's tests give it, in a test's own directory. it's one
//! shape, which a test changes only where it means something different.

use std::num::NonZeroUsize;
use std::path::Path;

use shikumi_derivation::StoreDir;
use shikumi_engine::{Cache, Choice, Config, WorkPlace};

/// the cores a test's engine is given, whatever the machine has.
pub(crate) const CORES: NonZeroUsize = NonZeroUsize::new(4).unwrap();

/// an engine's configuration over the store directory `dir`, with `slots` build slots and
/// `choice`, working in `base`'s `work` with its cache beside it there. it has no sessions, no
/// machine memory to read, and [`CORES`].
pub(crate) fn config(dir: StoreDir, base: &Path, slots: NonZeroUsize, choice: Choice) -> Config {
    Config {
        dir,
        work_dir: WorkPlace::on_disk(base.join("work")),
        slots,
        choice,
        cache: cache_beside(base),
        sessions: None,
        machine: None,
        cores: CORES,
    }
}

/// a cache in `base`'s `cache`, handing outputs over through its `handed`.
pub(crate) fn cache_beside(base: &Path) -> Cache {
    Cache {
        dir: shikumi_cache::CacheDir::new(base.join("cache")),
        handed: WorkPlace::on_disk(base.join("handed")),
        locks: shikumi_state::locks::Locks::at(&base.join("locks")),
        fetching: shikumi_engine::Fetching::on_disk(base.join("fetches")),
    }
}
