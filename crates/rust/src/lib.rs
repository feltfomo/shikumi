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

mod build;
pub mod cli;
mod lock;
mod metadata;
mod plan;
mod project;
mod reads;
mod scan;
mod source;
mod unit_graph;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_trace::Trace;
use shikumi_transport::{StoreTransport, TransportError};

pub use build::{Built, Report, Request, Seeding, Unseeded, build, sessions_dir};
pub use plan::{Executable, HostVariable, RustFamily, RustPlan};
pub use project::rust_project;
pub use source::source_bytes;

/// the store paths a Rust build runs, and the host program that resolves its graph.
#[derive(Debug, Clone)]
pub struct Toolchain {
    /// a rustc that runs on its own, at `bin/rustc`, with its standard library beside it.
    pub rustc: StorePath,
    /// a C compiler driver, at `bin/cc`, which rustc links with and build scripts compile with.
    pub cc: StorePath,
    /// the binary tools beside it, `ar` among them, at `bin/`.
    pub bintools: StorePath,
    /// the wild linker, wrapped for the store as `bin/wild`, which every link uses where it's
    /// given: Linux, the one system wild links for.
    pub wild: Option<StorePath>,
    /// Shikumi's Rust builder, at `bin/shikumi-rust-builder`.
    pub builder: StorePath,
    /// curl, at `bin/curl`, and a CA bundle at `etc/ssl/certs/ca-bundle.crt`, for registry
    /// crates.
    pub curl: StorePath,
    pub cacert: StorePath,
    /// GNU tar at `bin/tar` and gzip at `bin/gzip`, which unpack a registry crate.
    pub tar: StorePath,
    pub gzip: StorePath,
    /// the standard library's sources, which rust-project.json points an editor at. no unit reads
    /// them.
    pub library_source: StorePath,
    /// the `cargo` that resolves the workspace on this machine. it never builds anything.
    pub cargo: PathBuf,
    /// the Nix system the units build for.
    pub system: String,
}

shikumi_contract::closed_set! {
    /// which of a workspace's targets a build makes. each is named after Cargo's selection and
    /// planned from the Cargo command that builds the same set, which is also the command a
    /// benchmark's Cargo baseline runs, so a comparison is always like for like.
    Selection {
        Default = "default": "what `cargo build` builds: libraries, binaries, build scripts and proc macros",
        Tests = "tests": "what `cargo test --no-run` builds: the default targets, examples, and every test harness",
        AllTargets = "all-targets": "what `cargo build --all-targets` builds: every target, with tests and benches as harnesses",
    }
}

impl Selection {
    /// the Cargo subcommand and flags that build the selection.
    pub fn cargo(self) -> &'static [&'static str] {
        match self {
            Self::Default => &["build"],
            Self::Tests => &["test", "--no-run"],
            Self::AllTargets => &["build", "--all-targets"],
        }
    }
}

/// the variable that names the toolchain directory, which the flake's `shikumi` package and dev
/// shell set.
pub const TOOLCHAIN_VARIABLE: &str = "SHIKUMI_RUST_TOOLCHAIN";

/// the names in a toolchain directory, each a link to its tool's store path. the flake's
/// `rust-toolchain` package links exactly these, and the `shikumi` package and the tests name it.
pub const TOOLCHAIN_LINKS: [&str; 10] = [
    "rustc", "cc", "bintools", "builder", "curl", "cacert", "tar", "gzip", "rust-src", "cargo",
];

/// the name of the toolchain directory's link to the wild linker, which the flake makes only on
/// Linux.
pub const WILD_LINK: &str = "wild";

