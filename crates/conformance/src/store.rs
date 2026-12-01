//! one store type over both transports, so the engine's whole build is compiled once for the
//! harness's raw stores and once under each wrapper, not once per transport: each operation still
//! runs on the transport the run chose. a build instantiated per transport was the conformance
//! binary's longest codegen unit, the gate's one-core stretch.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use shikumi_derivation::{OutputName, StoreDerivation, StorePath};
use shikumi_transport::{
    BuildTarget, CliHold, CliStore, ClientOptions, GcRoot, LocalRoots, NarReader, PathInfo,
    SourceNar, StoreTransport, Told, TransportError, Trust, WorkerHold, WorkerStore,
};

/// the transport a run chose.
#[derive(Debug)]
pub(crate) enum Store {
    Worker(WorkerStore),
    Cli(CliStore),
}

/// a hold on whichever transport the store is: each operation uses its own transport's, and the
/// other stays empty.
#[derive(Debug, Default)]
pub(crate) struct Held {
    worker: WorkerHold,
    cli: CliHold,
}

impl Store {
    /// the worker store, for what only it has, such as its connections' watch and its close.
    pub(crate) fn worker(&self) -> Option<&WorkerStore> {
        match self {
            Self::Worker(store) => Some(store),
            Self::Cli(_) => None,
        }
    }

    /// closes the worker store's connections; the CLI holds none between invocations.
    pub(crate) async fn close(self) -> Result<(), TransportError> {
        match self {
            Self::Worker(store) => store.close().await,
            Self::Cli(_) => Ok(()),
        }
    }
}

impl StoreTransport for Store {
    type Hold = Held;

    async fn trust(&self) -> Result<Trust, TransportError> {
        match self {
            Self::Worker(store) => store.trust().await,
            Self::Cli(store) => store.trust().await,
        }
    }

    async fn open(&self) -> Result<(), TransportError> {
        match self {
            Self::Worker(store) => store.open().await,
            Self::Cli(store) => store.open().await,
        }
    }

    async fn options(&self) -> Result<ClientOptions, TransportError> {
        match self {
            Self::Worker(store) => store.options().await,
            Self::Cli(store) => store.options().await,
        }
    }

    fn local(&self) -> bool {
        match self {
            Self::Worker(store) => store.local(),
            Self::Cli(store) => store.local(),
        }
    }

    fn operations(&self) -> Option<NonZeroUsize> {
        match self {
            Self::Worker(store) => store.operations(),
            Self::Cli(store) => store.operations(),
        }
    }

    fn local_roots(&self) -> Option<LocalRoots> {
        match self {
            Self::Worker(store) => store.local_roots(),
            Self::Cli(store) => store.local_roots(),
        }
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        match self {
            Self::Worker(store) => store.add_derivations(derivations).await,
            Self::Cli(store) => store.add_derivations(derivations).await,
        }
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        match self {
            Self::Worker(store) => store.add_sources(sources).await,
            Self::Cli(store) => store.add_sources(sources).await,
        }
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
        match self {
            Self::Worker(store) => store.build(targets, told).await,
            Self::Cli(store) => store.build(targets, told).await,
        }
    }

    async fn check(&self, targets: &[BuildTarget]) -> Result<Vec<bool>, TransportError> {
        match self {
            Self::Worker(store) => store.check(targets).await,
            Self::Cli(store) => store.check(targets).await,
        }
    }

    async fn hold(
        &self,
        hold: &Held,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        match self {
            Self::Worker(store) => store.hold(&hold.worker, paths).await,
            Self::Cli(store) => store.hold(&hold.cli, paths).await,
        }
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        match self {
            Self::Worker(store) => store.query_valid(paths).await,
            Self::Cli(store) => store.query_valid(paths).await,
        }
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        match self {
            Self::Worker(store) => store.query_path_info(paths).await,
            Self::Cli(store) => store.query_path_info(paths).await,
        }
    }

    fn read_nar(&self, info: &PathInfo) -> NarReader {
        match self {
            Self::Worker(store) => store.read_nar(info),
            Self::Cli(store) => store.read_nar(info),
        }
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        match self {
            Self::Worker(store) => store.add_roots(roots).await,
            Self::Cli(store) => store.add_roots(roots).await,
        }
    }
}
