//! what the core does with a unit's outputs once they're built, over either store transport.
//!
//! - re-addressing them as content-addressed sources, which early cutoff rests on.
//! - rooting the live ones in a worktree's root generations, so the daemon's garbage collector
//!   keeps them, and naming the next generation while its paths are on their way to the store.

mod guards;
mod pending;
mod readdress;
mod roots;

pub use guards::Guard;

/// the directory this generation of Shikumi keeps a worktree's own files in, under its root: its
/// root generations, its plans and its sources' caches.
pub fn worktree_dir(root: &std::path::Path) -> std::path::PathBuf {
    shikumi_state::generation::within(&root.join(SHARED))
}

/// where a worktree's executables are placed, which every generation shares, since a person runs a
/// program at one path.
pub fn executables_dir(root: &std::path::Path) -> std::path::PathBuf {
    root.join(SHARED).join("bin")
}

/// the directory in a worktree that every generation's own is in.
const SHARED: &str = ".shikumi";

pub use pending::{NamedSource, PendingGeneration};
pub use readdress::{ReaddressError, Readdressed, output_address, readdress, readdress_with};
pub use roots::{
    Asking, FANOUT, Generation, Generations, PrintedRoot, Rooted, Written, add_manifest,
    root_manifest,
};
