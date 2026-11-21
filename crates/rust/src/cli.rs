//! `shikumi build`, which builds a Cargo workspace's units and roots them in the workspace. by
//! default it builds what `cargo build` builds; `--tests` and `--all-targets` select as Cargo's
//! flags of those names do. `shikumi ingest`, hidden, is the worktree's ingest owner a build
//! starts to add what it returned before the store had it, and with `--wait` what waits for that;
//! its last work is the user's memory root's upkeep.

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

/// the hidden subcommand a build starts the worktree's ingest owner with.
pub const INGEST: &str = "ingest";

/// what an owner says, after the count, of the sessions a build handed it: the one line it writes
/// to its log when nothing went wrong, so a reader of the log tells it from the rest by this.
pub const HANDED_REUSE: &str =
    "work products reused from the seeds of the incremental sessions the build handed over";

/// `shikumi ingest`'s arguments, which a build that starts an owner and the benchmark harness,
/// which waits for one, write as a command line with [`IngestArgs::args`].
#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct IngestArgs {
    #[arg(long, help = "The worktree whose pending paths to add, by its root")]
    pub worktree: PathBuf,
    #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET, help = "The local daemon's socket")]
    pub socket: PathBuf,
    #[arg(
        long,
        help = "Write what the owner did, as a trace's JSON lines, to this file"
    )]
    pub trace: Option<PathBuf>,
    #[arg(
        long,
        help = "Wait until nothing is pending for the worktree, doing an owner's work if none is at it"
    )]
    pub wait: bool,
    #[arg(
        long,
        help = "Only remove what keeping the worktree's sessions set aside, adding nothing"
    )]
    pub set_aside_only: bool,
    #[arg(
        long = "keep",
        num_args = shikumi_engine::HandedKeep::ARGS,
        value_parser = clap::value_parser!(OsString),
        help = "A run's keep the build that started the owner handed it, its key's lock at the descriptor it names first"
    )]
    pub keeps: Vec<OsString>,
    #[arg(
        long = "hold-socket",
        help = "A descriptor that holds a connection to the daemon, whose temporary roots the owner keeps until it holds its own"
    )]
    pub hold_sockets: Vec<std::os::fd::RawFd>,
}

/// the arguments `ingest` takes, as clap holds them.
#[derive(Debug, clap::Parser)]
struct ParsedIngest {
    #[command(flatten)]
    ingest: IngestArgs,
}

/// one argument as a command line gives it.
enum Given {
    Flag,
    Value(OsString),
    /// the argument once for each of these, each time with its values.
    Each(Vec<Vec<OsString>>),
}

impl IngestArgs {
    /// the arguments after the `ingest` subcommand, each under the name clap parses it by.
    pub fn args(&self) -> Vec<OsString> {
        let command = ParsedIngest::command();
        let mut args = Vec::new();
        for (id, given) in self.given() {
            let Some(given) = given else {
                continue;
            };
            let long = command
                .get_arguments()
                .find(|arg| arg.get_id() == id)
                .and_then(|arg| arg.get_long())
                .expect("every argument given is one `ingest` parses, which a test holds");
            let flag = OsString::from(format!("--{long}"));
            match given {
                Given::Flag => args.push(flag),
                Given::Value(value) => args.extend([flag, value]),
                Given::Each(each) => {
                    for values in each {
                        args.push(flag.clone());
                        args.extend(values);
                    }
                }
            }
        }
        args
    }

