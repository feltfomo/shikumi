//! what the core does with a unit's outputs once they're built, over either store transport:
//! re-addressing them as content-addressed sources, which early cutoff rests on; rooting the live
//! ones in a worktree's root generations so the daemon's garbage collector keeps them; and keeping
//! recently used ones rooted for every worktree through the warm manifest, which is eviction.

mod guards;
mod readdress;
mod roots;
mod warm;

pub use guards::Guard;
pub use readdress::{ReaddressError, Readdressed, output_address, readdress, readdress_with};
pub use roots::{FANOUT, Generation, Generations, Rooted, add_manifest, root_manifest};
pub use warm::{EvictionError, Refreshed, WarmManifest};