impl Toolchain {
    /// the toolchain a directory of [`TOOLCHAIN_LINKS`] names, building for this machine's system.
    /// `cargo` is the store path whose `bin/cargo` resolves the workspace.
    pub fn from_links(root: &Path, dir: &StoreDir) -> Result<Self, RustError> {
        let mut paths = Vec::with_capacity(TOOLCHAIN_LINKS.len());
        // in the list's order, so a toolchain missing several links is refused for its first.
        for name in TOOLCHAIN_LINKS {
            let link = root.join(name);
            let target = std::fs::read_link(&link).map_err(RustError::io(&link))?;
            paths.push(dir.parse(&target.to_string_lossy()).map_err(|error| {
                RustError::Toolchain(format!(
                    "{} isn't a link into the store: {error}",
                    link.display()
                ))
            })?);
        }
        let [
            rustc,
            cc,
            bintools,
            builder,
            curl,
            cacert,
            tar,
            gzip,
            library_source,
            cargo,
        ]: [StorePath; TOOLCHAIN_LINKS.len()] =
            paths.try_into().expect("one path was read per link");
        let link = root.join(WILD_LINK);
        let wild = match std::fs::read_link(&link) {
            Ok(target) => Some(dir.parse(&target.to_string_lossy()).map_err(|error| {
                RustError::Toolchain(format!(
                    "{} isn't a link into the store: {error}",
                    link.display()
                ))
            })?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(RustError::io(&link)(error)),
        };
        Ok(Self {
            rustc,
            cc,
            bintools,
            wild,
            builder,
            curl,
            cacert,
            tar,
            gzip,
            library_source,
            cargo: PathBuf::from(dir.display(&cargo)).join("bin/cargo"),
            system: shikumi_derivation::system(),
        })
    }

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
    /// the toolchain directory isn't one [`Toolchain::from_links`] reads.
    Toolchain(String),
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    Transport(TransportError),
    Action(shikumi_action::ActionError),
    Store(String),
    /// the per-user state database.
    State(shikumi_state::StateError),
    Engine(shikumi_engine::EngineError),
    /// a build's trace couldn't be finished.
    Trace(String),
    /// the process couldn't start what a build runs on: its thread pool or its async runtime.
    Start(String),
    /// the build stopped at Ctrl-C.
    Interrupted,
    /// what a build made couldn't be printed.
    Print(std::io::Error),
}

impl fmt::Display for RustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tool { tool, detail } => write!(f, "{tool}: {detail}"),
            Self::Lock(detail) => write!(f, "Cargo.lock: {detail}"),
            Self::Workspace(detail) => f.write_str(detail),
            Self::Toolchain(detail) => write!(f, "the Rust toolchain: {detail}"),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Transport(error) => error.fmt(f),
            Self::Action(error) => error.fmt(f),
            Self::Store(detail) => f.write_str(detail),
            Self::State(error) => error.fmt(f),
            Self::Engine(error) => error.fmt(f),
            Self::Trace(detail) => write!(f, "the build's trace: {detail}"),
            Self::Start(detail) => f.write_str(detail),
            Self::Interrupted => f.write_str("interrupted"),
            Self::Print(error) => write!(f, "printing the build's executables: {error}"),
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

/// the workspace at `manifest` as a plan of the units the selection's Cargo command would build: its graph from Cargo, its registry crates fetched and held in `hold`, and its own
/// packages' sources added to the store and held there too, so the plan's inputs stay valid until
/// the caller drops the hold. putting sources in the store is timed in `trace`; asking Cargo for
/// the graph is no step a trace names, so it's the build's uncovered time.
pub async fn plan<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    dir: &StoreDir,
    toolchain: &Toolchain,
    manifest: &Path,
    selection: Selection,
    hold: &T::Hold,
    trace: &Trace,
) -> Result<RustPlan, RustError> {
    let asked = ask(dir, toolchain, manifest, selection).await?;
    prepare(store, dir, toolchain, asked, hold, trace).await
}

/// what Cargo and the compiler say of a workspace, which needs no store, so a command can ask it
/// while it connects.
#[derive(Debug)]
pub(crate) struct Asked {
    host: Host,
    metadata: metadata::Metadata,
    graph: unit_graph::UnitGraph,
    lock: lock::Lock,
}

/// asks Cargo for the workspace's packages and the selection's units, and reads its lock.
pub(crate) async fn ask(
    dir: &StoreDir,
    toolchain: &Toolchain,
    manifest: &Path,
    selection: Selection,
) -> Result<Asked, RustError> {
    // each of the three is a process of its own that needs nothing another says, so planning
    // waits for the slowest rather than their sum.
    let (host, metadata, graph) = tokio::try_join!(
        Host::probe(dir, toolchain),
        metadata::load(&toolchain.cargo, manifest),
        unit_graph::load(toolchain, dir, manifest, selection),
    )?;
    let lock_path = metadata.workspace_root.join("Cargo.lock");
    let lock = lock::Lock::parse(
        &tokio::fs::read_to_string(&lock_path)
            .await
            .map_err(RustError::io(&lock_path))?,
    )?;
    Ok(Asked {
        host,
        metadata,
        graph,
        lock,
    })
}

/// the plan of what `asked` found, with its sources in the store, as [`plan`] says.
pub(crate) async fn prepare<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    dir: &StoreDir,
    toolchain: &Toolchain,
    asked: Asked,
    hold: &T::Hold,
    trace: &Trace,
) -> Result<RustPlan, RustError> {
    let Asked {
        host,
        metadata,
        graph,
        lock,
    } = asked;
    let wanted: std::collections::BTreeSet<&str> = graph
        .units
        .iter()
        .map(|unit| unit.pkg_id.as_str())
        .collect();
    let context = source::Context {
        store: store.as_ref(),
        dir,
        hold,
        trace,
    };
    let sources = source::prepare(&context, toolchain, &metadata, &wanted, &lock).await?;
    RustPlan::new(dir, toolchain.clone(), host, &metadata, &graph, sources)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    // the flake links the toolchain's tools by name and this crate reads them by name, so the two
    // lists are held equal here: a tool the flake adds or drops fails this until both agree.
    #[test]
    fn the_flakes_toolchain_links_exactly_the_names_read_here() {
        let root = std::env::var_os(TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let linked: BTreeSet<String> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "closure")
            .collect();
        let read: BTreeSet<String> = TOOLCHAIN_LINKS
            .iter()
            .chain(cfg!(target_os = "linux").then_some(&WILD_LINK))
            .map(|&name| name.to_owned())
            .collect();
        assert_eq!(linked, read);
        Toolchain::from_links(Path::new(&root), &StoreDir::default()).unwrap();
    }

    #[test]
    fn a_toolchain_without_one_of_its_links_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let error = Toolchain::from_links(root.path(), &StoreDir::default()).unwrap_err();
        let missing = root.path().join("rustc").display().to_string();
        assert!(error.to_string().starts_with(&missing), "{error}");
    }
}