    /// each argument by clap's id for it, and what the command line gives for it, if anything.
    fn given(&self) -> [(&'static str, Option<Given>); 7] {
        let IngestArgs {
            worktree,
            socket,
            trace,
            wait,
            set_aside_only,
            keeps,
            hold_sockets,
        } = self;
        let each = |values: Vec<Vec<OsString>>| (!values.is_empty()).then_some(Given::Each(values));
        [
            ("worktree", Some(Given::Value(worktree.into()))),
            ("socket", Some(Given::Value(socket.into()))),
            (
                "trace",
                trace.as_ref().map(|trace| Given::Value(trace.into())),
            ),
            ("wait", wait.then_some(Given::Flag)),
            ("set_aside_only", set_aside_only.then_some(Given::Flag)),
            (
                "keeps",
                each(
                    keeps
                        .chunks(shikumi_engine::HandedKeep::ARGS)
                        .map(<[OsString]>::to_vec)
                        .collect(),
                ),
            ),
            (
                "hold_sockets",
                each(
                    hold_sockets
                        .iter()
                        .map(|fd| vec![OsString::from(fd.to_string())])
                        .collect(),
                ),
            ),
        ]
    }
}

/// the worktree's ingest owner: it takes what the worktree has pending into its keeping, with
/// what the build that started it handed it across its exec, keeps the sessions of the runs that
/// build handed it, saying on `out` how many work products they reused, then adds every pending
/// path, writes the generation the last build named, and says on `err` what it couldn't do. last,
/// with the worktree's ingest lock let go, it removes what the worktree's builds set aside, which
/// is all an owner started with `--set-aside-only` does.
pub fn ingest(
    args: IngestArgs,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), RustError> {
    use shikumi_outputs::Generations;
    use shikumi_trace::{BuildLine, Chain, Trace};
    let (keeps, hold_sockets) = inherited(&args)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| RustError::Start(format!("the async runtime: {error}")))?;
    // the owner writes generations with the keep count the build that named one gave.
    let generations = Generations::for_worktree(&args.worktree, NonZeroUsize::MIN);
    let set_aside = crate::build::set_aside_in(&args.worktree);
    if args.set_aside_only {
        let running = runtime
            .block_on(shikumi_engine::running(&generations))
            .map_err(RustError::Engine)?;
        remove_set_aside(&set_aside, err)?;
        keep_memory(&args.worktree, err)?;
        drop(running);
        return Ok(());
    }
    if args.wait {
        // an owner at work, or one writing down what it did, has the lock until it's done.
        runtime
            .block_on(shikumi_engine::wait_for_owner(&generations))
            .map_err(RustError::Engine)?;
        if !generations.has_pending() {
            return Ok(());
        }
    }
    let dir = StoreDir::default();
    // one connection holds while another adds.
    let connections = NonZeroUsize::new(2).expect("two isn't zero");
    let store = std::sync::Arc::new(shikumi_transport::WorkerStore::new(
        shikumi_transport::Endpoint::Socket(args.socket),
        dir.clone(),
        connections,
    ));
    let state = shikumi_state::StateDir::for_user().map_err(RustError::State)?;
    let database = shikumi_state::Database::open(&state.database()).map_err(RustError::State)?;
    let pending = shikumi_state::memory::every_work(&state)
        .into_iter()
        .map(|work| work.pending)
        .collect();
    let trace = std::sync::Arc::new(Trace::start());
    let handed_keeps = !keeps.is_empty();
    let (ingested, kept) = runtime.block_on(async {
        let mut owner =
            shikumi_engine::Owner::hold(store, database, dir, generations.dir(), pending)
                .await
                .map_err(RustError::Engine)?;
        // the owner holds what the build's hold held now, so the build's connections can go.
        drop(hold_sockets);
        let kept = owner.keep_runs(keeps, &trace).await;
        let mut chain = Chain::start();
        let ingested = owner
            .run(&trace, &mut chain)
            .await
            .map_err(RustError::Engine)?;
        Ok::<_, RustError>((ingested, kept))
    })?;
    for warning in &kept.warnings {
        writeln!(err, "{warning}").map_err(RustError::Print)?;
    }
    for discarded in &ingested.added.discarded {
        writeln!(err, "{discarded}").map_err(RustError::Print)?;
    }
    if handed_keeps {
        writeln!(out, "{} {HANDED_REUSE}", kept.reused).map_err(RustError::Print)?;
    }
    // written while the owner still has the worktree's lock, which `ingested` keeps.
    if let Some(path) = &args.trace {
        trace.build(BuildLine {
            memory: None,
            source_bytes_sent: ingested.added.source_bytes,
            output_bytes_sent: ingested.added.output_bytes,
            reused: handed_keeps.then_some(kept.reused),
            // the trace fills it from what the owner recorded adding.
            added: Vec::new(),
            pending: None,
        });
        runtime.block_on(crate::build::write_trace(&trace, path))?;
    }
    let running = ingested.into_running();
    remove_set_aside(&set_aside, err)?;
    keep_memory(&args.worktree, err)?;
    drop(running);
    Ok(())
}

