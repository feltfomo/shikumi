//! `shikumi build`, which builds a Cargo workspace's units and roots them in the workspace. by
//! default it builds what `cargo build` builds; `--tests` and `--all-targets` select as Cargo's
//! flags of those names do. the
//! command owns the process's one Tokio runtime and limits the data-parallel pool before anything
//! uses it.

use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Args, ValueEnum};
use shikumi_derivation::StoreDir;
use shikumi_engine::{Choice, Executor};

use crate::{Report, Request, RustError, Selection, TOOLCHAIN_VARIABLE, Toolchain};

#[derive(Debug, Args)]
pub struct BuildArgs {
    #[arg(
        long,
        default_value = "Cargo.toml",
        help = "The workspace's Cargo.toml, or a member's"
    )]
    manifest_path: PathBuf,
    #[arg(
        long,
        conflicts_with = "all_targets",
        help = "Build what `cargo test --no-run` builds: every test harness besides the default targets"
    )]
    tests: bool,
    #[arg(
        long,
        help = "Build what `cargo build --all-targets` builds: every target, examples and benches among them"
    )]
    all_targets: bool,
    #[arg(
        long,
        env = TOOLCHAIN_VARIABLE,
        help = "A directory of links to the toolchain's store paths, as the flake's rust-toolchain package makes"
    )]
    toolchain: PathBuf,
    #[arg(
        long,
        value_enum,
        default_value = "owned-sandbox",
        help = "Which executor runs the units"
    )]
    executor: Asked,
    #[arg(long, help = "How many units run at once; one per core by default")]
    slots: Option<NonZeroUsize>,
    #[arg(
        long,
        help = "The most threads Shikumi's own hashing and scanning use; one per core by default"
    )]
    cores: Option<NonZeroUsize>,
    #[arg(
        long,
        default_value = "2",
        help = "How many root generations the workspace keeps, this build's among them"
    )]
    keep: NonZeroUsize,
    #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET, help = "The local daemon's socket")]
    socket: PathBuf,
    #[arg(long, help = "Write the build's trace, as JSON lines, to this file")]
    trace: Option<PathBuf>,
    #[arg(
        long,
        help = "Write rust-project.json for the finished build to this file"
    )]
    rust_project: Option<PathBuf>,
}

/// the executor a build asks for, by the name a user gives it.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum Asked {
    #[value(help = "Shikumi's own sandbox, or a derivation per unit where it can't start")]
    OwnedSandbox,
    #[value(help = "A derivation per unit, the only executor whose outputs count as built")]
    Derivations,
}

/// builds the workspace, printing each binary and test executable to `out` as
/// `bin|test <package> <target> <path> <package directory>`, tab-separated, and what happened to
/// `err`.
pub fn run(args: BuildArgs, out: &mut impl Write, err: &mut impl Write) -> Result<(), RustError> {
    let machine = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    // the pool is built once, at its first use, so this goes before anything parallel.
    shikumi_parallel::limit(args.cores.unwrap_or(machine))
        .map_err(|error| RustError::Start(format!("the thread pool: {error}")))?;
    let toolchain = Toolchain::from_links(&args.toolchain, &StoreDir::default())?;
    let request = Request {
        manifest: args.manifest_path,
        selection: match (args.tests, args.all_targets) {
            (true, _) => Selection::Tests,
            (_, true) => Selection::AllTargets,
            (false, false) => Selection::Default,
        },
        toolchain,
        socket: args.socket,
        choice: match args.executor {
            Asked::OwnedSandbox => Choice::Edit,
            Asked::Derivations => Choice::Derivations,
        },
        slots: args.slots.unwrap_or(machine),
        keep: args.keep,
        trace: args.trace,
        rust_project: args.rust_project,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| RustError::Start(format!("the async runtime: {error}")))?;
    let report = runtime
        .block_on(shikumi_engine::interruptible(crate::build(request)))
        .map_err(|_| RustError::Interrupted)??;
    say(&report, out, err).map_err(RustError::Print)
}

fn say(report: &Report, out: &mut impl Write, err: &mut impl Write) -> io::Result<()> {
    if let Some(fallback) = &report.fallback {
        writeln!(err, "{fallback}")?;
    }
    if let crate::Seeding::NotSupported(why) = report.seeding {
        writeln!(err, "incremental sessions aren't seeded: {why}")?;
    }
    for warning in &report.warnings {
        writeln!(err, "warm state: {warning}")?;
    }
    for variable in &report.host_variables {
        writeln!(err, "{variable}")?;
    }
    if report.seeding == crate::Seeding::Supported {
        let seeds = report.seeds;
        writeln!(
            err,
            "incremental sessions seeded: {} from the worktree's own, {} copied from it, {} from \
             store snapshots",
            seeds.own, seeds.own_copy, seeds.snapshot
        )?;
    }
    let executor = match report.executor {
        Executor::OwnedSandbox => "the owned sandbox",
        Executor::Derivation => "a derivation per unit",
    };
    writeln!(
        err,
        "{} units: {} ran with {executor}, {} reused; sent {} source bytes and {} output bytes; \
         rooted as {}",
        report.units,
        report.ran,
        report.units - report.ran,
        report.source_bytes,
        report.output_bytes,
        report.generation.link.display()
    )?;
    for built in &report.executables {
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}",
            if built.test { "test" } else { "bin" },
            built.package,
            built.target,
            built.path.display(),
            built.directory.display()
        )?;
    }
    Ok(())
}
