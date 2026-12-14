//! the per-user state database: the one file where every Shikumi command on a machine keeps the
//! state they share, and the only code that opens it. provenance records, the action index and the
//! source-reads index, the warm manifest's last-used times, the store snapshots of warm state, the
//! index of Shikumi's own cache and the worktrees it keeps outputs for live here, and the memo
//! table and the format cache will. it isn't a contract, since no other program reads it, but its
//! schema is versioned with migrations so a newer Shikumi opens an older database.
//!
//! every access is a transaction, writes under the write lock from their start, so concurrent
//! commands in different worktrees never lose each other's writes. a process's writes go through
//! its one committer, which groups those queued together into one transaction. the calls block;
//! async code uses the `_blocking` forms, which wait without holding a runtime thread.

mod actions;
mod boot;
mod cache;
mod commit;
mod database;
mod durability;
mod error;
pub mod lane;
pub mod lock;
pub mod memory;
mod provenance;
mod reads;
mod reproducibility;
mod schema;
mod snapshots;
pub mod turns;
mod warm;

use std::path::{Path, PathBuf};

pub use boot::Boot;
pub use cache::{CacheDir, Cached, CachedCopy, CachedKind, CopyStats, Homed, cache_home};
pub use database::{Busy, Contention, Database, Read, Write};
pub use error::StateError;
pub use provenance::{Confirmation, Facts, Home, OutputRecord, Redistribution};
pub use reads::{Recorded, SourceReads};
pub use reproducibility::{Evidence, Reproducibility};
pub use shikumi_contract::{Family, Provenance};
pub use snapshots::{Shareable, Snapshot};

/// the per-user directory Shikumi keeps its state in: `$XDG_STATE_HOME/shikumi`, or
/// `~/.local/state/shikumi` when that's unset, the same on Linux and macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir(PathBuf);

impl StateDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(root.into())
    }

    /// the directory for this user, from the environment.
    pub fn for_user() -> Result<Self, StateError> {
        Self::from_environment(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
    }

    /// the directory `XDG_STATE_HOME` and `HOME` give. a relative `XDG_STATE_HOME` is ignored,
    /// as the XDG base directory specification 0.8 says of every relative path it names: the
    /// engine's sandbox resolves its root from another working directory, where a relative one
    /// names nothing.
    fn from_environment(
        state_home: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    ) -> Result<Self, StateError> {
        let base = match state_home
            .map(PathBuf::from)
            .filter(|base| base.is_absolute())
        {
            Some(base) => base,
            None => home
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local").join("state"))
                .ok_or(StateError::NoStateDirectory)?,
        };
        Ok(Self::in_state_home(&base))
    }

    /// the directory a command uses when `XDG_STATE_HOME` is `base`.
    pub fn in_state_home(base: &Path) -> Self {
        Self(base.join("shikumi"))
    }

    pub fn root(&self) -> &Path {
        &self.0
    }

    pub fn database(&self) -> PathBuf {
        self.0.join("state.sqlite")
    }

    /// the engine's own directory, for the owned sandbox's root and its runs' outputs. each run
    /// names its directory by its process, so commands in different worktrees share it.
    pub fn engine(&self) -> PathBuf {
        self.0.join("engine")
    }

    /// where the warm manifest's root generations live.
    pub fn warm_roots(&self) -> PathBuf {
        self.0.join("roots").join("warm")
    }

    /// where a build moves what it hands the cache's owner to land: beside the engine's run
    /// directories, on their filesystem, so an output moves here by a rename. this is the front
    /// tier on disk; the memory root has one of its own.
    pub fn handed(&self) -> PathBuf {
        self.0.join("handed")
    }

    /// where builds kept their outputs' copies pending the store's adds before Shikumi's cache:
    /// nothing writes or reads it any more, and the owner removes what's left of it.
    pub fn retired_pending(&self) -> PathBuf {
        self.0.join("pending")
    }
}

/// `path` with `suffix` after its last component, beside it: how the state's locks, records and
/// moves name the file or directory that goes with another.
pub fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a relative state home names nothing once the sandbox works from its own directory, so it's
    // ignored as an unset one is, and the directory comes from `HOME`.
    #[test]
    fn a_relative_state_home_is_ignored() {
        let dir = |state: Option<&str>| {
            StateDir::from_environment(state.map(Into::into), Some("/home/u".into()))
                .unwrap()
                .root()
                .to_owned()
        };
        assert_eq!(dir(Some("/s")), Path::new("/s/shikumi"));
        assert_eq!(
            dir(Some("work/state")),
            Path::new("/home/u/.local/state/shikumi")
        );
        assert_eq!(dir(Some("")), Path::new("/home/u/.local/state/shikumi"));
        assert_eq!(dir(None), Path::new("/home/u/.local/state/shikumi"));
    }
}