/// what the build that started this owner handed it across its exec, each at the descriptor its
/// arguments name: the runs' keeps, with their keys' locks, and the connections that hold the
/// build's temporary roots.
fn inherited(
    args: &IngestArgs,
) -> Result<(Vec<shikumi_engine::HandedKeep>, Vec<std::os::fd::OwnedFd>), RustError> {
    let mut keeps = Vec::new();
    for values in args.keeps.chunks(shikumi_engine::HandedKeep::ARGS) {
        // SAFETY: the build that started this owner left each keep's lock open at the descriptor
        // its arguments name, for this process alone, and nothing here opened or uses it.
        let keep = unsafe { shikumi_engine::HandedKeep::from_args(values) };
        keeps.push(keep.map_err(RustError::Engine)?);
    }
    let mut sockets = Vec::new();
    for &fd in &args.hold_sockets {
        // SAFETY: the build left a held connection open at this descriptor for this process
        // alone, and nothing here opened or uses it.
        let adopted = unsafe { shikumi_engine::adopt(fd) };
        sockets.push(adopted.map_err(|error| {
            RustError::Engine(shikumi_engine::EngineError::Handed(format!(
                "a held connection at descriptor {fd}: {error}"
            )))
        })?);
    }
    Ok((keeps, sockets))
}

/// keeps the user's memory root for the worktree at `worktree`, as its owner's last work, while it
/// still holds the worktree's running lock, so a wait for the worktree's owners waits for it too;
/// what went wrong goes to `err` and fails nothing.
fn keep_memory(worktree: &std::path::Path, err: &mut impl Write) -> Result<(), RustError> {
    for warning in shikumi_engine::upkeep(&crate::build::sessions_dir(worktree)) {
        writeln!(err, "{warning}").map_err(RustError::Print)?;
    }
    Ok(())
}

/// removes what builds set aside in each of `parents`, saying on `err` what went wrong: a tree
/// left there costs disk until the next remover, never a build.
fn remove_set_aside(parents: &[std::path::PathBuf], err: &mut impl Write) -> Result<(), RustError> {
    for parent in parents {
        if let Err(error) = shikumi_engine::remove_set_aside(parent) {
            writeln!(
                err,
                "removing what was set aside in {}: {error}",
                parent.display()
            )
            .map_err(RustError::Print)?;
        }
    }
    Ok(())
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
        // the command starts the worktree's owner as itself; one that can't find itself waits
        // for its adds.
        owner: std::env::current_exe().ok(),
        interrupt: None,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| RustError::Start(format!("the async runtime: {error}")))?;
    let report = runtime
        .block_on(shikumi_engine::interruptible(|interrupt| {
            crate::build(Request {
                interrupt: Some(interrupt),
                ..request
            })
        }))
        .map_err(|_| RustError::Interrupted)?
        .map_err(|error| match error {
            RustError::Engine(shikumi_engine::EngineError::Interrupted) => RustError::Interrupted,
            error => error,
        })?;
    let said = say(&report, out, err).map_err(RustError::Print);
    // the command ends once this returns, and the system takes back what the build spent whole:
    // freeing it first would cost about as long as making it did.
    std::mem::forget(report.spent);
    said
}

