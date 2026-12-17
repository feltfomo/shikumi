//! what the core does with a unit's outputs once they're built, over either store transport.
//!
//! - re-addressing them as content-addressed sources, which early cutoff rests on.
//! - rooting the live ones in a worktree's root generations, so the daemon's garbage collector
//!   keeps them, and naming the next generation while its paths are on their way to the store.
//! - keeping recently used ones rooted for every worktree through the warm manifest, which is
//!   eviction.

mod guards;
mod pending;
mod readdress;
mod roots;
mod warm;

pub use guards::Guard;

/// the directory Shikumi keeps a worktree's own files in, under its root: its generations, its
/// sessions, its plans, its sources' caches and its executables.
pub fn worktree_dir(root: &std::path::Path) -> std::path::PathBuf {
    root.join(".shikumi")
}
pub use pending::PendingGeneration;
pub use readdress::{ReaddressError, Readdressed, output_address, readdress, readdress_with};
pub use roots::{
    Asking, FANOUT, Generation, Generations, PrintedRoot, Rooted, Written, add_manifest,
    root_manifest,
};
pub use warm::{EvictionError, Refreshed, WarmManifest};
