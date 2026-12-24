//! the Rust backend: a Cargo workspace becomes the engine's units, as
//! docs/architecture/rust-backend.md says.
//!
//! every unit runs [`shikumi_rust_builder`]'s program, whichever executor runs it, so both give
//! the same bytes from the same command.

mod ask;
mod build;
pub mod cli;
mod closure;
mod crate_id;
mod form;
mod lints;
mod lock;
mod manifests;
mod metadata;
mod plan;
mod project;
mod reads;
mod rustflags;
mod scan;
mod source;
mod unit_graph;

use serde::{Deserialize, Serialize};
use shikumi_derivation::{StoreDir, StorePath};
use shikumi_engine::Choice;
use shikumi_trace::{Release, SpanId, Trace};
use shikumi_transport::TransportError;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use ask::{Caller, InputKind, Missed, Planned, Unkeyed};
pub use build::{
    Built, OwnerTrace, Report, Request, Seeding, Unseeded, build, owner_log, sessions_of,
};
pub use closure::CLOSURE;
pub use plan::{Executable, HostVariable, RustFamily, RustPlan};
pub use project::{place_proc_macros, rust_project};
pub use shikumi_stat::Machine;
pub use source::{download, source_bytes};

/// the store paths a Rust build runs, and the host program that resolves its graph.
#[derive(Debug, Clone)]
pub struct Toolchain {
    /// a rustc that runs on its own, at `bin/rustc`, with its standard library beside it.
    pub rustc: StorePath,
    /// a C compiler driver, at `bin/cc`, which rustc links with and build scripts compile with.
    pub cc: StorePath,
    /// the binary tools beside it, `ar` among them, at `bin/`.
    pub bintools: StorePath,
    /// LLVM's lld, wrapped for the store as `bin/ld.lld`. every link uses it where it's given,
    /// which is Linux.
    pub lld: Option<StorePath>,
    /// the rpath lld's wrapper gives a link that names no library of its own, from the toolchain's
    /// [`LINK_RPATH`] file, which the flake makes beside [`LLD_LINK`].
    pub link_rpath: Option<shikumi_rust_builder::Rpath>,
    /// the arguments every link with this toolchain takes beside the linker's, from the
    /// toolchain's [`LINK_ARGS`] file.
    pub link_args: Vec<String>,
    /// Shikumi's Rust builder, at `bin/shikumi-rust-builder`.
    pub builder: StorePath,
    /// the program every derivation starts with, at `bin/shikumi-witness`. no unit reads it.
    pub witness: StorePath,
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
    /// the store paths of every tool a unit runs or reads.
    pub paths: Vec<StorePath>,
    /// what each path the tools reach refers to, from the toolchain's [`CLOSURE`] file.
    pub references: Arc<BTreeMap<StorePath, BTreeSet<StorePath>>>,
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
pub const TOOLCHAIN_LINKS: [&str; 11] = [
    "rustc", "cc", "bintools", "builder", "witness", "curl", "cacert", "tar", "gzip", "rust-src",
    "cargo",
];

/// the name of the toolchain directory's link to lld, which the flake makes only on Linux.
pub const LLD_LINK: &str = "lld";

/// the toolchain directory's file beside [`LLD_LINK`]: its first line names the variable that
/// turns lld's wrapper's rpath search off, and each line after it a directory of the rpath the
/// wrapper gives a link that names no library of its own, in order. the flake reads both from a
/// probe link of each shape Shikumi links, and refuses a toolchain whose shapes disagree.
pub const LINK_RPATH: &str = "link-rpath";

/// the toolchain directory's file beside [`LINK_RPATH`]: the rustc arguments every link with the
/// toolchain takes beside the linker's, one per line, as the flake's probe decided and linked with.
pub const LINK_ARGS: &str = "link-args";

/// reads a toolchain's [`LINK_ARGS`] file. a toolchain without one takes none.
fn link_args(path: &Path) -> Result<Vec<String>, RustError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(RustError::io(path)(error)),
    }
}

