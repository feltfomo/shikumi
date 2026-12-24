//! `shikumi-conformance` checks the store paths Shikumi computes, and what it does with them,
//! against a live daemon through one store transport per run: the Nix CLI on the PATH, the
//! daemon's socket, or `ssh-ng`. it's meant to run as an untrusted user, which it checks, so the
//! daemon re-derives every content address it's sent rather than taking it on trust.

mod cases;
mod clock;
mod cutoff;
mod engine;
mod fetch;
mod linking;
mod memory;
mod netzero;
mod owner;
mod probes;
mod push;
mod refusal;
mod registry_listing;
mod roots;
mod rust;
mod settings;
mod stamp;
mod store;
mod unconnected;
mod warm_rmeta;
mod watch;
mod windows;
mod worktree_paths;

use std::fmt;
use std::io::Write;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, ValueEnum};
use shikumi_derivation::{
    DerivationError, NarError, PathError, SelfReference, StoreDir, StoreName,
};
use shikumi_engine::Choice;
use shikumi_outputs::ReaddressError;
use shikumi_push::PushError;
use shikumi_state::{Database, StateError};
use shikumi_transport::{CliStore, Endpoint, StoreTransport, TransportError, WorkerStore};

use crate::store::Store;
use crate::watch::Watched;
use shikumi_conformance::report::{self, Endpoint as ReportedEndpoint, Report};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Transport {
    Cli,
    Socket,
    Ssh,
}

impl Transport {
    fn name(self) -> String {
        self.to_possible_value()
            .expect("no transport is skipped")
            .get_name()
            .to_owned()
    }
}

/// a step a run can leave out, to show the checks that rest on it fail without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Step {
    Readdressing,
    Root,
}

#[derive(Debug, Parser)]
#[command(name = "shikumi-conformance")]
struct Args {
    /// a directory this user can write, for throwaway binary caches and root links.
    #[arg(long)]
    work_dir: PathBuf,
    /// the implementation the run must find, as `<family> <version>`, such as `Lix 2.95.4`.
    #[arg(long)]
    expect: Option<String>,
    /// what the client's Nix configuration sets the options a derivation build tells the daemon
    /// to, as `max-silent-time=<seconds> substitute=<true|false>`, which reading it has to find.
    #[arg(long)]
    expect_options: Option<String>,
    /// the `cores` the daemon's configuration sets, which a derivation's builder sees when it's
    /// told nothing. set apart from what the engine tells, it shows which one a builder saw.
    #[arg(long)]
    expect_daemon_cores: Option<u32>,
    /// alters every value computed for this case, to show the harness fails when a computation
    /// drifts.
    #[arg(long)]
    perturb: Option<String>,
    /// the transport every check goes through.
    #[arg(long, value_enum, default_value_t = Transport::Cli)]
    transport: Transport,
    /// the daemon's socket, for `--transport socket`.
    #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET)]
    socket: PathBuf,
    /// the `ssh` destination whose `nix-daemon --stdio` to talk to, for `--transport ssh`.
    #[arg(long)]
    ssh: Option<String>,
    /// leaves a step out, to show the checks that rest on it fail.
    #[arg(long, value_enum)]
    remove: Option<Step>,
    /// stops once the derivation cases have run, so a planted fault that `--perturb` puts in one
    /// of them fails the run in the time those cases take.
    #[arg(long)]
    cases_only: bool,
    /// ends with a garbage collection over the whole store, which the root case checks against.
    #[arg(long)]
    collect_garbage: bool,
    /// the static busybox the engine's cases run, at `<package>/bin/busybox` in the store.
    #[arg(long)]
    busybox: PathBuf,
    /// the unwrapped rustc the engine's opt-level 0 case compiles with, as its package's path.
    #[arg(long)]
    rustc: PathBuf,
    /// each Rust toolchain directory Shikumi builds with, as the flake makes them. the first is the
    /// one `shikumi build` builds with unless told otherwise. the Rust backend's cases that hold
    /// what a toolchain's rustc does run with each, and the rest with the first.
    #[arg(long, required = true)]
    rust_toolchain: Vec<PathBuf>,
    /// ripgrep's source at the commit the warm-against-fresh case builds, nix/ripgrep.nix's.
    #[arg(long)]
    ripgrep: PathBuf,
    /// that source's registry crates as Cargo's directory source, nix/ripgrep.nix's.
    #[arg(long)]
    ripgrep_vendor: PathBuf,
    /// a directory of links to those crates' `.crate` files in the store, nix/ripgrep.nix's.
    #[arg(long)]
    ripgrep_crates: PathBuf,
    /// what the machine serves as crates.io's download host, a crate and its server's certificate,
    /// nix/conformance.nix's. without it, the sandbox's fetch isn't checked.
    #[arg(long)]
    fetch_served: Option<PathBuf>,
    /// runs only the cases of a daemon set so, through the CLI, which its machine's script has
    /// restarted it as.
    #[arg(long, value_enum, requires = "setting_read")]
    setting: Option<settings::Setting>,
    /// what that daemon reads the setting as, as `nix config show` prints it in its environment.
    #[arg(long)]
    setting_read: Option<String>,
    /// a part of a run this harness starts as a process of its own. it's never given by hand.
    #[arg(long = engine::CHILD, value_enum, hide = true)]
    child: Option<engine::Child>,
}

