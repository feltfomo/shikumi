//! the Rust backend: a Cargo workspace becomes the engine's units. `cargo metadata` gives the
//! crate graph and resolved features, `Cargo.lock` the registry checksums; registry crates are
//! fetched as fixed-output derivations and unpacked as units, and the workspace's own packages are
//! added to the store by content. each library crate is a metadata unit and a codegen unit,
//! which the owned sandbox runs as one process; build scripts, proc macros, binaries and tests
//! are units of their own. how the units fit together is in docs/explanation/architecture.md,
//! under Language backends.
//!
//! every unit runs [`shikumi_rust_builder`]'s program, whichever executor runs it, so both give
//! the same bytes from the same command.

mod lock;
mod metadata;
mod plan;
mod project;
mod source;
mod unit_graph;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_transport::{StoreTransport, TransportError};

pub use plan::RustPlan;
pub use project::rust_project;

/// the store paths a Rust build runs, and the host program that resolves its graph.
#[derive(Debug, Clone)]
pub struct Toolchain {
    /// a rustc that runs on its own, at `bin/rustc`, with its standard library beside it.
    pub rustc: StorePath,
    /// a C compiler driver, at `bin/cc`, which rustc links with and build scripts compile with.
    pub cc: StorePath,
    /// the binary tools beside it, `ar` among them, at `bin/`.
    pub bintools: StorePath,
    /// Shikumi's Rust builder, at `bin/shikumi-rust-builder`.
    pub builder: StorePath,
    /// curl, at `bin/curl`, and a CA bundle at `etc/ssl/certs/ca-bundle.crt`, for registry
    /// crates.
    pub curl: StorePath,
    pub cacert: StorePath,
    /// GNU tar at `bin/tar` and gzip at `bin/gzip`, which unpack a registry crate.
    pub tar: StorePath,
    pub gzip: StorePath,
    /// the `cargo` that resolves the workspace on this machine. it never builds anything.
    pub cargo: PathBuf,
    /// the Nix system the units build for.
    pub system: String,
}

impl Toolchain {
    pub(crate) fn rustc_program(&self, dir: &StoreDir) -> String {
        format!("{}/bin/rustc", dir.display(&self.rustc))
    }

    pub(crate) fn cc_program(&self, dir: &StoreDir) -> String {
        format!("{}/bin/cc", dir.display(&self.cc))
    }

    pub(crate) fn builder_program(&self, dir: &StoreDir) -> String {
        format!("{}/{BUILDER}", dir.display(&self.builder))
    }
}

/// the builder's program inside its package.
pub(crate) const BUILDER: &str = "bin/shikumi-rust-builder";

#[derive(Debug)]
pub enum RustError {
    /// a tool the backend runs on this machine failed.
    Tool {
        tool: String,
        detail: String,
    },
    Lock(String),
    /// the workspace has something the backend can't build.
    Workspace(String),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Transport(TransportError),
    Action(shikumi_action::ActionError),
    Store(String),
}

impl fmt::Display for RustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tool { tool, detail } => write!(f, "{tool}: {detail}"),
            Self::Lock(detail) => write!(f, "Cargo.lock: {detail}"),
            Self::Workspace(detail) => f.write_str(detail),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Transport(error) => error.fmt(f),
            Self::Action(error) => error.fmt(f),
            Self::Store(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for RustError {}

impl From<TransportError> for RustError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<shikumi_action::ActionError> for RustError {
    fn from(error: shikumi_action::ActionError) -> Self {
        Self::Action(error)
    }
}

impl RustError {
    fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self + '_ {
        move |source| Self::Io {
            path: path.to_owned(),
            source,
        }
    }
}

/// what the toolchain's rustc says about the machine it builds for, asked once per plan.
#[derive(Debug, Clone)]
pub(crate) struct Host {
    pub(crate) triple: String,
    /// `rustc -vV` whole, which every crate's `-C metadata` hashes, as Cargo's does.
    pub(crate) version: String,
    /// `rustc --print cfg`, as name and value.
    pub(crate) cfg: Vec<(String, Option<String>)>,
}

impl Host {
    async fn probe(dir: &StoreDir, toolchain: &Toolchain) -> Result<Self, RustError> {
        let rustc = toolchain.rustc_program(dir);
        let run = |args: &'static [&'static str]| {
            let rustc = rustc.clone();
            async move {
                let output = tokio::process::Command::new(&rustc)
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .await
                    .map_err(|source| RustError::Tool {
                        tool: rustc.clone(),
                        detail: source.to_string(),
                    })?;
                if !output.status.success() {
                    return Err(RustError::Tool {
                        tool: format!("{rustc} {}", args.join(" ")),
                        detail: String::from_utf8_lossy(&output.stderr).into_owned(),
                    });
                }
                Ok(String::from_utf8_lossy(&output.stdout).into_owned())
            }
        };
        let (version, cfg) = tokio::try_join!(run(&["-vV"]), run(&["--print", "cfg"]))?;
        let triple = version
            .lines()
            .find_map(|line| line.strip_prefix("host: "))
            .ok_or_else(|| RustError::Tool {
                tool: rustc.clone(),
                detail: "`rustc -vV` named no host".to_owned(),
            })?
            .to_owned();
        let cfg = cfg
            .lines()
            .map(|line| match line.split_once('=') {
                Some((name, value)) => (name.to_owned(), Some(value.trim_matches('"').to_owned())),
                None => (line.to_owned(), None),
            })
            .collect();
        Ok(Self {
            triple,
            version,
            cfg,
        })
    }
}

/// the workspace at `manifest` as a plan of the units `cargo test --no-run --workspace` would
/// build: its graph from Cargo, its registry crates fetched and held in `hold`, and its own
/// packages' sources added to the store and held there too, so the plan's inputs stay valid until
/// the caller drops the hold.
pub async fn plan<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    dir: &StoreDir,
    toolchain: &Toolchain,
    manifest: &Path,
    hold: &T::Hold,
) -> Result<RustPlan, RustError> {
    let host = Host::probe(dir, toolchain).await?;
    let (metadata, graph) = tokio::try_join!(
        metadata::load(&toolchain.cargo, manifest),
        unit_graph::load(toolchain, dir, manifest, unit_graph::Bootstrap::IfRefused),
    )?;
    let lock_path = metadata.workspace_root.join("Cargo.lock");
    let lock = lock::Lock::parse(
        &tokio::fs::read_to_string(&lock_path)
            .await
            .map_err(RustError::io(&lock_path))?,
    )?;
    let wanted: std::collections::BTreeSet<&str> = graph
        .units
        .iter()
        .map(|unit| unit.pkg_id.as_str())
        .collect();
    let sources = source::prepare(
        store.as_ref(),
        dir,
        toolchain,
        &metadata,
        &wanted,
        &lock,
        hold,
    )
    .await?;
    RustPlan::new(dir, toolchain.clone(), host, &metadata, &graph, sources)
}
