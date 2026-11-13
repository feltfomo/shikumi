//! `shikumi build`, which builds a Cargo workspace's units and roots them in the workspace. by
//! default it builds what `cargo build` builds; `--tests` and `--all-targets` select as Cargo's
//! flags of those names do.

use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Args, CommandFactory, ValueEnum};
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

/// a `shikumi build` command line, for a program that runs the command, such as the benchmark
/// harness. it's written from the names the arguments above are parsed with, so the two can't
/// drift apart, which a test holds by parsing it back.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub manifest_path: PathBuf,
    pub selection: Selection,
    pub toolchain: PathBuf,
    pub executor: Executor,
    pub slots: NonZeroUsize,
    pub socket: PathBuf,
    pub trace: Option<PathBuf>,
}

/// the arguments `build` takes, as clap holds them, which `--help` is written from too.
#[derive(Debug, clap::Parser)]
struct Parsed {
    #[command(flatten)]
    build: BuildArgs,
}

impl Invocation {
    /// the arguments after the `build` subcommand.
    pub fn args(&self) -> Vec<OsString> {
        let command = Parsed::command();
        let flag = |id: &str| -> OsString {
            let long = command
                .get_arguments()
                .find(|arg| arg.get_id() == id)
                .and_then(|arg| arg.get_long())
                .expect("every argument written here is one `build` parses, which a test holds");
            OsString::from(format!("--{long}"))
        };
        let mut args = vec![flag("manifest_path"), self.manifest_path.clone().into()];
        match self.selection {
            Selection::Default => {}
            Selection::Tests => args.push(flag("tests")),
            Selection::AllTargets => args.push(flag("all_targets")),
        }
        let asked = match self.executor {
            Executor::OwnedSandbox => Asked::OwnedSandbox,
            Executor::Derivation => Asked::Derivations,
        };
        let value = asked
            .to_possible_value()
            .expect("every executor a user can ask for has a name");
        args.extend([
            flag("toolchain"),
            self.toolchain.clone().into(),
            flag("executor"),
            value.get_name().into(),
            flag("slots"),
            self.slots.to_string().into(),
            flag("socket"),
            self.socket.clone().into(),
        ]);
        if let Some(trace) = &self.trace {
            args.extend([flag("trace"), trace.clone().into()]);
        }
        args
    }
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
    // an input that changed while Cargo read it is said nowhere: the next build won't find it
    // changing, and keeps the plan then.
    let uncached = match &report.planning {
        crate::Planned::Unkeyed(why) => Some(why),
        crate::Planned::Asked {
            unkept: Some(why), ..
        } if *why != crate::Unkeyed::Changed => Some(why),
        crate::Planned::Asked { .. } | crate::Planned::Cached => None,
    };
    if let Some(why) = uncached {
        writeln!(
            err,
            "the plan isn't cached, so every build asks Cargo again: {why}"
        )?;
    }
    if let crate::Seeding::NotSupported(why) = report.seeding {
        writeln!(err, "incremental sessions aren't seeded: {why}")?;
    }
    for warning in &report.warnings {
        writeln!(err, "warm state: {warning}")?;
    }
    if let Some(limit) = report.unwatched {
        writeln!(err, "{limit}")?;
    }
    for variable in &report.host_variables {
        writeln!(err, "{variable}")?;
    }
    if report.seeding == crate::Seeding::Supported {
        let seeds = report.seeds;
        writeln!(
            err,
            "incremental sessions seeded: {} from the worktree's own, {} copied from it, {} from \
             store snapshots; {} work products reused from them",
            seeds.own, seeds.own_copy, seeds.snapshot, report.reused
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

#[cfg(test)]
mod tests {
    use clap::FromArgMatches;

    use super::*;

    // the benchmark harness runs `shikumi build` through this command line, so every selection
    // and executor has to come back from the parser as it was written.
    #[test]
    fn an_invocation_parses_back_as_it_was_written() {
        for selection in [Selection::Default, Selection::Tests, Selection::AllTargets] {
            for executor in [Executor::OwnedSandbox, Executor::Derivation] {
                let invocation = Invocation {
                    manifest_path: PathBuf::from("/w/Cargo.toml"),
                    selection,
                    toolchain: PathBuf::from("/t"),
                    executor,
                    slots: NonZeroUsize::new(3).unwrap(),
                    socket: PathBuf::from("/s"),
                    trace: Some(PathBuf::from("/trace.jsonl")),
                };
                let matches = Parsed::command()
                    .try_get_matches_from(
                        std::iter::once(OsString::from("build")).chain(invocation.args()),
                    )
                    .unwrap();
                let parsed = Parsed::from_arg_matches(&matches).unwrap().build;
                assert_eq!(parsed.manifest_path, invocation.manifest_path);
                assert_eq!(
                    (parsed.tests, parsed.all_targets),
                    (
                        selection == Selection::Tests,
                        selection == Selection::AllTargets
                    )
                );
                assert_eq!(parsed.toolchain, invocation.toolchain);
                assert_eq!(
                    matches!(parsed.executor, Asked::OwnedSandbox),
                    executor == Executor::OwnedSandbox
                );
                assert_eq!(parsed.slots, Some(invocation.slots));
                assert_eq!(parsed.socket, invocation.socket);
                assert_eq!(parsed.trace, invocation.trace);
            }
        }
    }

    // a build whose slots ran into an inotify limit says so once, naming the setting that lifts
    // it, and a build whose slots didn't says nothing of it.
    #[test]
    fn a_build_at_a_watch_limit_names_the_setting_once() {
        let report = |unwatched| Report {
            fallback: None,
            executor: Executor::OwnedSandbox,
            planning: crate::Planned::Cached,
            units: 1,
            ran: 1,
            source_bytes: 0,
            output_bytes: 0,
            generation: shikumi_outputs::Generation {
                number: 1,
                link: PathBuf::from("/w/.shikumi/roots/generation-1"),
            },
            seeding: crate::Seeding::Supported,
            warnings: Vec::new(),
            unwatched,
            host_variables: Vec::new(),
            seeds: shikumi_engine::Seeds::default(),
            reused: 0,
            executables: Vec::new(),
        };
        for (unwatched, times) in [(Some(shikumi_engine::WatchLimit::Instances), 1), (None, 0)] {
            let mut err = Vec::new();
            say(&report(unwatched), &mut Vec::new(), &mut err).unwrap();
            let said = String::from_utf8(err).unwrap();
            let naming = said
                .lines()
                .filter(|line| line.contains("fs.inotify.max_user_instances"))
                .count();
            assert_eq!(naming, times, "{said}");
        }
    }
}