/// reads a toolchain's [`LINK_RPATH`] file. it's none for a toolchain without one, whose links keep
/// the wrapper's own search. the bench reads every candidate's toolchain, one an older tree built
/// among them.
fn link_rpath(path: &Path) -> Result<Option<shikumi_rust_builder::Rpath>, RustError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(RustError::io(path)(error)),
    };
    let mut lines = text.lines();
    let switch = lines.next().unwrap_or("").to_owned();
    let dirs: Vec<String> = lines.map(str::to_owned).collect();
    if switch.is_empty() || dirs.is_empty() || dirs.iter().any(|dir| !dir.starts_with('/')) {
        return Err(RustError::Toolchain(format!(
            "{} doesn't name a variable and then the rpath's absolute directories, a line each",
            path.display()
        )));
    }
    Ok(Some(shikumi_rust_builder::Rpath { switch, dirs }))
}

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
            witness,
            curl,
            cacert,
            tar,
            gzip,
            library_source,
            cargo,
        ]: [StorePath; TOOLCHAIN_LINKS.len()] =
            paths.try_into().expect("one path was read per link");
        let link = root.join(LLD_LINK);
        let lld = match std::fs::read_link(&link) {
            Ok(target) => Some(dir.parse(&target.to_string_lossy()).map_err(|error| {
                RustError::Toolchain(format!(
                    "{} isn't a link into the store: {error}",
                    link.display()
                ))
            })?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(RustError::io(&link)(error)),
        };
        let (link_rpath, link_args) = match lld {
            Some(_) => (
                link_rpath(&root.join(LINK_RPATH))?,
                link_args(&root.join(LINK_ARGS))?,
            ),
            None => (None, Vec::new()),
        };
        let references = Arc::new(closure::read(root, dir)?);
        let units_read = [
            &rustc, &cc, &bintools, &builder, &curl, &cacert, &tar, &gzip,
        ];
        let paths = units_read.into_iter().chain(&lld).cloned().collect();
        Ok(Self {
            rustc,
            cc,
            bintools,
            lld,
            link_rpath,
            link_args,
            builder,
            witness,
            curl,
            cacert,
            tar,
            gzip,
            library_source,
            cargo: PathBuf::from(dir.display(&cargo)).join("bin/cargo"),
            system: shikumi_derivation::system(),
            paths,
            references,
        })
    }

    pub fn rustc_program(&self, dir: &StoreDir) -> String {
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
    /// the build failed for want of open descriptors, at the limit it ran at.
    RanOut {
        error: Box<RustError>,
        limit: shikumi_descriptors::RanOut,
    },
    /// the build failed, and its trace failed too: it broke the trace's rules, or couldn't be
    /// written.
    BothFailed {
        error: Box<RustError>,
        trace: Box<RustError>,
    },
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
            Self::RanOut { error, limit } => write!(f, "{error}\n{limit}"),
            Self::BothFailed { error, trace } => write!(f, "{error}\n{trace}"),
        }
    }
}

impl RustError {
    /// the errno of the build's own system call that failed, where the error is one. a tool or a
    /// unit's program that failed isn't, whatever it printed.
    pub fn os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. } | Self::Print(source) => source.raw_os_error(),
            Self::Engine(error) => error.os_error(),
            Self::Transport(error) => error.raw_os_error(),
            Self::RanOut { error, .. } | Self::BothFailed { error, .. } => error.os_error(),
            Self::Tool { .. }
            | Self::Lock(_)
            | Self::Workspace(_)
            | Self::Toolchain(_)
            | Self::Action(_)
            | Self::Store(_)
            | Self::State(_)
            | Self::Trace(_)
            | Self::Start(_)
            | Self::Interrupted => None,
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
    /// `rustc --print cfg` with `rustflags`, as name and value.
    pub(crate) cfg: Vec<(String, Option<String>)>,
    /// the flags every unit's rustc takes from the Cargo configs inside the workspace's
    /// repository, as [`rustflags::Configs::flags`] gives them.
    pub(crate) rustflags: Vec<String>,
}

/// what makes rustc print another version than its own (`rustc_driver_impl/src/lib.rs`, the same
/// at 1.99.0 and 1.100.0).
pub(crate) const VERSION_OVERRIDE: &str = "RUSTC_OVERRIDE_VERSION_STRING";