fn say(report: &Report, out: &mut impl Write, err: &mut impl Write) -> io::Result<()> {
    // what the compilers said comes first, as Cargo prints it before it finishes.
    for (_, printed) in &report.printed {
        err.write_all(printed.as_bytes())?;
        if !printed.ends_with('\n') {
            writeln!(err)?;
        }
    }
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
        let owner = match report.owner_keeps {
            0 => String::new(),
            keeps => format!(
                ", and the worktree's owner counts those of the {keeps} it keeps, in its log and \
                 its trace"
            ),
        };
        writeln!(
            err,
            "incremental sessions seeded: {} from the worktree's own, {} copied from it, {} from \
             store snapshots; {} work products reused from those the build kept{owner}",
            seeds.own, seeds.own_copy, seeds.snapshot, report.reused
        )?;
    }
    let executor = match report.executor {
        Executor::OwnedSandbox => "the owned sandbox",
        Executor::Derivation => "a derivation per unit",
    };
    let rooted = match &report.generation {
        Some(generation) => format!("rooted as {}", generation.link.display()),
        None => format!(
            "{} paths on their way to the store, which the worktree's ingest owner adds and roots",
            report.pending
        ),
    };
    writeln!(
        err,
        "{} units: {} ran with {executor}, {} reused; sent {} source bytes and {} output bytes; \
         {rooted}",
        report.units,
        report.ran,
        report.units - report.ran,
        report.source_bytes,
        report.output_bytes,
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
    use std::collections::BTreeSet;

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

    // a build starts its worktree's owner, and the benchmark harness waits for one, through this
    // command line, so each comes back from the parser as it was written.
    // an owner's command line parses back to the arguments it was written from, whichever
    // optional ones it gives, and names every argument `ingest` parses, so one added there
    // without a way to give it fails here.
    #[test]
    fn an_owner_s_invocation_parses_back_as_it_was_written() {
        // two keeps' arguments, one of them a path that isn't UTF-8.
        let keeps: Vec<OsString> = (0..2 * shikumi_engine::HandedKeep::ARGS)
            .map(|at| {
                if at == 1 {
                    std::os::unix::ffi::OsStringExt::from_vec(b"/slot/\xff".to_vec())
                } else {
                    OsString::from(format!("value {at}"))
                }
            })
            .collect();
        for (trace, wait, set_aside_only, keeps, hold_sockets) in [
            (
                Some(PathBuf::from("/t.ingest")),
                false,
                false,
                Vec::new(),
                Vec::new(),
            ),
            (None, true, false, Vec::new(), Vec::new()),
            (None, false, true, Vec::new(), Vec::new()),
            (None, false, false, keeps, vec![5, 6]),
        ] {
            let written = IngestArgs {
                worktree: PathBuf::from("/w"),
                socket: PathBuf::from("/s"),
                trace,
                wait,
                set_aside_only,
                keeps,
                hold_sockets,
            };
            let matches = ParsedIngest::command()
                .try_get_matches_from(std::iter::once(OsString::from(INGEST)).chain(written.args()))
                .unwrap();
            let parsed = ParsedIngest::from_arg_matches(&matches).unwrap().ingest;
            assert_eq!(parsed, written);
            let given: BTreeSet<&str> = written.given().iter().map(|(id, _)| *id).collect();
            let parses: BTreeSet<String> = ParsedIngest::command()
                .get_arguments()
                .map(|arg| arg.get_id().to_string())
                .filter(|id| id != "help")
                .collect();
            assert_eq!(
                parses,
                given
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<BTreeSet<_>>()
            );
        }
    }

    fn report(unwatched: Option<shikumi_engine::WatchLimit>) -> Report {
        Report {
            fallback: None,
            executor: Executor::OwnedSandbox,
            planning: crate::Planned::Cached,
            units: 1,
            ran: 1,
            source_bytes: 0,
            output_bytes: 0,
            generation: Some(shikumi_outputs::Generation {
                number: 1,
                link: PathBuf::from("/w/.shikumi/roots/generation-1"),
            }),
            pending: 0,
            seeding: crate::Seeding::Supported,
            warnings: Vec::new(),
            unwatched,
            host_variables: Vec::new(),
            seeds: shikumi_engine::Seeds::default(),
            reused: 0,
            owner_keeps: 0,
            executables: Vec::new(),
            printed: Vec::new(),
            spent: shikumi_engine::Spent::default(),
        }
    }

    // a build whose slots ran into an inotify limit says so once, naming the setting that lifts
    // it, and a build whose slots didn't says nothing of it.
    #[test]
    fn a_build_at_a_watch_limit_names_the_setting_once() {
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

    // a lint a workspace warns about shows when its crate builds, as Cargo shows it: what the
    // compiler printed for a unit that succeeded reaches the build's output whole.
    #[test]
    fn what_a_units_compiler_printed_is_shown() {
        let mut printed = report(None);
        printed.printed = vec![(
            "a-0.1.0-codegen".to_owned(),
            "warning: function `f` is never used\n".to_owned(),
        )];
        let mut err = Vec::new();
        say(&printed, &mut Vec::new(), &mut err).unwrap();
        let said = String::from_utf8(err).unwrap();
        assert!(
            said.starts_with("warning: function `f` is never used\n"),
            "{said}"
        );
    }
}
