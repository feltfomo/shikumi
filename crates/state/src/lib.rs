//! the per-user state database: the one file where every Shikumi command on a machine keeps the
//! state they share, and the only code that opens it. provenance records, the action index and the
//! warm manifest's last-used times live here, and the memo table and the format cache will. it
//! isn't a contract, since no other program reads it, but its schema is versioned with migrations
//! so a newer Shikumi opens an older database.
//!
//! every access is a transaction, writes under the write lock from their start, so concurrent
//! commands in different worktrees never lose each other's writes. a process's writes go through
//! its one committer, which groups those queued together into one transaction. the calls block;
//! async code uses the `_blocking` forms, which wait without holding a runtime thread.

mod actions;
mod commit;
mod database;
mod error;
mod provenance;
mod schema;
mod warm;

use std::path::{Path, PathBuf};

pub use database::{Contention, Database, Read, Write};
pub use error::StateError;
pub use provenance::{Confirmation, Facts, OutputRecord, Redistribution};
pub use shikumi_contract::{Family, Provenance};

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
        let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
            Some(base) => PathBuf::from(base),
            None => std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|home| PathBuf::from(home).join(".local").join("state"))
                .ok_or(StateError::NoStateDirectory)?,
        };
        Ok(Self(base.join("shikumi")))
    }

    pub fn root(&self) -> &Path {
        &self.0
    }

    pub fn database(&self) -> PathBuf {
        self.0.join("state.sqlite")
    }

    /// where the warm manifest's root generations live.
    pub fn warm_roots(&self) -> PathBuf {
        self.0.join("roots").join("warm")
    }
}
