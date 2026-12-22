//! the state every Shikumi command of one user shares. most of it is the per-user state database,
//! one file, which only this crate opens. beside it are the locks and lanes commands wait in turn
//! for, the user's memory root, and where the user's state and cache homes are.
//!
//! the database isn't a contract, since no other program reads it, but its schema is versioned, so
//! the binaries of one generation share it. docs/architecture/roots-and-state.md says what it holds
//! and how its transactions and its committer work.

mod actions;
mod clock;
mod commit;
mod database;
mod durability;
mod error;
pub mod generation;
pub mod lane;
pub mod lock;
pub mod locks;
pub mod memory;
mod origin;
mod provenance;
mod reads;
mod reproducibility;
mod schema;
mod sessions;
pub mod turns;
mod warm;

use std::path::{Path, PathBuf};

pub use clock::WallClock;
pub use commit::WriteTimes;
pub use database::{Busy, Contention, Database, Read, Statements, Write};
pub use durability::{Durability, Kind};
pub use error::StateError;
pub use origin::{Binding, Origin};
pub use provenance::{Confirmation, Facts, Home, OutputRecord, Redistribution};
pub use reads::{Recorded, SourceReads};
pub use reproducibility::{Evidence, Reproducibility};
pub use sessions::KeptSession;
pub use shikumi_contract::{Family, Provenance};
pub use shikumi_stat::Boot;

/// the per-user directory this generation of Shikumi keeps its state in, under
/// `$XDG_STATE_HOME/shikumi`, or `~/.local/state/shikumi` when that's unset, the same on Linux and
/// macOS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir(PathBuf);

/// the state database's file, in a generation's own directory. the binaries from before generations
/// have theirs under the same name, right in the directory every generation shares.
const DATABASE: &str = "state.sqlite";

impl StateDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self(root.into())
    }

    /// the directory for this user, from the environment.
    pub fn for_user() -> Result<Self, StateError> {
        Self::from_environment(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
    }

    /// the directory `XDG_STATE_HOME` and `HOME` give. a relative `XDG_STATE_HOME` is ignored,
    /// as the XDG base directory specification 0.8 says of every relative path it names. the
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
        Self(generation::within(&base.join("shikumi")))
    }

    pub fn root(&self) -> &Path {
        &self.0
    }

    /// the directory of the locks every generation shares, beside this generation's state.
    pub(crate) fn shared_locks(&self) -> PathBuf {
        self.0.with_file_name("locks")
    }

    /// whether the user has a state database from before generations and none of this one's yet. so
    /// the build that finds this is the first of the generation, and none of what the older one
    /// built is read. it's no longer so once this generation's database is opened.
    pub fn starts_over(&self) -> bool {
        self.0.with_file_name(DATABASE).is_file() && !self.database().exists()
    }

    pub fn database(&self) -> PathBuf {
        self.0.join(DATABASE)
    }

    /// the engine's own directory, for the owned sandbox's root and its runs' outputs. each run
    /// names its directory by its process, so commands in different worktrees share it.
    pub fn engine(&self) -> PathBuf {
        self.0.join("engine")
    }

    /// where what the user's builds download to disk goes until an owner lands it.
    pub fn fetches(&self) -> PathBuf {
        self.0.join("fetches")
    }

    /// where a build moves what it hands the cache's owner to land. it's beside the engine's run
    /// directories, on their filesystem, so an output moves here by a rename. this is the front
    /// tier on disk. the memory root has one of its own.
    pub fn handed(&self) -> PathBuf {
        self.0.join("handed")
    }
}