/// a suffix on every name a run gives a path, so a run in a store an earlier run used adds and
/// builds everything afresh instead of finding it valid.
#[derive(Debug)]
pub(crate) struct Salt(String);

impl Salt {
    pub(crate) fn name(&self, base: &str) -> Result<StoreName, PathError> {
        StoreName::new(format!("{base}-{}", self.0))
    }

    /// the salt of what every run builds alike.
    pub(crate) fn shared() -> Self {
        Self("shared".to_owned())
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug)]
pub(crate) enum HarnessError {
    Usage(String),
    Transport(TransportError),
    Readdress(ReaddressError),
    Derivation(DerivationError),
    Path(PathError),
    Nar(NarError),
    SelfReference(SelfReference),
    State(StateError),
    Push(PushError),
    /// a write to `stream` failed, as one to a full disk does.
    Output {
        stream: &'static str,
        error: std::io::Error,
    },
    /// the marker that says a run in this work directory hasn't finished couldn't be read, written
    /// or removed.
    Marker {
        path: PathBuf,
        error: std::io::Error,
    },
}

impl fmt::Display for HarnessError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
            Self::Transport(error) => write!(f, "store transport: {error}"),
            Self::Readdress(error) => write!(f, "re-addressing: {error}"),
            Self::Derivation(error) => write!(f, "synthesizing a case: {error}"),
            Self::Path(error) => write!(f, "naming a case: {error}"),
            Self::Nar(error) => write!(f, "building a case's tree: {error}"),
            Self::SelfReference(error) => write!(f, "addressing a case: {error}"),
            Self::State(error) => write!(f, "state database: {error}"),
            Self::Push(error) => write!(f, "pushing: {error}"),
            Self::Output { stream, error } => write!(f, "writing {stream}: {error}"),
            Self::Marker { path, error } => {
                write!(f, "the unfinished-run marker {}: {error}", path.display())
            }
        }
    }
}

impl From<TransportError> for HarnessError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<DerivationError> for HarnessError {
    fn from(error: DerivationError) -> Self {
        Self::Derivation(error)
    }
}

impl From<PathError> for HarnessError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<NarError> for HarnessError {
    fn from(error: NarError) -> Self {
        Self::Nar(error)
    }
}

impl From<SelfReference> for HarnessError {
    fn from(error: SelfReference) -> Self {
        Self::SelfReference(error)
    }
}

impl From<StateError> for HarnessError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<PushError> for HarnessError {
    fn from(error: PushError) -> Self {
        Self::Push(error)
    }
}

/// `text` on stdout, where the report goes. a write the disk refuses fails the run rather than
/// panicking, as `print!` would, so the run's own error still reaches stderr.
fn emit(text: &str) -> Result<(), HarnessError> {
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .map_err(|error| HarnessError::Output {
            stream: "stdout",
            error,
        })
}

/// `error` on stderr. a write refused there is left unsaid, since stderr is where a failure is
/// said. the exit code still carries the run's failure.
fn complain(error: &HarnessError) {
    let _ = writeln!(std::io::stderr(), "shikumi-conformance: {error}");
}

/// the file in a run's work directory that says a run started there and hasn't finished, holding
/// that run's transport. a run that stops early leaves it for the next run in that work directory
/// to find.
const UNFINISHED: &str = "unfinished-run";