impl Host {
    /// the version string rustc hashes into every crate's id. it's the first line `rustc -vV`
    /// prints, after `rustc ` (`version_at_macro_invocation`, `rustc_driver_impl/src/lib.rs`, the
    /// same at 1.99.0 and 1.100.0). a build of the same release by someone else prints another.
    pub(crate) fn crate_id_version(&self) -> Result<&str, RustError> {
        self.version
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("rustc "))
            .ok_or_else(|| {
                RustError::Toolchain(format!(
                    "`rustc -vV` didn't start with its version: {}",
                    self.version
                ))
            })
    }

    /// what the toolchain's rustc prints for `-vV`, and for `--print cfg` with the flags `configs`
    /// give it, with those flags. [`Host::read`] reads it and the plan cache keeps it.
    ///
    /// a `cfg(...)` table applies by the cfg the flags print, so the flags and the cfg decide each
    /// other. they're settled as Cargo 1.99.0 and 1.100.0 settle them (`target_info.rs`,
    /// `TargetInfo::new`), with one more print when the cfg tables changed the flags.
    async fn probe(
        dir: &StoreDir,
        toolchain: &Toolchain,
        caller: &ask::Caller,
        configs: &rustflags::Configs,
    ) -> Result<Probed, RustError> {
        let rustc = toolchain.rustc_program(dir);
        let run = |args: Vec<String>| {
            let rustc = rustc.clone();
            async move {
                // the variable changes the version rustc prints and never the one it hashes into
                // a crate's id, and no unit's rustc sees the caller's environment.
                let mut command = caller.command(Path::new(&rustc));
                command.env_remove(VERSION_OVERRIDE).args(&args);
                let output =
                    shikumi_parallel::process::output(command)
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
        let printing = |flags: &[String]| {
            run(["--print", "cfg"]
                .into_iter()
                .map(str::to_owned)
                .chain(flags.iter().cloned())
                .collect())
        };
        let version = run(vec!["-vV".to_owned()]).await?;
        let triple = triple_of(&version)?;
        let mut rustflags = configs.flags(&triple, None)?;
        let mut cfg = printing(&rustflags).await?;
        let again = configs.flags(&triple, Some(&cfg_of(&cfg)))?;
        if again != rustflags {
            rustflags = again;
            cfg = printing(&rustflags).await?;
        }
        Ok(Probed {
            version,
            cfg,
            rustflags,
        })
    }

    /// the host as what [`Host::probe`] printed says, with the flags it printed the cfg with.
    fn read(probed: Probed) -> Result<Self, RustError> {
        Ok(Self {
            triple: triple_of(&probed.version)?,
            cfg: cfg_of(&probed.cfg),
            version: probed.version,
            rustflags: probed.rustflags,
        })
    }
}

/// what [`Host::probe`] gives: `rustc -vV` and `rustc --print cfg` as printed, and the flags the
/// cfg was printed with, which every unit's rustc takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Probed {
    pub(crate) version: String,
    pub(crate) cfg: String,
    pub(crate) rustflags: Vec<String>,
}

/// the host triple `rustc -vV` names.
fn triple_of(version: &str) -> Result<String, RustError> {
    version
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .map(str::to_owned)
        .ok_or_else(|| RustError::Tool {
            tool: "rustc".to_owned(),
            detail: "`rustc -vV` named no host".to_owned(),
        })
}

/// `rustc --print cfg` as names and values.
fn cfg_of(cfg: &str) -> Vec<(String, Option<String>)> {
    cfg.lines()
        .map(|line| match line.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.trim_matches('"').to_owned())),
            None => (line.to_owned(), None),
        })
        .collect()
}

/// the workspace at `manifest` as a plan of the units the selection's Cargo command would build.
/// the graph comes from Cargo, or from the plan cache when nothing Cargo's planning reads has
/// changed. its packages' sources are scanned, at the store paths they'll have once the engine
/// adds them.
///
/// asking is timed in `trace` as planning, and scanning as the source scan. `choice` is the
/// executor the plan's build asks for, which decides whether its sources are kept as trees. Cargo
/// runs where `caller` says, with its environment. the source caches vouch for `boot`, as the
/// binary made it.
pub async fn plan(
    dir: &StoreDir,
    toolchain: &Toolchain,
    manifest: &Path,
    selection: Selection,
    choice: Choice,
    caller: &Caller,
    (trace, boot): (&Trace, &shikumi_stat::Boot),
) -> Result<RustPlan, RustError> {
    let asking = Asking {
        manifest,
        selection,
        choice,
    };
    let made = make(dir, toolchain, &asking, caller, (trace, boot)).await?;
    Ok(made.plan)
}

/// what a plan is asked for: the workspace's manifest, the selection, and the executor its
/// build asks for.
#[derive(Debug)]
pub(crate) struct Asking<'a> {
    pub(crate) manifest: &'a Path,
    pub(crate) selection: Selection,
    pub(crate) choice: Choice,
}

