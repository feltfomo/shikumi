//! Shikumi's own cache of what the owned sandbox made: its layout, its rows and what's done with
//! them. docs/architecture/cache.md says how its tiers, leases, landing and eviction fit together.

mod error;
mod index;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod tiers;
mod upkeep;
mod warm;

pub use error::CacheError;
pub use index::{CacheDir, Cached, CachedCopy, CopyStats, Homed, register_worktree};
pub use tiers::{
    Evicted, Evicting, Lease, Leasing, holding_earlier, lease_dirs, name, plan_eviction, publish,
    record_over, refers_first, source_nar,
};
pub use upkeep::Caching;
pub use warm::{EvictionError, Refreshed, WarmManifest};
