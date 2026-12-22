use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug)]
pub enum StateError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    /// SQLite refused or failed an operation on the database.
    Database {
        path: PathBuf,
        operation: &'static str,
        source: rusqlite::Error,
    },
    /// another command held the write lock for longer than this one waits for it.
    Busy {
        path: PathBuf,
        waited: Duration,
    },
    /// the database was written by a newer Shikumi, whose schema this one doesn't know.
    Newer {
        path: PathBuf,
        version: i64,
        known: i64,
    },
    /// a row holds something no version of this schema writes.
    Row {
        path: PathBuf,
        detail: String,
    },
    /// a write contradicts what's recorded, such as a second NAR hash for one store path.
    Conflict {
        path: PathBuf,
        detail: String,
    },
    /// neither `XDG_STATE_HOME` nor `HOME` is set, so there's no per-user directory to keep the
    /// database in.
    NoStateDirectory,
    /// neither `XDG_CACHE_HOME` nor `HOME` is set, so there's nowhere for Shikumi's cache.
    NoCacheDirectory,
    /// the runtime shut down before a blocking transaction could run.
    Cancelled,
    /// the transaction a write was grouped into failed as a whole, so nothing in it committed.
    Group {
        path: PathBuf,
        detail: String,
    },
    /// the committer stopped before it answered a write, which may or may not have committed.
    Stopped {
        path: PathBuf,
    },
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Database {
                path,
                operation,
                source,
            } => write!(
                f,
                "the state database at {} failed to {operation}: {source}",
                path.display()
            ),
            Self::Busy { path, waited } => write!(
                f,
                "another Shikumi command held the state database at {} for longer than {} s",
                path.display(),
                waited.as_secs()
            ),
            Self::Newer {
                path,
                version,
                known,
            } => write!(
                f,
                "the state database at {} has schema version {version}, written by a newer Shikumi; this one knows versions up to {known}",
                path.display()
            ),
            Self::Row { path, detail } => write!(
                f,
                "the state database at {} holds a row no Shikumi writes: {detail}",
                path.display()
            ),
            Self::Conflict { path, detail } => write!(
                f,
                "refusing a write to the state database at {}: {detail}",
                path.display()
            ),
            Self::NoStateDirectory => f.write_str(
                "neither XDG_STATE_HOME nor HOME is set, so there's no per-user state directory",
            ),
            Self::NoCacheDirectory => f.write_str(
                "neither XDG_CACHE_HOME nor HOME is set, so there's no directory for Shikumi's cache",
            ),
            Self::Cancelled => {
                f.write_str("the runtime shut down before a state transaction could run")
            }
            Self::Group { path, detail } => write!(
                f,
                "the state database at {} failed the transaction this write was grouped into, so none of it committed: {detail}",
                path.display()
            ),
            Self::Stopped { path } => write!(
                f,
                "the state database at {} stopped committing before it answered this write, which may or may not have committed",
                path.display()
            ),
        }
    }
}

impl std::error::Error for StateError {}
