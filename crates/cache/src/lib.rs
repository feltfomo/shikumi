//! Shikumi's own cache of what the owned sandbox made or downloaded: its layout, its rows and
//! what's done with them. docs/architecture/cache.md says how its tiers, leases, landing and
//! eviction fit together.

mod downloads;
mod error;
mod evict;
mod handover;
mod index;
mod landing;
mod lease;
mod names;
mod publish;
mod recorded;
mod sweep;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod upkeep;

pub use downloads::{Claim, Claimed, Downloads, Held};
pub use error::CacheError;
pub use evict::{Evicted, Evicting, plan_eviction};
pub use handover::HandOver;
pub use index::{Cache, CacheDir, Cached, CachedCopy, CopyStats, Homed, register_worktree};
pub use lease::Leasing;
pub use names::name;
pub use publish::{Published, Publishing, publish, sources};
pub use recorded::{Adder, Recording, store_paths};
pub use upkeep::Caching;
