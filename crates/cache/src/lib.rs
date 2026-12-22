//! Shikumi's own cache of what the owned sandbox made: its layout, its rows and what's done with
//! them. docs/architecture/cache.md says how its tiers, leases, landing and eviction fit together.

mod error;
mod evict;
mod handover;
mod index;
mod landing;
mod lease;
mod names;
mod publish;
mod sweep;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod upkeep;
mod warm;

pub use error::CacheError;
pub use evict::{Evicted, Evicting, plan_eviction};
pub use handover::{holding_earlier, record_over};
pub use index::{CacheDir, Cached, CachedCopy, CopyStats, Homed, register_worktree};
pub use lease::{Lease, Leasing, lease_dirs};
pub use names::name;
pub use publish::{publish, refers_first, source_nar};
pub use upkeep::Caching;
pub use warm::{EvictionError, Refreshed, WarmManifest};