/// the user's cache home, which every cache of Shikumi's lives under: `XDG_CACHE_HOME`, or
/// `.cache` in `HOME`. none where neither gives one.
pub fn cache_home() -> Option<PathBuf> {
    cache_home_from(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
}

/// where every generation of Shikumi keeps the user's caches, in [`cache_home`].
pub fn user_caches() -> Result<PathBuf, StateError> {
    let home = cache_home().ok_or(StateError::NoCacheDirectory)?;
    Ok(caches_in(&home))
}

/// where the caches of a user whose cache home is `home` are.
pub fn caches_in(home: &Path) -> PathBuf {
    home.join("shikumi")
}

/// a relative `XDG_CACHE_HOME` is ignored, as [`StateDir`] ignores a relative state home.
fn cache_home_from(
    cache_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    match cache_home
        .map(PathBuf::from)
        .filter(|base| base.is_absolute())
    {
        Some(base) => Some(base),
        None => home
            .filter(|v| !v.is_empty())
            .map(|home| PathBuf::from(home).join(".cache")),
    }
}

/// `path` with `suffix` after its last component, beside it. it's how the state's locks, records
/// and moves name the file or directory that goes with another.
pub fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// has a column hold each variant of the closed set `$set` as its place in the set, so the set's
/// order is the schema's too.
#[macro_export]
macro_rules! held_by_place {
    ($set:ty) => {
        impl ::rusqlite::types::ToSql for $set {
            fn to_sql(&self) -> ::rusqlite::Result<::rusqlite::types::ToSqlOutput<'_>> {
                Ok(::rusqlite::types::ToSqlOutput::from(self.index() as i64))
            }
        }

        impl ::rusqlite::types::FromSql for $set {
            fn column_result(
                value: ::rusqlite::types::ValueRef<'_>,
            ) -> ::rusqlite::types::FromSqlResult<Self> {
                let place = value.as_i64()?;
                usize::try_from(place)
                    .ok()
                    .and_then(|at| Self::ALL.get(at).copied())
                    .ok_or(::rusqlite::types::FromSqlError::OutOfRange(place))
            }
        }
    };
}

/// where each entry of the directory at `dir` is, in no order. one that isn't there has none.
pub fn listed(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// `prefix` and a name no other call in this process or any other mints, for each temporary or
/// per-build name Shikumi makes beside another process's. it's the process's id and a count
/// every caller shares.
pub fn unique_name(prefix: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "{prefix}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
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
        let from_home = generation::within(Path::new("/home/u/.local/state/shikumi"));
        assert_eq!(dir(Some("/s")), generation::within(Path::new("/s/shikumi")));
        assert_eq!(dir(Some("work/state")), from_home);
        assert_eq!(dir(Some("")), from_home);
        assert_eq!(dir(None), from_home);
    }

    // only the first build of the generation starts over, and only where an older version built.
    #[test]
    fn only_the_generation_s_first_build_after_an_older_one_starts_over() {
        let home = tempfile::tempdir().unwrap();
        let state = StateDir::in_state_home(home.path());
        assert!(
            !state.starts_over(),
            "a user new to Shikumi has nothing to lose"
        );
        let shared = home.path().join("shikumi");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("state.sqlite"), "an older version's").unwrap();
        assert!(state.starts_over());
        drop(Database::open(&state.database()).unwrap());
        assert!(
            !state.starts_over(),
            "a later build says it starts over too"
        );
        assert_eq!(
            std::fs::read_to_string(shared.join("state.sqlite")).unwrap(),
            "an older version's"
        );
    }

    // a relative cache home is ignored as an unset or empty one is, and the home comes from `HOME`.
    #[test]
    fn a_relative_cache_home_is_ignored() {
        let base =
            |cache: Option<&str>| cache_home_from(cache.map(Into::into), Some("/home/u".into()));
        assert_eq!(base(Some("/c")), Some(PathBuf::from("/c")));
        assert_eq!(
            base(Some("work/cache")),
            Some(PathBuf::from("/home/u/.cache"))
        );
        assert_eq!(base(Some("")), Some(PathBuf::from("/home/u/.cache")));
        assert_eq!(base(None), Some(PathBuf::from("/home/u/.cache")));
        assert_eq!(cache_home_from(None, None), None);
    }
}
