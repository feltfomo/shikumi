//! `shikumi build`, which builds a Cargo workspace's units and roots them in the workspace, and
//! `shikumi ingest`, hidden, the worktree's ingest owner a build starts.

use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Args, CommandFactory, ValueEnum};
use shikumi_derivation::StoreDir;
use shikumi_engine::{Choice, Executor};
use shikumi_trace::Seed;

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
        long,
        help = "A descriptor holding the runs' keeps the build that started the owner handed it, each key's lock at the descriptor its keep names first"
    )]
    pub keeps: Option<std::os::fd::RawFd>,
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
            ("keeps", keeps.map(|fd| Given::Value(fd.to_string().into()))),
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

/// the worktree's ingest owner, whose work docs/architecture/execution.md lists under The owner's
/// work. it says on `out` how many work products the sessions it kept reused, and on `err` what it
/// couldn't do. `more` is upkeep of other caches the command that
/// started this owner composes in, run in the same lane after the owner's own, its lines said on
/// `err`. the backend names none of them.
pub fn ingest(
    args: IngestArgs,
    host: &shikumi_stat::Machine,
    out: &mut impl Write,
    err: &mut impl Write,
    more: &dyn Fn() -> Vec<String>,
) -> Result<(), RustError> {
    use shikumi_outputs::Generations;
    use shikumi_trace::{BuildLine, Chain, Trace};
    // the owner holds open what a build handed it, beside its own adds, so it makes the same room
    // as a build, before its runtime starts a thread.
    Room::make().say(err).map_err(RustError::Print)?;
    let (keeps, hold_sockets) = inherited(&args)?;
    // one thread, not a build's workers: no step of an owner's trace is held to the late bound,
    // which the bench reads in a build's trace alone.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| RustError::Start(format!("the async runtime: {error}")))?;
    // the owner writes generations with the keep count the build that named one gave.
    let generations = Generations::for_worktree(&args.worktree, NonZeroUsize::MIN);
    // the one read of the user's memory root an owner makes, which everything after is given.
    let memory = shikumi_state::memory::Root::find();
    let state = shikumi_state::StateDir::for_user().map_err(RustError::State)?;
    let locks = crate::build::locks(&state, memory.as_ref())?;
    let set_aside = crate::build::set_aside_in(&args.worktree, memory.as_ref());
    if args.set_aside_only {
        let running = runtime
            .block_on(shikumi_engine::running(&generations))
            .map_err(RustError::Engine)?;
        remove_set_aside(&set_aside, err)?;
        keep_memory(memory, &locks, None, err)?;
        say_upkeep(more, err)?;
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
    let store = std::sync::Arc::new(
        shikumi_transport::WorkerStore::new(
            shikumi_transport::Endpoint::Socket(args.socket),
            dir.clone(),
            connections,
        )
        .with_procfs(host.procfs.clone()),
    );
    let trace = std::sync::Arc::new(Trace::start());
    if args.trace.is_some() {
        trace.keep();
    }
    // its keeps' records wait on the same write lock a build's writes take, so its trace names
    // those waits as a build's does.
    let database = crate::build::traced_database(&state.database(), &trace)
        .map_err(RustError::State)?
        .with_boot(host.boot.clone());
    let cache = shikumi_cache::Cache::new(
        shikumi_cache::CacheDir::for_user().map_err(RustError::State)?,
        database.clone(),
    );
    let handed_keeps = !keeps.is_empty();
    let (ingested, kept, mut chain) = runtime.block_on(async {
        let mut owner = shikumi_engine::Owner::hold(
            store.clone(),
            database.clone(),
            dir,
            generations.dir(),
            shikumi_transport::WorkerHold::default(),
        )
        .await
        .map_err(RustError::Engine)?;
        let kept = owner.keep_runs(keeps, &trace).await;
        let mut chain = Chain::start();
        let ingested = owner
            .run(&trace, &mut chain)
            .await
            .map_err(RustError::Engine)?;
        Ok::<_, RustError>((ingested, kept, chain))
    })?;
    // the owner's own hold has what the build's held, and has rooted it, so the build's
    // connections can go.
    drop(hold_sockets);
    for warning in &kept.warnings {
        writeln!(err, "{warning}").map_err(RustError::Print)?;
    }
    if handed_keeps {
        writeln!(out, "{} {HANDED_REUSE}", kept.reused).map_err(RustError::Print)?;
    }
    if let Some(owing) = ingested.owing() {
        writeln!(err, "{owing}").map_err(RustError::Print)?;
    }
    let running = ingested.into_running();
    remove_set_aside(&set_aside, err)?;
    let handed: Vec<std::path::PathBuf> =
        shikumi_state::memory::every_work(memory.as_ref(), &state)
            .into_iter()
            .map(|work| work.handed)
            .collect();
    // what eviction lets go is chosen first, asking the store which it holds. the upkeep then
    // lets each go in its lane, last. a plan that fails costs this owner its eviction, never the
    // landing that follows, and a later owner plans again.
    let (evicting, past_bound) =
        match runtime.block_on(shikumi_cache::plan_eviction(&*store, &cache, None)) {
            Ok(planned) => planned,
            Err(error) => (
                Vec::new(),
                vec![format!("planning the cache's eviction: {error}")],
            ),
        };
    for warning in &past_bound {
        writeln!(err, "{warning}").map_err(RustError::Print)?;
    }
    let downloads = shikumi_engine::Fetching::every(&state, memory.as_ref());
    let caching = shikumi_cache::Caching {
        cache: &cache,
        handed: &handed,
        downloads: &downloads,
        evicting: &evicting,
    };
    let copied_bytes = keep_memory(memory, &locks, Some((caching, &trace)), err)?;
    say_upkeep(more, err)?;
    // the owner leaves the WAL copied into the database as far as readers allow, so it doesn't
    // grow across builds. a passive checkpoint waits for no reader, and the next one carries on.
    match database.checkpoint() {
        Ok(done) => {
            let pages = |pages: u64| Some(u32::try_from(pages).unwrap_or(u32::MAX));
            trace.step_detailed(
                &mut Chain::start(),
                (shikumi_trace::Step::Checkpoint, None),
                (done.ran.0.into(), done.ran.1.into()),
                shikumi_trace::SpanDetail {
                    spread: None,
                    wal_pages: pages(done.wal_frames),
                    copied_pages: pages(done.copied),
                    staging: None,
                },
            );
        }
        Err(error) => {
            writeln!(err, "checkpointing the state database: {error}").map_err(RustError::Print)?;
        }
    }
    // written while the owner still has the worktree's running lock, so a wait for its owners
    // reads it whole.
    if let Some(path) = &args.trace {
        trace.build(BuildLine {
            memory: None,
            blocking_pool: None,
            threads: None,
            daemon: runtime.block_on(crate::build::daemon_line(&trace, &mut chain, &store)),
            // an owner hands nothing over, so it commits no records of a build's outputs.
            records: None,
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: handed_keeps.then_some(kept.reused),
            // the trace fills it from what the owner recorded adding.
            added: Vec::new(),
            handed: None,
            waiting: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
            copied: Some(shikumi_trace::Copied {
                output_bytes: copied_bytes,
            }),
        });
        runtime.block_on(crate::build::write_trace(&trace, path))?;
    }
    drop(running);
    Ok(())
}

/// what the build that started this owner handed it across its exec, each at the descriptor its
/// arguments name. that's the runs' keeps, with their keys' locks, and the connections that hold
/// the build's temporary roots.
fn inherited(
    args: &IngestArgs,
) -> Result<(Vec<shikumi_engine::HandedKeep>, Vec<std::os::fd::OwnedFd>), RustError> {
    let handed = |what: String| RustError::Engine(shikumi_engine::EngineError::Handed(what));
    let mut keeps = Vec::new();
    if let Some(fd) = args.keeps {
        // SAFETY: the build left the keeps' file open at this descriptor for this process alone,
        // and nothing here opened or uses it.
        let adopted = unsafe { shikumi_engine::adopt(fd) };
        let file =
            adopted.map_err(|error| handed(format!("the keeps at descriptor {fd}: {error}")))?;
        let values = read_keeps(std::fs::File::from(file))
            .map_err(|error| handed(format!("the keeps at descriptor {fd}: {error}")))?;
        for values in values.chunks(shikumi_engine::HandedKeep::ARGS) {
            // SAFETY: the build that started this owner left each keep's lock open at the
            // descriptor its values name, for this process alone, and nothing here opened or
            // uses it.
            let keep = unsafe { shikumi_engine::HandedKeep::from_args(values) };
            keeps.push(keep.map_err(RustError::Engine)?);
        }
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

/// the runs' keeps a build hands the owner it starts, in an in-memory file rather than on the
/// owner's command line. Linux bounds a command line at a quarter of the stack limit, 2 MiB under
/// an 8 MiB one (Linux v7.3.1, fs/exec.c, `bprm_stack_limits`). a keep's values hold two paths,
/// and a build of thousands of crates hands thousands of keeps.
///
/// each value is ended by a NUL, which no path or other value holds, in the order
/// [`shikumi_engine::HandedKeep::args`] gives them, keep after keep. the file is closed on exec,
/// as the build's other descriptors are, until the owner's start clears that on it.
pub(crate) fn keeps_file(values: &[OsString]) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::unix::ffi::OsStrExt;
    let fd = rustix::fs::memfd_create("shikumi-keeps", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = io::BufWriter::new(std::fs::File::from(fd));
    for value in values {
        file.write_all(value.as_bytes())?;
        file.write_all(&[0])?;
    }
    let mut file = file.into_inner().map_err(io::IntoInnerError::into_error)?;
    // the owner reads from where the file's offset is, which its copy of the descriptor shares.
    io::Seek::rewind(&mut file)?;
    Ok(file.into())
}

/// the values [`keeps_file`] wrote, read from where `file`'s offset is to its end.
pub(crate) fn read_keeps(mut file: std::fs::File) -> io::Result<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut file, &mut bytes)?;
    let Some(values) = bytes.strip_suffix(&[0]) else {
        return match bytes.is_empty() {
            true => Ok(Vec::new()),
            false => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "its last value isn't ended by a NUL",
            )),
        };
    };
    Ok(values
        .split(|&byte| byte == 0)
        .map(|value| OsString::from_vec(value.to_vec()))
        .collect())
}

