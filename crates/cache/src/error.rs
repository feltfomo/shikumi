use std::fmt;
use std::path::{Path, PathBuf};

use shikumi_derivation::{PathError, SelfReference, StorePath};
use shikumi_state::StateError;
use shikumi_transport::TransportError;

#[derive(Debug)]
pub enum CacheError {
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    State(StateError),
    Transport(TransportError),
    /// a cached path's name isn't one the store takes.
    Name(PathError),
    /// a cached output refers to its own path, which no content address can.
    SelfReference(SelfReference),
    /// a cached path its copy's bytes don't give.
    Unaddressed(StorePath),
}

impl CacheError {
    /// the error of an I/O failure at `path`, whose copy is made only when one happens.
    pub(crate) fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::State(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
            Self::Name(error) => write!(f, "a cached path's name: {error}"),
            Self::SelfReference(error) => error.fmt(f),
            Self::Unaddressed(path) => {
                write!(f, "the cache's copy of {path} gives another path than that")
            }
        }
    }
}

impl std::error::Error for CacheError {}

impl From<StateError> for CacheError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<TransportError> for CacheError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}
