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
mod local;
#[cfg(feature = "memory")]
mod memory;
mod nar;
mod options;
mod worker;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use shikumi_derivation::{OutputName, Sha256, SourceAddress, StoreDerivation, StorePath};
use tokio::io::AsyncRead;

pub use cli::{CliHold, CliStore, Family, Implementation};
pub use error::TransportError;
pub use links::{is_temporary, make_links};
pub use local::LocalRoots;
#[cfg(feature = "memory")]
pub use memory::{MemoryHold, MemoryStore, Operation, Pause, Unheard};
pub use nar::{ProducersNow, produced, producers_now};
pub use options::{ClientOptions, Told};
pub use shikumi_contract::Trust;
pub use worker::{
    AddsNow, Connections, Endpoint, LOCAL_SOCKET, OpenedConnection, Procfs, Served, UnreadProcess,
    Watching, WorkerHold, WorkerStore,
};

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

/// a garbage collector root: `link` is made a symlink to `path` and registered with the daemon as
/// an indirect root, so `path` and its closure stay alive while the link does. removing the link
/// lets the next collection take them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcRoot {
    pub link: PathBuf,
    pub path: StorePath,
}

pub trait StoreTransport {
    /// paths kept from garbage collection for as long as this lives, whoever collects meanwhile: a
    /// daemon's temporary roots on a connection kept open for them, or a transport's own roots. a
    /// path a hold found valid stays valid until it's dropped, so whatever a caller decided from
    /// that answer, reusing the path or naming it in something it adds or roots, still holds when
    /// it acts.
    ///
    /// a hold starts empty and grows with every [`StoreTransport::hold`] call made on it, from any
    /// number of tasks at once: what it keeps is opened on the first call and reused after, so a
    /// build that checks paths at many points pays for one hold, not one per check. it's the
    /// transport's own type, so only the transport that opened a hold can grow it.
    type Hold: Default + fmt::Debug + Send + Sync;

    fn trust(&self) -> impl Future<Output = Result<Trust, TransportError>> + Send;

    /// opens what the store keeps for a build's operations, so the first of them doesn't wait
    /// for it. a store opens nothing before this or its first operation, and once opened, this
    /// does nothing.
    fn open(&self) -> impl Future<Output = Result<(), TransportError>> + Send;

    /// the client's Nix configuration, which every build this store's daemon runs on this
    /// machine is told; see [`ClientOptions`]. read each time it's asked for, so a caller that
    /// needs it more than once keeps it.
    fn options(&self) -> impl Future<Output = Result<ClientOptions, TransportError>> + Send;

    /// whether the daemon builds on this machine, whose cores are then the ones a build told its
    /// cores runs on. a daemon reached over `ssh-ng` builds on a machine of its own.
    fn local(&self) -> bool;

    /// how many operations the store runs at once, none when it runs any number: a caller whose
    /// operations hold a place for long, as builds that download do, takes only part of them so
    /// the rest stay free for everything else.
    fn operations(&self) -> Option<NonZeroUsize>;

    /// the store's paths and its indirect roots' registrations as this machine's files, when
    /// they're there to read without asking the daemon; see [`LocalRoots`].
    fn local_roots(&self) -> Option<LocalRoots>;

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
    /// input order. told, every target builds at once, each told the cores it may use in its
    /// `NIX_BUILD_CORES`, which the daemon sets and the derivation never names, so the caller, not
    /// the daemon's own `cores` and `max-jobs`, bounds what its builds use together; every other
    /// setting the daemon is told is the client configuration's, as [`ClientOptions`] says.
    /// untold, the daemon's own settings decide, whatever an earlier build was told.
    fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> impl Future<Output = Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError>> + Send;

    /// builds each target, whose outputs are all valid, again, and says whether its bytes are the
    /// ones its valid outputs hold, in input order: the daemon's check mode, which keeps the valid
    /// outputs whatever the rebuild gives. a target that fails to build fails the call, as
    /// [`StoreTransport::build`] does.
    fn check(
        &self,
        targets: &[BuildTarget],
    ) -> impl Future<Output = Result<Vec<bool>, TransportError>> + Send;

    /// adds `paths` to `hold`, then says which of them are valid. the order is what makes the
    /// answer safe to act on: a collection already running sees the hold before the check, so a
    /// path found valid stays valid until the hold is dropped. a path that isn't valid yet is held
    /// once it's added. use this, not [`StoreTransport::query_valid`], wherever the answer decides
    /// what's reused, named or rooted.
    fn hold(
        &self,
        hold: &Self::Hold,
        paths: &[StorePath],
    ) -> impl Future<Output = Result<BTreeSet<StorePath>, TransportError>> + Send;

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