/// runs `more`, the composed upkeep, and says each line it gives on `err`. it fails nothing.
fn say_upkeep(more: &dyn Fn() -> Vec<String>, err: &mut impl Write) -> Result<(), RustError> {
    for line in more() {
        writeln!(err, "{line}").map_err(RustError::Print)?;
    }
    Ok(())
}

/// keeps the user's memory root `memory`, and lands and sweeps `caching`'s cache, giving the NAR
/// bytes it copied. it's an owner's last work, while it still holds its worktree's running lock,
/// so a wait for the worktree's owners waits for it too. what went wrong goes to `err` and fails
/// nothing. each part is a span of `trace`'s where there's one to write.
fn keep_memory(
    memory: Option<shikumi_state::memory::Root>,
    locks: &shikumi_state::locks::Locks,
    caching: Option<(shikumi_cache::Caching<'_>, &shikumi_trace::Trace)>,
    err: &mut impl Write,
) -> Result<u64, RustError> {
    let (warnings, copied) = match caching {
        Some((caching, trace)) => {
            let upkept = shikumi_engine::upkeep(memory, locks, caching, trace);
            (upkept.warnings, upkept.copied_bytes)
        }
        None => (shikumi_engine::upkeep_memory(memory, locks, None), 0),
    };
    for warning in warnings {
        writeln!(err, "{warning}").map_err(RustError::Print)?;
    }
    Ok(copied)
}

/// removes what builds set aside in each of `parents`, saying on `err` what went wrong. a tree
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

/// the room a build or an owner made for its open descriptors before anything else.
struct Room {
    raised: shikumi_descriptors::Raised,
    grown: std::io::Result<shikumi_descriptors::Grown>,
}

impl Room {
    /// raises the soft limit on open descriptors, then grows the table against the raised limit,
    /// while the process has its one thread.
    fn make() -> Self {
        let raised = shikumi_descriptors::raise_limit();
        let grown = shikumi_descriptors::grow_table();
        Self { raised, grown }
    }

    /// says on `err` what couldn't be done. a limit that couldn't be raised leaves the process
    /// where it started, which is enough for most workspaces, and a table that couldn't grow
    /// grows as it fills, slower, so both are warnings.
    fn say(&self, err: &mut impl Write) -> io::Result<()> {
        if let Some(error) = &self.raised.refused {
            writeln!(
                err,
                "the soft limit on open descriptors couldn't be raised from {}, so the build may \
                 run out of them: {error}",
                shikumi_descriptors::shown(self.raised.started.soft)
            )?;
        }
        if let Err(error) = &self.grown {
            writeln!(
                err,
                "the descriptor table couldn't grow ahead of the build, so it grows as it fills: \
                 {error}"
            )?;
        }
        Ok(())
    }
}

/// what a failed build says. Ctrl-C's stop is an interruption. a build whose own system call ran
/// out of descriptors says the limit it ran at, and a program that ran out doesn't count as one.
fn failed(error: RustError) -> RustError {
    match error {
        RustError::Engine(shikumi_engine::EngineError::Interrupted) => RustError::Interrupted,
        error if error.os_error().is_some_and(shikumi_descriptors::ran_out) => RustError::RanOut {
            error: Box::new(error),
            limit: shikumi_descriptors::RanOut(shikumi_descriptors::Limit::now()),
        },
        error => error,
    }
}

/// what a build does before anything else. the room for its descriptors is made while the
/// process has its one thread. only then does the data-parallel pool start, since limiting it
/// starts its threads at once, and the async runtime after it.
fn begin(cores: NonZeroUsize) -> Result<Room, RustError> {
    let room = Room::make();
    shikumi_parallel::limit(cores)
        .map_err(|error| RustError::Start(format!("the thread pool: {error}")))?;
    Ok(room)
}

/// `shikumi build`, its readers given `host`, the machine its binary made. it prints each binary
/// and test executable to `out` as `bin|test <package> <target> <path> <package directory>`,
/// tab-separated, and what happened to `err`.
pub fn run(
    args: BuildArgs,
    host: &shikumi_stat::Machine,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Result<(), RustError> {
    // the one read of the machine's cores a build makes: everything after is given it.
    let machine = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let cores = args.cores.unwrap_or(machine);
    begin(cores)?.say(err).map_err(RustError::Print)?;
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
        cores,
        keep: args.keep,
        trace: args.trace,
        rust_project: args.rust_project,
        // the command starts the worktree's owner as itself. one that can't find itself waits
        // for its adds.
        owner: std::env::current_exe().ok(),
        interrupt: None,
        machine: host.clone(),
    };
    let report = on_workers(
        &runtime(cores)?,
        shikumi_engine::interruptible(move |interrupt| {
            crate::build(Request {
                interrupt: Some(interrupt),
                ..request
            })
        }),
    )
    .map_err(|_| RustError::Interrupted)?
    .map_err(failed)?;
    let said = say(&report, out, err).map_err(RustError::Print);
    // the command ends once this returns, and the system takes back what the build spent whole:
    // freeing it first would cost about as long as making it did.
    std::mem::forget(report.spent);
    said
}

/// the runtime a build runs on, with a worker for each of the `cores` the build is given. each
/// worker's parks and unparks, and what woke each, go into the trace of the build it's running,
/// through the hooks [`shikumi_trace::watch_wakes`] sets. [`shikumi_parallel::runtime`] starts
/// its blocking pool's threads before the build does.
pub fn runtime(cores: NonZeroUsize) -> Result<tokio::runtime::Runtime, RustError> {
    runtime_then(cores, || {})
}

/// [`runtime`], running `after_park` each time a worker's park has been recorded, so a test can
/// act once a worker parks rather than guess when it has.
pub fn runtime_then(
    cores: NonZeroUsize,
    after_park: impl Fn() + Send + Sync + 'static,
) -> Result<tokio::runtime::Runtime, RustError> {
    shikumi_parallel::runtime(cores, |builder| {
        shikumi_trace::watch_wakes_then(builder, after_park, || {})
    })
    .map_err(|error| RustError::Start(format!("the async runtime: {error}")))
}

/// runs `work` to its end as a task on `runtime`'s workers. `block_on` would poll it on the
/// calling thread, which no worker steals from, so every step the build's own future takes would
/// wait for that one thread. a panic in it goes on unwinding here.
pub fn on_workers<F>(runtime: &tokio::runtime::Runtime, work: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match runtime.block_on(runtime.spawn(work)) {
        Ok(output) => output,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => unreachable!("nothing cancels the build's task: {error}"),
        },
    }
}