/// looks for an earlier run's marker in `work_dir`, failing a check if it's there, and leaves this
/// run's in its place.
fn mark(work_dir: &Path, transport: Transport, report: &mut Report) -> Result<(), HarnessError> {
    let path = work_dir.join(UNFINISHED);
    let marker = |error| HarnessError::Marker {
        path: path.clone(),
        error,
    };
    let earlier = match std::fs::read_to_string(&path) {
        Ok(earlier) => format!("ended early, before it finished ({} run)", earlier.trim()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "none".to_owned(),
        Err(error) => return Err(marker(error)),
    };
    report.push(
        "earlier-run",
        "a run before this one in this work directory that never finished",
        "none",
        earlier,
    );
    std::fs::write(&path, transport.name()).map_err(marker)
}

/// removes this run's marker, once it has finished.
fn unmark(work_dir: &Path) -> Result<(), HarnessError> {
    let path = work_dir.join(UNFINISHED);
    std::fs::remove_file(&path).map_err(|error| HarnessError::Marker { path, error })
}

/// the checks every transport runs, and whether the run goes on past them, which it doesn't with
/// `--cases-only`.
async fn common<T: StoreTransport + Send + Sync>(
    store: &std::sync::Arc<T>,
    dir: &StoreDir,
    salt: &Salt,
    args: &Args,
    report: &mut Report,
) -> Result<ControlFlow<()>, HarnessError> {
    let shared = store;
    let store = &**shared;
    let system = shikumi_derivation::system();
    // re-addressing carries each output's provenance record to its address, so the cutoff cases
    // record what they build in a state database of their own.
    let database = Database::open(
        &args
            .work_dir
            .join(format!("cutoff-{}", salt.as_str()))
            .join("state.sqlite"),
    )?;
    watch::step("cases");
    cases::run(store, dir, &system, salt, report).await?;
    sandbox_fetch(store, dir, args, report).await?;
    if args.cases_only {
        return Ok(ControlFlow::Break(()));
    }
    watch::step("cutoff-shared");
    cutoff::shared(store, dir, &system, report).await?;
    let readdressing = args.remove != Some(Step::Readdressing);
    watch::step("cutoff");
    cutoff::run(store, dir, &system, salt, &database, readdressing, report).await?;
    watch::step("cutoff-self-reference");
    cutoff::self_reference(store, dir, &system, salt, &database, report).await?;
    watch::step("cancelled-build");
    probes::cancel(store, dir, &system, salt, report).await?;
    watch::step("hold");
    probes::hold(store, dir, salt, &args.work_dir, report).await?;
    // an open file keeps a path only on the machine whose processes the collector reads.
    if store.local() {
        watch::step("open-tool");
        probes::open(store, dir, salt, &args.work_dir, report).await?;
    }
    watch::step("push");
    push::run(shared, dir, &system, salt, &args.work_dir, report).await?;
    Ok(ControlFlow::Continue(()))
}

/// the rustc a toolchain directory names, as a report names it.
fn rustc_of(toolchain: &shikumi_rust::Toolchain, dir: &StoreDir) -> String {
    dir.display(&toolchain.rustc).to_string()
}

/// every toolchain given, parsed once. the first is the one `shikumi build` builds with unless
/// told otherwise.
struct Toolchains {
    default: shikumi_rust::Toolchain,
    others: Vec<shikumi_rust::Toolchain>,
}

impl Toolchains {
    fn parse(args: &Args, dir: &StoreDir) -> Result<Self, HarnessError> {
        let mut all = args
            .rust_toolchain
            .iter()
            .map(|root| {
                shikumi_rust::Toolchain::from_links(root, dir)
                    .map_err(|error| HarnessError::Usage(error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if all.is_empty() {
            return Err(HarnessError::Usage(
                "no Rust toolchain given: pass --rust-toolchain".to_owned(),
            ));
        }
        let default = all.remove(0);
        Ok(Self {
            default,
            others: all,
        })
    }

    /// every toolchain, the default first.
    fn all(&self) -> impl Iterator<Item = &shikumi_rust::Toolchain> {
        std::iter::once(&self.default).chain(&self.others)
    }
}

/// the Rust backend's cases and its linking cases, under each toolchain, through `store`.
async fn rust_cases<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &engine::Context<'_>,
    toolchains: &Toolchains,
    report: &mut Report,
) -> Result<(), HarnessError> {
    for toolchain in toolchains.all() {
        report.note(
            "rust",
            "the toolchain the next cases build with",
            rustc_of(toolchain, context.dir),
        );
        rust::run(store.clone(), context, toolchain, report).await?;
        watch::step("rust-linking");
        linking::run(store.clone(), context, toolchain, report).await?;
    }
    Ok(())
}

/// the sandbox's fetch, on a machine that serves it something and whose own store holds what the
/// sandbox binds.
async fn sandbox_fetch<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    args: &Args,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let skipped = match &args.fetch_served {
        Some(served) if store.local() => {
            watch::step("sandbox-fetch");
            let toolchain = Toolchains::parse(args, dir)?.default;
            return fetch::run(store, (dir, &args.work_dir), &toolchain, served, report).await;
        }
        Some(_) => "not checked: the store isn't this machine's",
        None => "not checked: this machine serves nothing to fetch",
    };
    report.note(fetch::CASE, "a fetch in Shikumi's sandbox", skipped);
    Ok(())
}

/// the engine cases' tools, as store paths.
fn tools(args: &Args, dir: &StoreDir) -> Result<engine::Tools, HarnessError> {
    let package =
        |path: &Path, levels: usize| -> Result<shikumi_derivation::StorePath, HarnessError> {
            let package = path.ancestors().nth(levels).ok_or_else(|| {
                HarnessError::Usage(format!("{} isn't in a package", path.display()))
            })?;
            Ok(dir.parse(&package.to_string_lossy())?)
        };
    Ok(engine::Tools {
        busybox: package(&args.busybox, 2)?,
        rustc: package(&args.rustc, 0)?,
        witness: Toolchains::parse(args, dir)?.default.witness,
    })
}

/// a part of a run in a process of its own. what it prints is what the run that started it reads,
/// so it prints no report.
async fn run_child(args: Args, mode: engine::Child) -> Result<(), HarnessError> {
    let dir = StoreDir::default();
    let salt = Salt(args.transport.name());
    let system = shikumi_derivation::system();
    let tools = tools(&args, &dir)?;
    let context = engine::Context {
        dir: &dir,
        system: &system,
        salt: &salt,
        tools: &tools,
        work_dir: &args.work_dir,
        daemon_cores: args.expect_daemon_cores,
    };
    match args.transport {
        Transport::Cli => {
            let store = Arc::new(Store::Cli(
                CliStore::connect(dir.clone(), &args.work_dir).await?,
            ));
            as_child(mode, store, &context, &args, &dir, false).await
        }
        Transport::Socket | Transport::Ssh => {
            let store = Arc::new(Store::Worker(
                WorkerStore::connect(
                    Endpoint::Socket(args.socket.clone()),
                    dir.clone(),
                    NonZeroUsize::new(4).expect("four isn't zero"),
                )
                .await?,
            ));
            as_child(mode, store, &context, &args, &dir, true).await
        }
    }
}

/// runs as the child `mode`, through `store`, which is the daemon's socket if `on_socket` says
/// so. the memory child builds through the Rust backend, which talks to the socket itself.
async fn as_child(
    mode: engine::Child,
    store: Arc<Store>,
    context: &engine::Context<'_>,
    args: &Args,
    dir: &StoreDir,
    on_socket: bool,
) -> Result<(), HarnessError> {
    match mode {
        engine::Child::Fallback => engine::as_fallback_child(store, context).await,
        engine::Child::InterruptOwned => {
            engine::as_interrupt_child(Choice::Edit, store, context).await
        }
        engine::Child::InterruptDerivations => {
            engine::as_interrupt_child(Choice::Derivations, store, context).await
        }
        engine::Child::Memory if on_socket => {
            let toolchains: Vec<_> = Toolchains::parse(args, dir)?.all().cloned().collect();
            memory::child(store, context, &toolchains, &args.socket).await
        }
        engine::Child::Memory => Err(HarnessError::Usage(
            "the memory child builds through the daemon's socket, so it runs on the socket"
                .to_owned(),
        )),
    }
}

async fn run(args: Args, report: &mut Report) -> Result<(), HarnessError> {
    // only a run that ends by collecting garbage leaves the store as the next run expects it.
    if args.collect_garbage {
        mark(&args.work_dir, args.transport, report)?;
    }
    let dir = StoreDir::default();
    let salt = Salt(args.transport.name());
    let system = shikumi_derivation::system();
    watch::step("connect");
    let cli = Arc::new(Watched::new(
        CliStore::connect(dir.clone(), &args.work_dir).await?,
    ));
    // the default toolchain names the witness, so it's read once there's a store, whose failure
    // stays the run's own.
    let tools = tools(&args, &dir)?;
    let context = engine::Context {
        dir: &dir,
        system: &system,
        salt: &salt,
        tools: &tools,
        work_dir: &args.work_dir,
        daemon_cores: args.expect_daemon_cores,
    };
    let found = cli.inner().implementation();
    report.found(found.banner.clone());
    if let Some(expected) = &args.expect {
        report.push(
            "implementation",
            "family and version",
            expected.clone(),
            format!("{} {}", found.family, found.version),
        );
    }
    if let Some(expected) = &args.expect_options {
        let read = shikumi_transport::ClientOptions::read().await?;
        report.push(
            "client-options",
            "the client configuration's options",
            expected.clone(),
            format!(
                "max-silent-time={} substitute={}",
                read.max_silent_time, read.substitute
            ),
        );
    }
    if let (Some(setting), Some(read)) = (args.setting, &args.setting_read) {
        watch::step("daemon-setting");
        let toolchain = Toolchains::parse(&args, &dir)?.default;
        let store = Arc::new(Watched::new(Store::Cli(
            CliStore::connect(dir.clone(), &args.work_dir).await?,
        )));
        settings::run(store, (setting, read), &context, &toolchain, report).await?;
        return finish(&args, &dir, report);
    }
    let rooting = args.remove != Some(Step::Root);
    // more than one, so every pool in the transport holds several connections even in a VM with
    // one core.
    let connections = NonZeroUsize::new(4).expect("four isn't zero");
    match args.transport {
        Transport::Cli => {
            if common(&cli, &dir, &salt, &args, report).await?.is_break() {
                return finish(&args, &dir, report);
            }
            let store = Arc::new(Watched::new(Store::Cli(
                CliStore::connect(dir.clone(), &args.work_dir).await?,
            )));
            watch::step("engine");
            engine::run(store.clone(), &context, report).await?;
            // the toolchains are read where the Rust cases begin, so an earlier failure stays the
            // run's own.
            let toolchains = Toolchains::parse(&args, &dir)?;
            watch::step("rust");
            rust_cases(&store, &context, &toolchains, report).await?;
            let toolchain = &toolchains.default;
            watch::step("rust-build-time");
            stamp::run(store.clone(), &context, toolchain, report).await?;
            watch::step("rust-clock");
            clock::run(store.clone(), &context, toolchain, report).await?;
            watch::step("windows");
            windows::run(store.clone(), &context, report).await?;
            watch::step("net-zero");
            netzero::run(store, |_| async { Ok(()) }, &context, report).await?;
            watch::step("roots");
            let rooted =
                roots::prepare(&*cli, &dir, &system, &salt, &args.work_dir, rooting).await?;
            if args.collect_garbage {
                watch::step("collect");
                roots::collect(report).await?;
                roots::check(&*cli, &rooted, report).await?;
            }
        }
        Transport::Socket | Transport::Ssh => {
            let endpoint = match (args.transport, &args.ssh) {
                (Transport::Ssh, Some(destination)) => Endpoint::Ssh(destination.clone()),
                (Transport::Ssh, None) => {
                    return Err(HarnessError::Usage(
                        "--transport ssh needs --ssh <destination>".to_owned(),
                    ));
                }
                _ => Endpoint::Socket(args.socket.clone()),
            };
            let store = Arc::new(Watched::new(
                WorkerStore::connect(endpoint.clone(), dir.clone(), connections).await?,
            ));
            report.connected(ReportedEndpoint {
                address: endpoint.to_string(),
                daemon: store.inner().daemon_version().to_string(),
                protocol: store.inner().protocol().to_string(),
            });
            report.note(
                "transport",
                "daemon version",
                store.inner().daemon_version(),
            );
            report.note("transport", "protocol", store.inner().protocol());
            if common(&store, &dir, &salt, &args, report).await?.is_break() {
                return finish(&args, &dir, report);
            }
            // the engine's own store, closed before the collection like this one. a daemon
            // worker it left open would keep what it held.
            let engines = Arc::new(Watched::new(Store::Worker(
                WorkerStore::connect(endpoint.clone(), dir.clone(), connections).await?,
            )));
            watch::watch_adds(
                "engine",
                engines
                    .inner()
                    .worker()
                    .expect("the engine's store is the daemon's")
                    .watching(),
            );
            watch::step("engine");
            engine::run(engines.clone(), &context, report).await?;
            // the toolchains are read where the Rust cases begin, so an earlier failure stays the
            // run's own.
            let toolchains = Toolchains::parse(&args, &dir)?;
            if engines.local() {
                watch::step("rust");
                rust_cases(&engines, &context, &toolchains, report).await?;
                let toolchain = &toolchains.default;
                watch::step("rust-build-time");
                stamp::run(engines.clone(), &context, toolchain, report).await?;
                watch::step("rust-clock");
                clock::run(engines.clone(), &context, toolchain, report).await?;
                watch::step("rust-worktree-paths");
                worktree_paths::run(engines.clone(), &context, toolchain, report).await?;
                // a large workspace's builds, so one transport's, which is the user's.
                if args.transport == Transport::Socket {
                    let ripgrep = warm_rmeta::Ripgrep {
                        source: &args.ripgrep,
                        vendor: &args.ripgrep_vendor,
                        crates: &args.ripgrep_crates,
                    };
                    for toolchain in toolchains.all() {
                        watch::step("warm-rmeta");
                        warm_rmeta::run(&engines, &context, toolchain, &ripgrep, report).await?;
                    }
                }
            }
            watch::step("windows");
            windows::run(engines.clone(), &context, report).await?;
            let local = engines.local();
            Arc::try_unwrap(engines)
                .expect("the engine cases have dropped their engines")
                .into_inner()
                .close()
                .await?;
            // its builds need a store of their own, closed before what they added is compared.
            // the owned sandbox and the delete both need the store on this machine.
            if local {
                watch::step("net-zero");
                let builds = Arc::new(Watched::new(Store::Worker(
                    WorkerStore::connect(endpoint.clone(), dir.clone(), connections).await?,
                )));
                let close = |builds: Arc<Watched<Store>>| async move {
                    Arc::try_unwrap(builds)
                        .expect("the net-zero builds have dropped their engines")
                        .into_inner()
                        .close()
                        .await
                        .map_err(HarnessError::from)
                };
                netzero::run(builds, close, &context, report).await?;
                // the Rust backend's whole build talks to the daemon's socket itself.
                if args.transport == Transport::Socket {
                    let toolchain = &toolchains.default;
                    watch::step("owner-window");
                    owner::window(&context, toolchain, &args.socket, report).await?;
                    watch::step("owner-ownerless");
                    owner::ownerless(&context, toolchain, &args.socket, report).await?;
                    watch::step("unconnected");
                    unconnected::run(&context, toolchain, &args.socket, report).await?;
                    watch::step("memory");
                    memory::run(&context, report).await?;
                }
            }
            watch::step("trust");
            probes::trust(store.inner(), &dir, &system, &salt, &args.work_dir, report).await?;
            watch::step("all-valid");
            probes::all_valid(store.inner(), &dir, report).await?;
            watch::step("roots");
            if args.transport == Transport::Ssh {
                // a root is a link on the daemon's machine, which a client reached through ssh
                // doesn't make, so the transport has to refuse rather than leave it dangling. the
                // root is always tried here, `--remove root` or not, since what's checked is the
                // refusal.
                let answer =
                    match roots::prepare(&*store, &dir, &system, &salt, &args.work_dir, true).await
                    {
                        Err(error @ HarnessError::Transport(TransportError::Unsupported(_))) => {
                            refusal::judged("indirect-root", &error)
                        }
                        Err(other) => return Err(other),
                        Ok(_) => "registered".to_owned(),
                    };
                report.push("indirect-root", "a root over ssh-ng", "refused", answer);
                Arc::into_inner(store)
                    .expect("every case is done with the store")
                    .into_inner()
                    .close()
                    .await?;
                return finish(&args, &dir, report);
            }
            let rooted =
                roots::prepare(&*store, &dir, &system, &salt, &args.work_dir, rooting).await?;
            // every daemon worker of this run has to be gone before the collection, or its
            // temporary roots would keep what it added and the root would prove nothing.
            Arc::into_inner(store)
                .expect("every case is done with the store")
                .into_inner()
                .close()
                .await?;
            if args.collect_garbage {
                watch::step("collect");
                roots::collect(report).await?;
                let fresh = WorkerStore::connect(endpoint, dir.clone(), connections).await?;
                roots::check(&fresh, &rooted, report).await?;
                fresh.close().await?;
            }
        }
    }
    finish(&args, &dir, report)
}

fn finish(args: &Args, dir: &StoreDir, report: &mut Report) -> Result<(), HarnessError> {
    // the cases name themselves as they run, so a perturbation is checked against the report.
    if let Some(case) = &args.perturb
        && report.perturb(case, dir) == 0
    {
        return Err(HarnessError::Usage(format!(
            "--perturb names '{case}', which no check in this run belongs to"
        )));
    }
    if args.collect_garbage {
        unmark(&args.work_dir)?;
    }
    Ok(())
}

fn schema(args: Vec<std::ffi::OsString>) -> ExitCode {
    let text = shikumi_contract::render_json(&report::schema());
    let written = match args.as_slice() {
        [] => emit(&text),
        [flag, root] if flag == "--write" => {
            let path = Path::new(root).join(report::SCHEMA_PATH);
            path.parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .and_then(|()| std::fs::write(&path, text))
                .map_err(|error| HarnessError::Output {
                    stream: "the tracked schema",
                    error,
                })
        }
        _ => Err(HarnessError::Usage(
            "schema takes nothing, or --write <the repository's root>".to_owned(),
        )),
    };
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain(&error);
            ExitCode::from(2)
        }
    }
}

/// `ingest`'s arguments, for the Rust backend's case, whose build starts this harness as the
/// worktree's owner.
#[derive(Debug, Parser)]
struct Ingest {
    #[command(flatten)]
    args: shikumi_rust::cli::IngestArgs,
}

/// prints the report and exits 0 when every check passes, 1 when one fails and 2 when the run
/// itself can't finish. `schema` prints the report's schema, or with `--write <root>` writes it
/// where it's tracked. with `--collect-garbage` it ends by collecting garbage over the whole
/// store, so it belongs on a throwaway store such as a conformance VM's.
fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("schema")) {
        return schema(std::env::args_os().skip(2).collect());
    }
    if std::env::args_os().nth(1).as_deref()
        == Some(std::ffi::OsStr::new(shikumi_rust::cli::INGEST))
    {
        let ingest = Ingest::parse_from(std::env::args_os().skip(1));
        if owner::killed(&ingest.args.worktree) {
            return ExitCode::SUCCESS;
        }
        if let Err(error) = owner::held_back(&ingest.args.worktree) {
            eprintln!("shikumi-conformance: {error}");
            return ExitCode::from(2);
        }
        let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
        // the harness evaluates no declarations, so its owner keeps no context cache.
        let machine = shikumi_rust::Machine::here();
        return match shikumi_rust::cli::ingest(ingest.args, &machine, &mut out, &mut err, &Vec::new)
        {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("shikumi-conformance: {error}");
                ExitCode::from(2)
            }
        };
    }
    let args = Args::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("shikumi-conformance: starting the runtime: {error}");
            return ExitCode::from(2);
        }
    };
    if let Some(mode) = args.child {
        return match runtime.block_on(run_child(args, mode)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("shikumi-conformance: {error}");
                ExitCode::from(2)
            }
        };
    }
    let mut report = Report::default();
    let result = runtime.block_on(run(args, &mut report));
    // the run's error goes first. a full disk that stopped the run can refuse the report too, and
    // that refusal mustn't hide why the run stopped.
    if let Err(error) = &result {
        complain(error);
    }
    let printed = emit(&report.render());
    if let Err(error) = &printed {
        complain(error);
    }
    match (result, printed) {
        (Err(_), _) | (_, Err(_)) => ExitCode::from(2),
        (Ok(()), Ok(())) if report.passed() => ExitCode::SUCCESS,
        (Ok(()), Ok(())) => ExitCode::FAILURE,
    }
}
