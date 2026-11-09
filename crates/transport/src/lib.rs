//! the store transport: the one interface every daemon operation Shikumi makes goes through, with
//! two implementations. [`WorkerStore`] speaks the daemon's worker protocol over a unix socket or
//! `ssh-ng`, which is what the core uses. [`CliStore`] drives the Nix CLI of whichever
//! implementation is on the PATH, and is the conformance oracle the other is checked against.
//!
//! every operation but [`StoreTransport::read_nar`] takes a batch, because the CLI pays a process
//! per call and the worker protocol pays a round trip; a caller never loops over single paths. a
//! NAR is a stream, and both the CLI and the protocol send one path's at a time. operations are
//! async so one Tokio runtime per process can drive builds, queries and adds side by side. the
//! transport never computes a store path: paths come from `shikumi-derivation`, and what the
//! daemon reports comes back unchanged for the caller to compare.
//!
//! [`binary_cache`] writes local file binary caches, the format both the CLI transport's adds and
//! the push path's uploads use.

pub mod binary_cache;
mod cli;
mod error;
mod jobs;
mod links;
#[cfg(feature = "memory")]
mod memory;
mod nar;
mod worker;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::path::PathBuf;

use shikumi_derivation::{OutputName, Sha256, SourceAddress, StoreDerivation, StorePath};
use tokio::io::AsyncRead;

pub use cli::{CliStore, Family, Implementation};
pub use error::TransportError;
pub use links::{is_temporary, make_links};
#[cfg(feature = "memory")]
pub use memory::MemoryStore;
pub use worker::{Endpoint, WorkerStore};

/// whether the daemon treats this client as trusted. Shikumi is built to work untrusted, and the
/// conformance harness proves it runs that way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    Trusted,
    Untrusted,
    /// the daemon didn't say, which older protocol versions don't.
    Unknown,
}

/// some outputs of a derivation already in the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTarget {
    pub derivation: StorePath,
    pub outputs: BTreeSet<OutputName>,
}

/// what the daemon records for a valid path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathInfo {
    pub path: StorePath,
    pub nar_hash: Sha256,
    pub nar_size: u64,
    pub references: BTreeSet<StorePath>,
    pub deriver: Option<StorePath>,
}

/// NAR bytes being read, from a caller's buffer, a file or another store.
pub type NarReader = Box<dyn AsyncRead + Send + Unpin>;

/// a content-addressed source to add, with a reader of the NAR bytes its address was computed
/// from. the NAR is streamed, never required whole in memory: a re-added build output can be as
/// large as anything a build produces, and the worker protocol sends it to the daemon as it reads
/// it. the daemon needs the size before the bytes, and the reader must yield exactly that many.
pub struct SourceNar {
    pub address: SourceAddress,
    pub nar_size: u64,
    pub nar: NarReader,
}

impl fmt::Debug for SourceNar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceNar")
            .field("address", &self.address)
            .field("nar_size", &self.nar_size)
            .finish_non_exhaustive()
    }
}

/// paths kept from garbage collection for as long as this lives, whoever collects meanwhile: a
/// daemon's temporary roots on a connection kept open for them, or a transport's own roots. a
/// path a hold found valid stays valid until it's dropped, so whatever a caller decided from that
/// answer, reusing the path or naming it in something it adds or roots, still holds when it acts.
pub struct Hold {
    _held: Option<Box<dyn std::any::Any + Send>>,
}

impl Hold {
    pub(crate) fn new(held: impl std::any::Any + Send) -> Self {
        Self {
            _held: Some(Box::new(held)),
        }
    }

    /// a hold on nothing, for a caller that has no paths to hold.
    pub fn none() -> Self {
        Self { _held: None }
    }
}

impl fmt::Debug for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hold").finish_non_exhaustive()
    }
}

/// a garbage collector root: `link` is made a symlink to `path` and registered with the daemon as
/// an indirect root, so `path` and its closure stay alive while the link does. removing the link
/// lets the next collection take them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcRoot {
    pub link: PathBuf,
    pub path: StorePath,
}

pub trait StoreTransport {
    fn trust(&self) -> impl Future<Output = Result<Trust, TransportError>> + Send;

    /// writes each `.drv` and returns the path the daemon registered for it, in input order. a
    /// derivation's input derivations must be in the batch or already valid.
    fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> impl Future<Output = Result<Vec<StorePath>, TransportError>> + Send;

    /// registers each source at its computed address, consuming its reader. the daemon recomputes
    /// the address from the content address it's sent and refuses a mismatch. references must be
    /// in the batch or already valid. a source that's already valid still has its bytes sent, so
    /// a caller that wants to skip those asks [`StoreTransport::query_valid`] first.
    fn add_sources(
        &self,
        sources: Vec<SourceNar>,
    ) -> impl Future<Output = Result<(), TransportError>> + Send;

    /// builds the outputs and returns each target's output paths as the daemon reports them, in
    /// input order.
    fn build(
        &self,
        targets: &[BuildTarget],
    ) -> impl Future<Output = Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError>> + Send;

    /// holds `paths` from garbage collection, then says which of them are valid. the order is
    /// what makes the answer safe to act on: a collection already running sees the hold before
    /// the check, so a path found valid stays valid until the hold is dropped. a path that isn't
    /// valid yet is held once it's added. use this, not [`StoreTransport::query_valid`], wherever
    /// the answer decides what's reused, named or rooted.
    fn hold(
        &self,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<(Hold, BTreeSet<StorePath>), TransportError>> + Send;

    /// the subset of `paths` that's valid. nothing keeps them valid after the answer; see
    /// [`StoreTransport::hold`].
    fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<BTreeSet<StorePath>, TransportError>> + Send;

    /// path info for valid paths, in input order. an invalid path is an error.
    fn query_path_info(
        &self,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<Vec<PathInfo>, TransportError>> + Send;

    /// a reader of a valid path's NAR. nothing is opened until the first read, so a caller can
    /// hold a batch of these, such as the sources of one [`StoreTransport::add_sources`] call,
    /// while only the one being read holds a connection or a process. the reader fails unless it
    /// yields exactly `info.nar_size` bytes whose sha256 is `info.nar_hash`.
    fn read_nar(&self, info: &PathInfo) -> NarReader;

    /// makes each root's link and registers it as an indirect root. the link is on this machine,
    /// so a transport whose daemon is on another one refuses.
    fn add_roots(
        &self,
        roots: &[GcRoot],
    ) -> impl Future<Output = Result<(), TransportError>> + Send;
}