/// a plan, how it was come by, and the span that finished it, which releases whatever needs it.
#[derive(Debug)]
pub(crate) struct Made {
    pub(crate) plan: RustPlan,
    pub(crate) planned: Planned,
    pub(crate) span: Option<SpanId>,
}

/// [`plan`] for `caller`, its source caches vouching for `boot`. none of it needs the store.
pub(crate) async fn make(
    dir: &StoreDir,
    toolchain: &Toolchain,
    asking: &Asking<'_>,
    caller: &ask::Caller,
    (trace, boot): (&Trace, &shikumi_stat::Boot),
) -> Result<Made, RustError> {
    let (asked, planned, planning) = ask::ask(
        dir,
        toolchain,
        asking.manifest,
        asking.selection,
        caller,
        trace,
    )
    .await?;
    let wanted = source::Wants {
        packages: asked
            .graph
            .units
            .iter()
            .map(|unit| unit.pkg_id.as_str())
            .collect(),
        trees: asking.choice.may_run_owned(),
    };
    let (sources, scanned) = source::scan(
        dir,
        toolchain,
        &asked.metadata,
        &wanted,
        &asked.lock,
        source::Told {
            released: &[Release::after(planning)],
            trace,
            boot,
        },
    )
    .await?;
    let (dir, toolchain) = (dir.clone(), toolchain.clone());
    let (plan, span) = trace
        .time_async(
            shikumi_trace::Step::Planning,
            None,
            &[Release::after(scanned)],
            shikumi_parallel::run(move || {
                RustPlan::new(&dir, toolchain, asked, sources.sources(), sources.inputs())
            }),
        )
        .await;
    Ok(Made {
        plan: plan?,
        planned,
        span,
    })
}

#[cfg(test)]
mod tests {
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
            .collect();
        let read: BTreeSet<String> = TOOLCHAIN_LINKS
            .iter()
            .chain(cfg!(target_os = "linux").then_some(&LLD_LINK))
            .chain(cfg!(target_os = "linux").then_some(&LINK_RPATH))
            .chain(cfg!(target_os = "linux").then_some(&LINK_ARGS))
            .chain([&CLOSURE])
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

    // the bench reads every candidate's toolchain, and an older tree's has lld but no link-rpath.
    // it's read with none, so its links keep the wrapper's own search. a link-rpath that doesn't
    // name a variable and then absolute directories is refused, never read as no rpath.
    #[test]
    fn a_toolchain_with_no_link_rpath_reads_with_none_and_a_malformed_one_is_refused() {
        let real = std::env::var_os(TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let real = Path::new(&real);
        if !real.join(LLD_LINK).exists() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        for name in TOOLCHAIN_LINKS.iter().chain(&[LLD_LINK]) {
            let target = std::fs::read_link(real.join(name)).unwrap();
            std::os::unix::fs::symlink(target, root.path().join(name)).unwrap();
        }
        std::fs::copy(real.join(CLOSURE), root.path().join(CLOSURE)).unwrap();
        let older = Toolchain::from_links(root.path(), &StoreDir::default()).unwrap();
        assert!(older.lld.is_some() && older.link_rpath.is_none());
        std::fs::write(
            root.path().join(LINK_RPATH),
            "NIX_DONT_SET_RPATH_x\nrelative/lib\n",
        )
        .unwrap();
        assert!(Toolchain::from_links(root.path(), &StoreDir::default()).is_err());
    }

    // the capability page's table of selections is the users' copy of `Selection::cargo`: each
    // row names its selection's command, so a command changed here fails until the page follows.
    #[test]
    fn the_capability_page_names_each_selection_s_cargo_command() {
        let page = include_str!("../../../docs/capabilities/rust-backend.md");
        let rows: Vec<&str> = page
            .lines()
            .skip_while(|line| !line.starts_with("| Selection |"))
            .skip(2)
            .take_while(|line| line.starts_with('|'))
            .collect();
        assert_eq!(rows.len(), Selection::ALL.len(), "{rows:?}");
        for &selection in Selection::ALL {
            let label = match selection {
                Selection::Default => "default".to_owned(),
                other => format!("`--{}`", other.as_str()),
            };
            let row = rows
                .iter()
                .find(|row| row.starts_with(&format!("| {label} |")))
                .unwrap_or_else(|| panic!("no row for {label} in {rows:?}"));
            let command = format!("`cargo {}`", selection.cargo().join(" "));
            assert!(
                row.contains(&command),
                "{label}'s row doesn't name {command}: {row}"
            );
        }
    }
}