/// what follows the unit count in the summary a finished build ends with, which a reader of the
/// build's stderr can look for to tell a build that finished from one that failed first.
pub const UNITS: &str = " units: ";

pub(crate) fn say(report: &Report, out: &mut impl Write, err: &mut impl Write) -> io::Result<()> {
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
        writeln!(err, "warning: {warning}")?;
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
            "incremental sessions seeded: {} from the worktree's own, {} copied from it, {} \
             linked from another worktree's, {} adopted from a gone worktree's; {} work products \
             reused from those the build kept{owner}",
            seeds.of(Seed::Own),
            seeds.of(Seed::OwnCopy),
            seeds.of(Seed::Linked),
            seeds.of(Seed::Adopted),
            report.reused
        )?;
    }
    let executor = match report.executor {
        Executor::OwnedSandbox => "the owned sandbox",
        Executor::Derivation => "a derivation per unit",
    };
    let rooted = match &report.generation {
        Some(generation) => format!("rooted as {}", generation.link.display()),
        None => format!(
            "{} outputs handed to the cache, and a generation the worktree's ingest owner writes",
            report.handed
        ),
    };
    writeln!(
        err,
        "{}{UNITS}{} ran with {executor}, {} reused; sent {} source bytes and {} output bytes; \
         {rooted}",
        report.units,
        report.ran,
        report.units - report.ran,
        report.source_bytes,
        report.output_bytes,
    )?;
    for (unit, evidence) in &report.irreproducible {
        writeln!(
            err,
            "{unit} got no cutoff or cache hit: its output {}, so it isn't reproducible and \
             stays local",
            evidence.says()
        )?;
    }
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

    /// set in the process [`a_build_grows_its_descriptor_table_before_its_pool_starts`] checks
    /// the start order in.
    const BEGINNING: &str = "SHIKUMI_RUST_BEGINNING";

    // a build grows its descriptor table before anything starts a thread, the data-parallel pool
    // among them, since limiting the pool starts its threads and a table they share waits a grace
    // period to grow. it runs in a process of its own, whose pool nothing has started.
    #[test]
    fn a_build_grows_its_descriptor_table_before_its_pool_starts() {
        shikumi_testing::passes_alone("cli::tests::begin_alone", BEGINNING);
    }

    #[test]
    #[ignore = "run by a_build_grows_its_descriptor_table_before_its_pool_starts alone"]
    fn begin_alone() {
        if std::env::var_os(BEGINNING).is_none() {
            return;
        }
        let tasks = || std::fs::read_dir("/proc/self/task").unwrap().count();
        let before = tasks();
        let grown = begin(NonZeroUsize::new(4).unwrap()).unwrap().grown.unwrap();
        let after = tasks();
        assert!(
            after > before,
            "the pool started no threads, so nothing here tests the order"
        );
        assert_eq!(
            grown.threads.map(NonZeroUsize::get),
            Some(before),
            "the table grew with {:?} threads where the process had {before} before its pool, \
             which then started {} more",
            grown.threads,
            after - before
        );
    }

    // a build whose own system call ran out of descriptors says the limit it ran at. one whose
    // program ran out, and said so in its log, is the program's failure, and says nothing of the
    // build's limit.
    #[test]
    fn only_the_build_running_out_of_descriptors_is_blamed_on_its_limit() {
        let out = std::io::Error::from_raw_os_error(libc::EMFILE);
        let program = failed(RustError::Engine(shikumi_engine::EngineError::Unit {
            unit: "a".to_owned(),
            detail: format!("its program ended with exit status: 1:\nerror: {out}"),
        }));
        assert!(
            !matches!(program, RustError::RanOut { .. }),
            "a program's own EMFILE was blamed on the build: {program}"
        );
        let own = failed(RustError::Engine(shikumi_engine::EngineError::Io {
            path: PathBuf::from("/nix/store"),
            source: out,
        }));
        assert!(matches!(own, RustError::RanOut { .. }), "{own}");
        let released = failed(RustError::Engine(shikumi_engine::EngineError::Unreleased {
            unit: "a".to_owned(),
            why: shikumi_engine::Unreleased {
                what: "copying a out of b".to_owned(),
                errno: Some(libc::EMFILE),
            },
        }));
        assert!(matches!(released, RustError::RanOut { .. }), "{released}");
    }

    // a transport's own system call that ran out of descriptors is the build's running out, named
    // with its limit, through the engine or not. a command the transport ran that said so in its
    // stderr is that command's failure.
    #[test]
    fn a_transport_running_out_of_descriptors_is_blamed_on_the_build_s_limit() {
        let out = || std::io::Error::from_raw_os_error(libc::EMFILE);
        let connection = failed(RustError::Transport(
            shikumi_transport::TransportError::Connection {
                endpoint: "/nix/var/nix/daemon-socket/socket".to_owned(),
                source: out(),
            },
        ));
        assert!(
            matches!(connection, RustError::RanOut { .. }),
            "{connection}"
        );
        let engine = failed(RustError::Engine(shikumi_engine::EngineError::Transport(
            shikumi_transport::TransportError::Nar {
                path: "/nix/store/a".to_owned(),
                source: out(),
            },
        )));
        assert!(matches!(engine, RustError::RanOut { .. }), "{engine}");
        let command =
            <std::process::ExitStatus as std::os::unix::process::ExitStatusExt>::from_raw(1 << 8);
        let said = failed(RustError::Transport(
            shikumi_transport::TransportError::Failed {
                command: "nix-store --serve".to_owned(),
                status: command,
                stderr: format!("error: {}", out()),
                openings: Box::default(),
            },
        ));
        assert!(!matches!(said, RustError::RanOut { .. }), "{said}");
    }

    // the benchmark harness runs `shikumi build` through this command line, so every selection
    // and executor has to come back from the parser as it was written.
    #[test]
    fn an_invocation_parses_back_as_it_was_written() {
        for &selection in Selection::ALL {
            for &executor in Executor::ALL {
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

    // the keeps a build hands its owner come back from their file as they were written, a path
    // that isn't UTF-8 and an empty value among them, and a file cut short of its last NUL is
    // refused rather than read as fewer values.
    #[test]
    fn an_owner_reads_back_the_keeps_its_build_wrote() {
        let values: Vec<OsString> = (0..2 * shikumi_engine::HandedKeep::ARGS)
            .map(|at| match at {
                1 => std::os::unix::ffi::OsStringExt::from_vec(b"/slot/\xff".to_vec()),
                2 => OsString::new(),
                at => OsString::from(format!("value {at}")),
            })
            .collect();
        let read = read_keeps(std::fs::File::from(keeps_file(&values).unwrap())).unwrap();
        assert_eq!(read, values);
        assert_eq!(
            read_keeps(std::fs::File::from(keeps_file(&[]).unwrap())).unwrap(),
            Vec::<OsString>::new()
        );
        let mut cut = tempfile::tempfile().unwrap();
        cut.write_all(b"one\0two").unwrap();
        io::Seek::rewind(&mut cut).unwrap();
        assert!(read_keeps(cut).is_err(), "a file cut short was read whole");
    }

    // a build starts its worktree's owner, and the benchmark harness waits for one, through this
    // command line: it parses back to the arguments it was written from, whichever optional ones
    // it gives, and names every argument `ingest` parses, so one added there without a way to give
    // it fails here.
    #[test]
    fn an_owner_s_invocation_parses_back_as_it_was_written() {
        for (trace, wait, set_aside_only, keeps, hold_sockets) in [
            (
                Some(PathBuf::from("/t.ingest")),
                false,
                false,
                None,
                Vec::new(),
            ),
            (None, true, false, None, Vec::new()),
            (None, false, true, None, Vec::new()),
            (None, false, false, Some(7), vec![5, 6]),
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
            handed: 0,
            seeding: crate::Seeding::Supported,
            warnings: Vec::new(),
            unwatched,
            host_variables: Vec::new(),
            seeds: shikumi_engine::Seeds::default(),
            reused: 0,
            owner_keeps: 0,
            executables: Vec::new(),
            printed: Vec::new(),
            irreproducible: Vec::new(),
            spent: shikumi_engine::Spent::default(),
        }
    }

    // a unit whose derivation gives different bytes from one build to the next is named beside
    // the build's result, with why it got no cutoff or cache hit. a build with none says nothing
    // of it.
    #[test]
    fn a_unit_whose_output_differs_per_run_is_named_beside_the_result() {
        let mut marked = report(None);
        marked.irreproducible = vec![(
            "clock-0.1.0-build-run".to_owned(),
            shikumi_state::Evidence::Rebuilt,
        )];
        for (report, times) in [(marked, 1), (report(None), 0)] {
            let mut err = Vec::new();
            say(&report, &mut Vec::new(), &mut err).unwrap();
            let said = String::from_utf8(err).unwrap();
            let naming = said
                .lines()
                .filter(|line| {
                    line.starts_with("clock-0.1.0-build-run got no cutoff or cache hit")
                        && line.contains("differed from an earlier build's")
                })
                .count();
            assert_eq!(naming, times, "{said}");
        }
    }

    // a build warns of more than its warm state, so the label doesn't say what a warning is about.
    #[test]
    fn a_warning_isn_t_said_to_be_of_warm_state() {
        let mut warned = report(None);
        warned.warnings = vec!["3 of the build's downloads waited".to_owned()];
        let mut err = Vec::new();
        say(&warned, &mut Vec::new(), &mut err).unwrap();
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.lines()
                .any(|line| line == "warning: 3 of the build's downloads waited"),
            "{err}"
        );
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
    // the summary's text, which readers of a build's stderr look for, is the marker's.
    #[test]
    fn the_summary_holds_the_units_marker() {
        let mut err = Vec::new();
        say(&report(None), &mut Vec::new(), &mut err).unwrap();
        let said = String::from_utf8(err).unwrap();
        assert!(
            said.contains("1 units: 1 ran with the owned sandbox, 0 reused; sent 0 source bytes"),
            "{said}"
        );
        assert!(said.contains(&format!("1{UNITS}1 ran with")), "{said}");
    }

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
