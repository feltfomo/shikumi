//! the `shikumi-bench` command. it parses each subcommand's arguments into the library's types,
//! then prints what the library reads or appends the records it measures.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufWriter, Write};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};

use shikumi_bench::bar::BarFixture;
use shikumi_bench::baseline::{self, BaselineConfig, CargoTools, Isolation};
use shikumi_bench::cargo_path::CargoPath;
use shikumi_bench::counts::Counted;
use shikumi_bench::fixture::checkout::{Checkout, Checkouts};
use shikumi_bench::fixture::overhead::{Action, Shape, UnitGraph};
use shikumi_bench::identity::Toolchain;
use shikumi_bench::record::{Record, Scenario, Selection};
use shikumi_bench::{measure, store};
use shikumi_contract::{Identifier, Text};
use shikumi_fixtures::rust_workspace::{
    Edit, LargeCrateParams, Percent, RustWorkspace, RustWorkspaceParams,
};

#[derive(Debug, Parser)]
#[command(name = "shikumi-bench", version, about = "Shikumi's benchmark harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    /// the daemon's cgroup, by its path in the unified hierarchy, such as
    /// `/system.slice/nix-daemon.service`. every measurement charges its CPU to the job beside the
    /// job's own cgroup's, since a daemon's work for a build runs in the daemon's cgroup.
    #[arg(long, global = true)]
    daemon_cgroup: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(about = "Generate a fixture", subcommand)]
    Generate(Generate),
    #[command(
        about = "Build generated workspaces with plain Cargo through every scenario and append one record per build"
    )]
    CargoBaseline(BaselineArgs),
    #[command(
        about = "Check that every line of a records file is a valid record whose fixture regenerates to the digest it names"
    )]
    Validate {
        #[arg(help = "A JSON lines file of records")]
        records: PathBuf,
        #[arg(
            help = "A checkout fixture's directory, for the records that name its label",
            long,
            value_name = "LABEL=DIR",
            value_parser = labelled
        )]
        checkout: Vec<(Identifier, PathBuf)>,
    },
    #[command(
        about = "Measure the store's own operations; these fill or collect the store, so they run only where it's declared disposable",
        subcommand
    )]
    Store(StoreCommand),
    #[command(
        hide = true,
        about = "Print the member sources a plan of a workspace names, a store path a line; a cold row's start runs it on a copy of its checkout"
    )]
    MemberSources {
        #[arg(help = "The copy's Cargo.toml", long)]
        manifest_path: PathBuf,
        #[arg(help = "The toolchain directory the row's builds use", long)]
        toolchain: PathBuf,
        #[arg(help = "The row's selection", long, value_parser = named::<Selection>)]
        selection: Selection,
    },
    #[command(
        about = "Build the overhead fixture through the engine and append one record per build, or trace a build that finds an earlier one's work"
    )]
    Overhead(OverheadArgs),
    #[command(
        about = "Time `shikumi build` on generated workspaces, each new to the store, and append one cold record per build"
    )]
    Backend(BackendArgs),
    #[command(
        about = concat!(
            "Time `shikumi build` against Cargo with incremental on through every Rust scenario, ",
            "taking turns in each round, and append one record per build"
        ),
        subcommand
    )]
    Bar(Box<BarCommand>),
    #[command(
        about = concat!(
            "Build a generated workspace cold with Cargo and with `shikumi build`, make an edit, ",
            "and set one crate's rustc under each side by side: every argument, variable and ",
            "working directory that differs, and the files it created, renamed or removed, by ",
            "directory and filesystem"
        )
    )]
    CompareRustc(CompareArgs),
    #[command(
        about = concat!(
            "The bar's verdict from records: each edit row's medians and ranges, machine CPU, ",
            "rounds won and the range test, failing a row whose builds waited for what their ",
            "traces didn't say"
        )
    )]
    Verdict {
        #[arg(
            help = concat!(
                "A JSON lines file of one job's records, with a label for the rows, such as the ",
                "environment it was taken in; a label given to several files takes the rounds ",
                "of each, paired within its own file"
            ),
            long,
            value_name = "LABEL=FILE",
            value_parser = labelled,
            required = true
        )]
        records: Vec<(Identifier, PathBuf)>,
        #[arg(
            help = concat!(
                "A JSON lines file of the last campaign's records, labelled as the same ",
                "environment's records are, whose rows each row is set beside"
            ),
            long,
            value_name = "LABEL=FILE",
            value_parser = labelled
        )]
        baseline: Vec<(Identifier, PathBuf)>,
        #[arg(
            help = concat!(
                "A JSON lines file of a bar's operation counts, labelled as its records are, ",
                "whose rows are set out per crate built after the times"
            ),
            long,
            value_name = "LABEL=FILE",
            value_parser = labelled
        )]
        counts: Vec<(Identifier, PathBuf)>,
    },
    #[command(
        about = concat!(
            "Print how a build's trace started its units, as `bar late`'s starts line, then name ",
            "every step that started later than its recorded reasons allow, failing when there's one"
        )
    )]
    Waits {
        #[arg(help = "A trace `shikumi build --trace` wrote")]
        trace: PathBuf,
    },
    #[command(
        about = concat!(
            "Count each perf.data file's records by type on every core, writing the totals perf ",
            "report --stats gives beside each file as <file>.stats.txt"
        )
    )]
    PerfStats {
        #[arg(help = "The perf.data files", required = true)]
        files: Vec<PathBuf>,
    },
    #[command(
        about = concat!(
            "Measure what the build trace's recording costs: a wait line's record and write, ",
            "what watching adds to a poll, what the runtime's poll hooks add to a task poll, and ",
            "what the additions journal adds to an addition, in nanoseconds, with the machine's ",
            "load beside them"
        )
    )]
    TraceCost {
        #[arg(
            help = "How many times each cost is repeated",
            long,
            default_value_t = 200_000
        )]
        count: u32,
        #[arg(
            help = "The directory the measured journal is written in and removed from, on the filesystem a build's trace goes to",
            long
        )]
        journal_dir: PathBuf,
    },
    #[command(
        about = concat!(
            "Record a command's run as samples of every CPU's and process's CPU time beside the ",
            "Nix build activities on its stderr, or break a record down by step"
        ),
        subcommand
    )]
    Cores(CoresCommand),
    #[command(
        about = "Print the published JSON schemas, or write each to its tracked path under a repository root"
    )]
    Schema {
        #[arg(help = "The repository root to write the schemas under", long)]
        write: Option<PathBuf>,
    },
    #[command(
        about = "The store paths a build's additions journal names, one a line. A journal left behind is a build ended before it wrote its trace"
    )]
    Journal {
        #[arg(help = "The journal, the build's trace path with .added after it")]
        path: PathBuf,
    },
    #[command(
        about = concat!(
            "Make a repository's registry document once through the registry's library, as ",
            "`shikumi registry document --trace` does, its keyed-copy stage's work by kind ",
            "recorded or not, so a profile reads what recording that work costs; the layer and ",
            "the evaluator come from the environment the installed `shikumi` sets"
        )
    )]
    RegistryStage {
        #[arg(help = "The repository's root", long)]
        root: PathBuf,
        #[arg(help = "Where the run's trace is written", long)]
        trace: PathBuf,
    },
}

/// what `--output-bytes` means, where a graph is generated and where one is measured.
const OUTPUT_BYTES: &str =
    "How long each unit's output is, cut from copies of its program; empty without it";

const LINES: &str = "How many short lines each unit prints, its output empty; none without it";

const CARGO: &str = "The cargo program the Cargo builds run";

/// what an overhead fixture's units do.
#[derive(Debug, Clone, Copy, Args)]
struct DoesArgs {
    #[arg(help = OUTPUT_BYTES, long)]
    output_bytes: Option<NonZeroU64>,
    #[arg(help = LINES, long, conflicts_with = "output_bytes")]
    lines: Option<NonZeroU32>,
}

impl DoesArgs {
    fn action(self) -> Action {
        match self.lines {
            Some(lines) => Action::PrintedLines { lines },
            None => Action::sized(self.output_bytes),
        }
    }
}

#[derive(Debug, Subcommand)]
enum Generate {
    #[command(about = "A seeded Cargo workspace")]
    RustWorkspace {
        #[command(flatten)]
        workspace: WorkspaceArgs,
        #[arg(help = "Directory to create; it must not exist or be empty", long)]
        out: PathBuf,
    },
    #[command(about = "A graph of units whose builders do nothing")]
    Overhead {
        #[arg(long, value_enum)]
        shape: Shape,
        #[arg(long)]
        units: NonZeroU32,
        #[command(flatten)]
        does: DoesArgs,
        #[arg(help = "File to write the unit graph to", long)]
        out: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum CoresCommand {
    #[command(
        about = concat!(
            "Run a command, its stdout passed through, sampling every CPU and process every ",
            "100 ms and keeping the build activities `--log-format internal-json` prints on its ",
            "stderr; every other stderr line is passed through. Exits as the command did"
        )
    )]
    Record {
        #[arg(help = "File to write the record to", long)]
        out: PathBuf,
        #[arg(
            help = "The command and its arguments, after `--`",
            last = true,
            required = true
        )]
        command: Vec<String>,
    },
    #[command(
        about = concat!(
            "Break a record down by step: each build, the command's own process tree, and what ",
            "no step owns, adding up to the machine's busy CPU, then cores busy over time"
        )
    )]
    Read {
        #[arg(help = "A record `cores record` wrote")]
        record: PathBuf,
        #[arg(
            help = "How wide each bucket of cores busy over time is",
            long,
            default_value = "1000"
        )]
        bucket_ms: NonZeroU64,
        #[arg(
            help = "A trace the recorded command wrote, whose spans and the stretches between them are read against its CPU by program",
            long
        )]
        trace: Option<PathBuf>,
        #[arg(
            help = "A cargo `--timings` report of a build the recorded command ran, whose chain of units is read against its CPU",
            long,
            requires = "timings_from"
        )]
        timings: Option<PathBuf>,
        #[arg(
            help = "The job step the record marks as that build's start, which the report's times count from",
            long
        )]
        timings_from: Option<String>,
        #[arg(
            help = "The bar's records of the recorded job, each of whose timed builds' timers is read for what the machine wrote through it",
            long
        )]
        records: Option<PathBuf>,
    },
    #[command(
        about = concat!(
            "Read several runs' traces against their records' CPU by program, as `cores read ",
            "--trace` reads one, each run's parts and then every run's summed by step"
        )
    )]
    Parts {
        #[arg(
            help = "A record `cores record` wrote, paired by order with a --trace",
            long = "record",
            required = true
        )]
        records: Vec<PathBuf>,
        #[arg(
            help = "The trace the command of the --record at the same place wrote",
            long = "trace",
            required = true
        )]
        traces: Vec<PathBuf>,
    },
    #[command(
        about = concat!(
            "Print a record's time rule, the job's wall as its timed builds, its owner waits, its ",
            "lead builds and everything else, as `cores read` prints it first, and fail when ",
            "everything else is more than the timed builds, owner waits and lead builds"
        )
    )]
    Check {
        #[arg(help = "A record `cores record` wrote")]
        record: PathBuf,
    },
    #[command(
        about = concat!(
            "Print a program's time on a CPU inside each system call, and how often it switched ",
            "out inside each, over each of a record's job steps, from system-wide captures with ",
            "kernel chains on the monotonic clock, which need no tracefs"
        )
    )]
    Syscalls {
        #[arg(help = "A record `cores record` wrote")]
        record: PathBuf,
        #[arg(
            help = concat!(
                "A `perf record -a -e cpu-clock -c <ns> -g --kernel-callchains -k CLOCK_MONOTONIC ",
                "--no-buildid` capture taken over the record's command"
            ),
            long
        )]
        cpu: PathBuf,
        #[arg(
            help = concat!(
                "A `perf record -a -e context-switches -c 1 -g --kernel-callchains -k ",
                "CLOCK_MONOTONIC --no-buildid` capture taken over the same command"
            ),
            long
        )]
        switches: Option<PathBuf>,
        #[arg(
            help = "The program whose calls are read, by its main thread's name",
            long,
            default_value = "rustc"
        )]
        program: String,
        #[command(flatten)]
        symbols: KernelSymbols,
    },
    #[command(
        about = concat!(
            "Print a job step's start or end on stderr, as the line `cores record` keeps, so a ",
            "job script marks its steps without spelling the line out"
        )
    )]
    Mark {
        #[arg(value_enum)]
        edge: shikumi_bench::cores::Edge,
        #[arg(help = "The step's name; an end closes the latest open start of the same name")]
        name: String,
    },
    #[command(
        about = concat!(
            "Run a command as a job step counted in a cgroup of its own under the job's, which ",
            "`cores record` reads exactly; where it can't be, the step runs uncounted and the ",
            "record says why. Exits as the command did"
        )
    )]
    Step {
        #[arg(help = "The step's name")]
        name: String,
        #[arg(
            help = "The command and its arguments, after `--`",
            last = true,
            required = true
        )]
        command: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum StoreCommand {
    #[command(
        about = "Fill the store with small rooted paths until it holds at least --paths, unmeasured"
    )]
    Populate {
        #[command(flatten)]
        session: SessionArgs,
        #[arg(long)]
        paths: u64,
        #[arg(
            help = "Paths added and rooted per manifest",
            long,
            default_value = "10000"
        )]
        batch: NonZeroU32,
    },
    #[command(
        about = "Collect garbage over the whole store while a worktree's root generations keep part of a fresh unit set, and append one record per collection"
    )]
    Gc {
        #[command(flatten)]
        cell: CellArgs,
        #[arg(
            help = "A control: add the generations' manifests without rooting them, so the record refuses the collection",
            long
        )]
        unrooted: bool,
    },
    #[command(
        about = "Free the same store as gc by one candidate-scoped `nix store delete --skip-live`, naming what the worktree stopped rooting, and append one record per delete"
    )]
    Delete {
        #[command(flatten)]
        cell: CellArgs,
        #[arg(
            help = "Units the kept generations still root, named among the candidates",
            long,
            default_value = "100"
        )]
        rooted_candidates: u32,
        #[arg(
            help = "Name one unrooted unit and nothing else, for the call's fixed cost",
            long,
            conflicts_with = "rooted_candidates"
        )]
        one_path: bool,
    },
    #[command(
        about = "Time adding one fresh NAR of each size through the worker store at one frame size, a tab-separated line per add on stdout"
    )]
    Frames {
        #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET, help = "The daemon's socket")]
        socket: PathBuf,
        #[arg(help = "The bytes of a NAR in each frame", long)]
        frame: NonZeroUsize,
        #[arg(
            help = "Each NAR's file size in bytes, comma-separated",
            long,
            value_delimiter = ','
        )]
        sizes: Vec<u64>,
        #[arg(long, default_value = "5")]
        rounds: u32,
        #[arg(
            help = "The daemon's cgroup directory, whose cpu.stat is read around each add",
            long
        )]
        daemon_cgroup: Option<PathBuf>,
        #[arg(help = "Put in every NAR, so no add finds its path valid", long)]
        salt: String,
    },
    #[command(
        about = "Read what `store frames` wrote: each NAR size at each frame size, its rounds' medians, a line each"
    )]
    FramesRead {
        #[arg(help = "The files `store frames` wrote", required = true)]
        files: Vec<PathBuf>,
    },
}

/// where the readers of a capture's kernel chains name its frames from: the one place the host's
/// symbols reach them, which a reading of another boot's capture or a test points elsewhere.
#[derive(Debug, Args)]
struct KernelSymbols {
    #[arg(
        help = "The kernel's symbols for the boot the captures were taken in, as /proc/kallsyms lists them",
        long,
        default_value = "/proc/kallsyms"
    )]
    kallsyms: PathBuf,
}

/// what every record of a run carries about the run: the code it measured with and its place in
/// its campaign.
#[derive(Debug, Args)]
struct RunArgs {
    #[arg(
        help = "The full hash of the Shikumi commit taking the measurement",
        long
    )]
    commit: String,
    #[arg(help = "Which run of its campaign this is, from 0", long)]
    repetition: u32,
}

impl RunArgs {
    fn identity(&self) -> Result<shikumi_bench::record::RunIdentity, String> {
        Ok(shikumi_bench::record::RunIdentity {
            commit: shikumi_bench::record::Commit::new(self.commit.clone())
                .map_err(|e| format!("--commit: {e}"))?,
            repetition: self.repetition,
            built: None,
            placement: None,
        })
    }
}

/// what a measured cell needs, whichever way it frees the store.
#[derive(Debug, Args)]
struct CellArgs {
    #[command(flatten)]
    run: RunArgs,
    #[command(flatten)]
    session: SessionArgs,
    #[arg(
        help = "Unit paths added fresh for each collection",
        long,
        default_value = "20000"
    )]
    units: NonZeroU32,
    #[arg(
        help = "Root generations written over the units, as successive builds",
        long,
        default_value = "4"
    )]
    builds: NonZeroU32,
    #[arg(help = "Generations the worktree keeps", long, default_value = "2")]
    keep: NonZeroUsize,
    #[arg(long, default_value_t = 1)]
    iterations: u32,
    #[arg(help = "Records file to append to", long)]
    out: PathBuf,
    #[arg(help = "Machine name to record instead of the host name", long)]
    machine: Option<String>,
}

#[derive(Debug, Args)]
struct SessionArgs {
    #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET)]
    socket: PathBuf,
    #[arg(
        help = "Directory for root links; it has to outlive the run for populated paths to stay",
        long
    )]
    work_dir: PathBuf,
    #[arg(long, default_value = "4")]
    connections: NonZeroUsize,
}

impl SessionArgs {
    fn session(self) -> store::Session {
        store::Session {
            socket: self.socket,
            work_dir: self.work_dir,
            connections: self.connections,
        }
    }
}

/// a value of a contract type, named as the contract names it, so the command line takes the
/// names the records carry and holds no list of its own.
fn named<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_json::from_value(serde_json::Value::String(text.to_owned())).map_err(|e| e.to_string())
}

/// what every subcommand that times `shikumi build` on generated workspaces takes.
#[derive(Debug, Args)]
struct ShikumiArgs {
    #[command(flatten)]
    run: RunArgs,
    #[arg(
        help = "Which targets to build, as a record names the selection",
        long,
        default_value = "default",
        value_parser = named::<Selection>
    )]
    selection: Selection,
    #[arg(
        help = "Where the Nix ran, as a record names it",
        long,
        value_parser = named::<shikumi_bench::record::NixEnvironment>
    )]
    nix_environment: shikumi_bench::record::NixEnvironment,
    #[arg(
        help = concat!(
            "The checkout measured, whose flake's shikumi and rust-toolchain packages are the ",
            "only --shikumi and --toolchain a run takes"
        ),
        long
    )]
    checkout: PathBuf,
    #[arg(help = "The shikumi command to time", long, default_value = "shikumi")]
    shikumi: PathBuf,
    #[arg(
        help = "The Rust toolchain directory the command builds with",
        long,
        env = shikumi_rust::TOOLCHAIN_VARIABLE
    )]
    toolchain: PathBuf,
    #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET)]
    socket: PathBuf,
    #[arg(help = "Units run at once", long, default_value = "4")]
    slots: NonZeroUsize,
    #[arg(help = "Directory for each build's workspace, state and trace", long)]
    work_dir: PathBuf,
    #[arg(
        help = "The machine's name in the records; the host name if unset",
        long
    )]
    machine: Option<String>,
    #[arg(help = "JSON lines file the records are appended to", long)]
    out: PathBuf,
}

/// what a measurement through `shikumi build` takes from its command line.
struct ShikumiParts {
    shikumi: shikumi_bench::backend::Shikumi,
    work_dir: PathBuf,
    /// the records file.
    out: PathBuf,
}

impl ShikumiArgs {
    /// what the measured checkout builds.
    fn built(&self, toolchain: Toolchain) -> Result<shikumi_bench::identity::Built, String> {
        shikumi_bench::identity::Built::of(&self.checkout, toolchain, &self.toolchain)
    }

    /// `built` is what the measured checkout builds, the one shikumi and toolchain a run may
    /// measure.
    fn parts(self, built: shikumi_bench::identity::Built) -> Result<ShikumiParts, String> {
        built.check(&self.shikumi, &self.toolchain)?;
        let name = self
            .machine
            .map(Text::new)
            .transpose()
            .map_err(|e| format!("--machine: {e}"))?;
        let shikumi = shikumi_bench::backend::Shikumi {
            selection: self.selection,
            shikumi: self.shikumi,
            toolchain: self.toolchain,
            slots: self.slots,
            socket: self.socket,
            cargo_home: None,
            machine: measure::machine(name).map_err(|e| format!("describing this machine: {e}"))?,
            environment: self.nix_environment,
            run: shikumi_bench::record::RunIdentity {
                built: Some(built),
                ..self.run.identity()?
            },
        };
        Ok(ShikumiParts {
            shikumi,
            work_dir: self.work_dir,
            out: self.out,
        })
    }
}

#[derive(Debug, Args)]
struct BackendArgs {
    #[command(flatten)]
    shikumi: ShikumiArgs,
    #[command(flatten)]
    workspace: WorkspaceArgs,
    #[arg(
        help = "The executor, as a trace names it",
        long,
        value_parser = named::<shikumi_trace::Executor>
    )]
    executor: shikumi_trace::Executor,
    #[arg(
        help = "Builds to time; each one's workspace is generated from the seed plus its number",
        long,
        default_value = "3"
    )]
    iterations: u32,
}

/// what each round of the bar builds, by the fixture kind a record names.
#[derive(Debug, Subcommand)]
enum BarCommand {
    #[command(about = "Each round's workspace generated from the seed plus the round's number")]
    RustWorkspace {
        #[command(flatten)]
        bar: BarArgs,
        #[command(flatten)]
        workspace: WorkspaceArgs,
    },
    #[command(
        about = concat!(
            "Each round a commit of a checkout fixture's repository, ",
            "salted with the salt plus the round's number"
        )
    )]
    Checkout {
        #[command(flatten)]
        bar: BarArgs,
        #[command(flatten)]
        checkout: CheckoutArgs,
    },
    #[command(
        about = concat!(
            "Each Shikumi build's timeline from the job's records and kept traces: per stage and ",
            "workspace, its late steps and what their time went to, with what no line covers as ",
            "unaccounted; and, with a system-wide capture, each late step's kernel side"
        )
    )]
    Late {
        #[command(flatten)]
        job: JobArgs,
        #[arg(
            help = "A system-wide perf capture of context switches with kernel chains, on the monotonic clock",
            long
        )]
        switches: Option<PathBuf>,
        #[arg(
            help = "A system-wide perf capture of sched:sched_waking with kernel chains, on the monotonic clock, naming what woke a worker off its CPU and when it was runnable again",
            long
        )]
        wakes: Option<PathBuf>,
        #[arg(
            help = "A system-wide perf capture of cpu-clock at a fixed period (-c) with kernel chains, on the monotonic clock, naming what each late step's worker ran: in the kernel by its innermost frames, or in the program",
            long
        )]
        cpu: Option<PathBuf>,
        #[command(flatten)]
        symbols: KernelSymbols,
    },
    #[command(
        about = concat!(
            "Each timed build's major faults by the file each read and where it lived, its ",
            "threads' time switched out before each, and its fault and switch counts beside its ",
            "wall, over its timer, its first 50 ms and each late step, Shikumi's and Cargo's in ",
            "the same rounds"
        )
    )]
    Faults {
        #[command(flatten)]
        job: JobArgs,
        #[arg(
            help = "The job's `cores record`, whose samples give each process's parent",
            long
        )]
        cores: PathBuf,
        #[arg(
            help = "A copy of /proc/self/mountinfo taken while the captures ran, which says what filesystem each mapped file's device is",
            long
        )]
        mounts: PathBuf,
        #[arg(
            help = "A system-wide perf capture of major faults with their addresses (-c 1 -d), on the monotonic clock",
            long
        )]
        faults: PathBuf,
        #[arg(
            help = "A system-wide perf capture of context switches (-c 1), on the monotonic clock",
            long
        )]
        switches: PathBuf,
    },
    #[command(
        about = concat!(
            "Break each thread's whole window in a per-thread perf capture down: on its CPU, ",
            "waiting for a CPU, and off it by the kernel chain sampled before each switch-out, ",
            "with what no record covers as the remainder"
        )
    )]
    Thread {
        #[arg(
            help = "A per-thread perf capture recorded with --switch-events and kernel chains on its context-switch samples, on the monotonic clock",
            long
        )]
        capture: PathBuf,
        #[arg(
            help = "A thread to read, by its tid; once per thread, every thread the capture followed when none is given",
            long
        )]
        tid: Vec<i64>,
        #[arg(
            help = "Where the window starts, in ns on the capture's clock; each thread's first record when not given",
            long
        )]
        from_ns: Option<u64>,
        #[arg(
            help = "Where the window ends, in ns on the capture's clock; each thread's last record when not given",
            long
        )]
        to_ns: Option<u64>,
        #[arg(
            help = "How many kernel frames past the scheduler's name a stretch off its CPU",
            long,
            default_value = "3"
        )]
        frames: usize,
        #[arg(
            help = "The perf program that reads the capture",
            long,
            default_value = "perf"
        )]
        perf: PathBuf,
    },
    #[command(
        about = concat!(
            "Sum each of a job's Shikumi builds' tool time by how its units ran: the executor, and in ",
            "the owned sandbox whether a unit was fused with its pair and seeded from a session, ",
            "and the work its program did, by the step its spans time, ",
            "beside the build's memory word, from the job's records and kept traces"
        )
    )]
    Units {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = concat!(
            "Compare each unit's rustc under Shikumi with the same unit's under Cargo, from a cold ",
            "row's rounds built on the comparison toolchain with --cargo-rustc and --traces: per ",
            "unit, wall and CPU under each tool, which differ past both spreads and how, the ",
            "seconds lost on Shikumi's critical path and off it, and the flags that differ"
        )
    )]
    Compared {
        #[arg(
            help = "The job's records file, as the bar wrote it, which holds each build's wall",
            long
        )]
        records: PathBuf,
        #[arg(
            help = "The directory the job kept its builds' traces and Cargo's stderr in, its --traces",
            long
        )]
        traces: PathBuf,
        #[arg(help = "The Shikumi build to compare, as the job's rows name it", long)]
        candidate: String,
    },
    #[command(
        about = concat!(
            "Name what each of a job's builds built: per row and round, Cargo's and each Shikumi ",
            "build's built, skipped and expected units against Cargo's count, and the units each ",
            "Shikumi build ran outside a build from nothing, from the job's records and kept traces"
        )
    )]
    Built {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = concat!(
            "Break the end of each of a job's Shikumi builds down, from its last tool's exit to its ",
            "last span's end, by the steps inside it, with what no span covers as the remainder, ",
            "from the job's records and kept traces"
        )
    )]
    Tail {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = concat!(
            "Check each of a job's Shikumi builds kept its outputs off the store, from the job's ",
            "records and kept traces: no output bytes sent, no cached output added, and no ",
            "executable copied where the memory root runs programs; fails when one is broken"
        )
    )]
    Structure {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = concat!(
            "Break each timed Shikumi build's hold of its store paths down by the Nix daemon: its ",
            "time on its CPU and its switches off it, by kernel stack, from a job's kept traces and ",
            "system-wide captures, with the rest of the hold a remainder"
        )
    )]
    Hold {
        #[command(flatten)]
        job: JobArgs,
        #[arg(
            help = "A system-wide perf capture of cpu-clock at a fixed period (-c) with kernel chains, on the monotonic clock",
            long
        )]
        cpu: PathBuf,
        #[arg(
            help = "A system-wide perf capture of context switches with kernel chains, on the monotonic clock",
            long
        )]
        switches: PathBuf,
        #[command(flatten)]
        symbols: KernelSymbols,
    },
    #[command(
        about = concat!(
            "Count the Nix daemon's switches off its CPU while each ingest owner waited on it, by ",
            "kernel stack and round, from a job's system-wide capture and its observer's daemoncpu lines"
        )
    )]
    Owner {
        #[arg(
            help = "The observer's perf-extra.tsv, whose daemoncpu lines are the owner waits",
            long
        )]
        extra: PathBuf,
        #[arg(
            help = "A system-wide perf capture of context switches with kernel chains, on the monotonic clock",
            long
        )]
        switches: PathBuf,
        #[command(flatten)]
        symbols: KernelSymbols,
    },
    #[command(
        about = "What each Shikumi build's new sessions held of the sessions before them, by inode, by bytes and by name, from a bar's --session-manifests"
    )]
    SessionChanges {
        #[arg(help = "A file a bar's --session-manifests wrote", long)]
        manifests: PathBuf,
    },
    #[command(
        about = "Each timed Shikumi build's waits for its worktree's keep in flight, beside the keep of the same unit its lead builds' owners made: its length, its end against the wait, its walk, hash, record and writeback, its stretch from hash to record split by its writer's other records, waits and earlier transactions' writebacks, and its record's transaction, from a job's kept traces"
    )]
    SeedWaits {
        #[command(flatten)]
        job: JobArgs,
        #[arg(
            help = "The job's cores record, for the machine's stall over each waited keep's record",
            long
        )]
        cores: Option<PathBuf>,
    },
    #[command(
        about = "Each timed Shikumi build's connect and hold steps split along the last daemon connection each opened: before it began opening, its socket, its greeting and from its greeting to the step's end, with a remainder, and beside them the process that served it and the worker that started the step, from a job's kept traces"
    )]
    DaemonWaits {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = "Each second-worktree row's timed Shikumi build set beside its lead's, unit by unit: whether both made the unit into the same derivation, what the second's lookup found, and whether the lead's records had committed before the second looked, with the gap, from a job's kept traces"
    )]
    BesideLead {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = "Each timed Shikumi build's checkpoints of the state database's WAL, and its owner's: when each ran, how long, the WAL's pages and the pages it copied, from a job's kept traces"
    )]
    Checkpoints {
        #[command(flatten)]
        job: JobArgs,
    },
    #[command(
        about = "Each timed Shikumi build's spans of one of the build's own steps, each run placed on what the trace says it waited on meanwhile, beside whether the build held anything, from a job's kept traces"
    )]
    StepParts {
        #[command(flatten)]
        job: JobArgs,
        #[arg(help = "The step, as a trace names it, such as state", long, value_parser = step_named)]
        step: shikumi_trace::Step,
    },
    #[command(
        about = "Each timed Shikumi build's steps on its critical path over a threshold, each beside every span of the round's other Shikumi processes over it, the time none covers, the build's lock waits in it on the holds that cover them, and the machine's stall on storage I/O over it; then every checkpoint of the rounds' traces with the timed builds it ran beside, from a job's kept traces"
    )]
    Beside {
        #[command(flatten)]
        job: JobArgs,
        #[arg(
            help = "The shortest stretch of a step on the critical path to read, in milliseconds",
            long
        )]
        over_ms: u64,
        #[arg(
            help = "The job's cores record, for the machine's stall over each long step",
            long
        )]
        cores: Option<PathBuf>,
    },
    #[command(
        about = "Each timed Shikumi build's waits for admission on its critical path, of 1 ms or more: who held the admissions over each, with their heights against the waiter's and how long each still waited for its place, the admissions granted to others meanwhile, each admission given back with the slot that let it go and the grant it went to, and the machine's stall over the wait, then each row's total with every shorter holder's setup counted once, from a job's kept traces and cores record"
    )]
    Admission {
        #[command(flatten)]
        job: JobArgs,
        #[arg(help = "The job's cores record, as `cores record` wrote it", long)]
        cores: PathBuf,
    },
    #[command(
        about = "What the owners of each timed Shikumi build did after it returned: the sessions they kept and each part of their upkeep, from a job's kept traces"
    )]
    OwnerWork {
        #[command(flatten)]
        job: JobArgs,
    },
}

/// what a breakdown reads of a job: the records the bar wrote and the traces it kept.
#[derive(Debug, Args)]
struct JobArgs {
    #[arg(help = "The job's records file, as the bar wrote it", long)]
    records: PathBuf,
    #[arg(
        help = "The directory the job kept its builds' traces in, its --traces",
        long
    )]
    traces: PathBuf,
}

impl JobArgs {
    fn records(&self) -> Result<Vec<Record>, String> {
        read_records(&self.records)
    }
}

#[derive(Debug, Args)]
struct CompareArgs {
    #[command(flatten)]
    shikumi: ShikumiArgs,
    #[command(flatten)]
    workspace: WorkspaceArgs,
    #[arg(
        help = "The editing scenario whose edit is made before the compared builds, by its record name",
        long,
        value_parser = editing
    )]
    scenario: Edit,
    #[arg(
        help = "The crate whose rustc is compared, as rustc's --crate-name gives it",
        long
    )]
    crate_name: String,
}

/// the edit of the editing scenario a record names `name`.
fn editing(name: &str) -> Result<Edit, String> {
    shikumi_bench::bar::ROWS
        .iter()
        .find(|scenario| scenario.name() == name)
        .and_then(|scenario| scenario.edit())
        .ok_or_else(|| format!("{name} isn't an editing scenario of the bar"))
}

fn compare_rustc(args: CompareArgs) -> Result<(), String> {
    let built = args.shikumi.built(Toolchain::Rust)?;
    let ShikumiParts {
        shikumi,
        work_dir,
        out,
    } = args.shikumi.parts(built)?;
    let comparing = shikumi_bench::compare::Comparing {
        workspace: args.workspace.generate()?,
        edit: args.scenario,
        crate_name: args.crate_name,
        cargo: CargoTools::of(&shikumi.toolchain)?,
        shikumi,
        work_dir,
        memory: memory(),
    };
    let shown = current_thread()?.block_on(shikumi_bench::compare::compare(&comparing))?;
    fs::write(&out, &shown).map_err(|e| format!("writing {}: {e}", out.display()))?;
    print!("{shown}");
    Ok(())
}

#[derive(Debug, Args)]
struct BarArgs {
    #[command(flatten)]
    shikumi: ShikumiArgs,
    #[arg(help = "Rounds to time", long, default_value = "3")]
    rounds: u32,
    #[arg(
        help = concat!(
            "The executor every Shikumi build is timed under, as a trace names it; a bar of ",
            "derivations has no row in a copy of its own"
        ),
        long,
        default_value = "owned-sandbox",
        value_parser = named::<shikumi_trace::Executor>
    )]
    executor: shikumi_trace::Executor,
    #[arg(
        help = concat!(
            "Rounds after the timed ones whose builds' calls are counted, which slows them, so ",
            "they give counts and no records"
        ),
        long,
        default_value = "1"
    )]
    counted_rounds: u32,
    #[arg(
        help = concat!(
            "Start no round, timed or counted, this many seconds after the first one started; ",
            "the first always runs, and a round that started always finishes"
        ),
        long
    )]
    start_rounds_within: Option<u64>,
    #[arg(
        help = "A JSON lines file to append each counted build's operation counts to",
        long
    )]
    counts: PathBuf,
    #[arg(
        help = concat!(
            "A JSON lines file to append Cargo's critical path in each timed round's builds to, ",
            "from an untimed build of each with --timings in a copy of its own"
        ),
        long
    )]
    cargo_paths: Option<PathBuf>,
    #[arg(
        help = concat!(
            "Build both sides with the checkout's comparison-toolchain, whose rustc is the ",
            "bench's timer, Cargo given its rustc as RUSTC, for `bar compared` to read from the ",
            "kept traces; --toolchain is that package then"
        ),
        long
    )]
    comparison: bool,
    #[arg(
        help = concat!(
            "A directory to keep every Shikumi build's trace in, as ",
            "round-<n>-<scenario>-<candidate>.jsonl, the candidate named as its rows name it, ",
            "and every Cargo build's stderr, as round-<n>-<scenario>-cargo.stderr"
        ),
        long
    )]
    traces: Option<PathBuf>,
    #[arg(
        help = concat!(
            "A JSON lines file to append, after each timed round's cold build and each edit of its ",
            "sequence, a manifest of each Shikumi build's sessions to, taken once the build's ",
            "owner is done and outside every timer, for `bar session-changes`"
        ),
        long
    )]
    session_manifests: Option<PathBuf>,
    #[arg(
        help = concat!(
            "A diagnostic: one of Shikumi's own directories, as a record names it, placed for the ",
            "first Shikumi build under a directory of its own, as <directory>=<place>; that ",
            "build's records name the placement, and the verdict shows them only as diagnostics"
        ),
        long = "place",
        value_parser = placed
    )]
    place: Vec<(shikumi_bench::placement::Placeable, PathBuf)>,
    #[arg(
        help = concat!(
            "A diagnostic: a row each round times, by name, the cold row and the rows in a copy ",
            "of their own the only ones it takes; the cold row always runs, and every row runs ",
            "where none is given"
        ),
        long = "row",
        value_parser = named::<Scenario>
    )]
    rows: Vec<Scenario>,
    #[arg(
        help = concat!(
            "Hold a round back from this many bytes in use on the filesystem a path is on, as ",
            "<path>=<bytes>: delete what the rounds before it added first if it would reach them, ",
            "and stop if it still would"
        ),
        long = "stop-at-used",
        value_parser = stopping
    )]
    disk_stop: Option<shikumi_bench::bar::DiskStop>,
    #[arg(
        help = concat!(
            "Leave what the rounds added in the store, each round's paths listed in ",
            "round-<n>-added.txt beside its traces, for a caller that deletes them with its others ",
            "in one call; a disk stop makes room by deleting, so it can't be given with this"
        ),
        long = "leave-added",
        conflicts_with = "disk_stop"
    )]
    leave_added: bool,
    #[command(flatten)]
    second: SecondArgs,
}

/// a second Shikumi build a bar times beside the first, in the same rounds and against the same
/// Cargo builds: another checkout's, refused unless its checkout builds it as the first's is, or
/// the first's own build placed otherwise.
#[derive(Debug, Args)]
struct SecondArgs {
    #[arg(
        help = concat!(
            "A diagnostic: one of Shikumi's own directories, as a record names it, placed for the ",
            "second build alone, as <directory>=<place>; without --second-checkout the second ",
            "build is the first's, placed so"
        ),
        long = "second-place",
        value_parser = placed
    )]
    second_place: Vec<(shikumi_bench::placement::Placeable, PathBuf)>,
    #[arg(
        help = concat!(
            "A second checkout whose build is timed in the same rounds as --checkout's, each ",
            "paired with the same Cargo build, and compared with the first as a diagnostic"
        ),
        long,
        requires_all = ["second_shikumi", "second_toolchain"]
    )]
    second_checkout: Option<PathBuf>,
    #[arg(
        help = "The second checkout's shikumi command",
        long,
        requires = "second_checkout"
    )]
    second_shikumi: Option<PathBuf>,
    #[arg(
        help = "The second checkout's Rust toolchain directory",
        long,
        requires = "second_checkout"
    )]
    second_toolchain: Option<PathBuf>,
}

impl SecondArgs {
    /// the second checkout with the toolchain given for it, where there's one.
    fn checkout(&self) -> Option<(&Path, &Path)> {
        self.second_checkout
            .as_deref()
            .zip(self.second_toolchain.as_deref())
    }

    /// the second build, as `first` is but for `built`, what its own checkout builds, and where
    /// it's placed. none without either.
    fn shikumi(
        self,
        first: &shikumi_bench::backend::Shikumi,
        built: Option<shikumi_bench::identity::Built>,
    ) -> Result<Option<shikumi_bench::backend::Shikumi>, String> {
        let placement = shikumi_bench::placement::Placement::new(self.second_place)?
            .named()
            .cloned();
        let second = match (built, self.second_shikumi, self.second_toolchain) {
            (Some(built), Some(shikumi), Some(toolchain)) => {
                built.check(&shikumi, &toolchain)?;
                if Some(&built) == first.run.built.as_ref() {
                    return Err("--second-checkout builds what --checkout does".to_owned());
                }
                shikumi_bench::backend::Shikumi {
                    shikumi,
                    toolchain,
                    run: shikumi_bench::record::RunIdentity {
                        built: Some(built),
                        placement,
                        ..first.run.clone()
                    },
                    ..first.clone()
                }
            }
            _ if placement.is_none() => return Ok(None),
            _ if placement == first.run.placement => {
                return Err(
                    "--second-place places the first build's directories as --place does"
                        .to_owned(),
                );
            }
            _ => shikumi_bench::backend::Shikumi {
                run: shikumi_bench::record::RunIdentity {
                    placement,
                    ..first.run.clone()
                },
                ..first.clone()
            },
        };
        Ok(Some(second))
    }
}

/// a step by the name a trace gives it.
fn step_named(text: &str) -> Result<shikumi_trace::Step, String> {
    shikumi_trace::Step::named(text).ok_or_else(|| format!("no step is named {text}"))
}

/// a disk stop, `<path>=<bytes>`: the filesystem `path` is on, and the bytes in use there no
/// round may reach.
fn stopping(text: &str) -> Result<shikumi_bench::bar::DiskStop, String> {
    let (at, used) = text
        .split_once('=')
        .ok_or_else(|| format!("{text}: not <path>=<bytes>"))?;
    let used = used
        .parse()
        .map_err(|e| format!("{text}: the bytes in use: {e}"))?;
    Ok(shikumi_bench::bar::DiskStop {
        at: PathBuf::from(at),
        used,
        read: shikumi_bench::bar::blocks_at,
    })
}

/// a `--place` value, `<directory>=<place>`, with the directory as a record names it.
fn placed(text: &str) -> Result<(shikumi_bench::placement::Placeable, PathBuf), String> {
    let (what, at) = text
        .split_once('=')
        .ok_or_else(|| format!("{text}: not <directory>=<place>"))?;
    Ok((named(what)?, PathBuf::from(at)))
}

#[derive(Debug, Args)]
struct CheckoutArgs {
    #[arg(
        help = concat!(
            "The checkout fixture's directory: `repository`, and `edits/<edit>/path` and ",
            "`edits/<edit>/contents` for every edit"
        ),
        long
    )]
    fixture: PathBuf,
    #[arg(help = "The name the records give the repository, an identifier", long)]
    label: String,
    #[arg(help = "The checkout's commit to build, as Git names it", long)]
    revision: String,
    #[arg(
        help = "The workspace's manifest, from the repository's root",
        long,
        default_value = "Cargo.toml"
    )]
    manifest: String,
    #[arg(
        help = concat!(
            "The first round's salt; each later round adds its number, ",
            "and a salt the store has seen gives rows a record refuses"
        ),
        long
    )]
    salt: u64,
    #[arg(
        help = concat!(
            "A Cargo home holding every registry crate the commit's lock names, ",
            "which both candidates use offline"
        ),
        long
    )]
    cargo_home: PathBuf,
}

#[derive(Debug, Args)]
struct OverheadArgs {
    #[command(flatten)]
    run: RunArgs,
    #[arg(
        help = "The graph's shape, as a record names it",
        long,
        value_parser = named::<Shape>
    )]
    shape: Shape,
    #[arg(long)]
    units: NonZeroU32,
    #[command(flatten)]
    does: DoesArgs,
    #[arg(
        help = "The executor, as a trace names it",
        long,
        value_parser = named::<shikumi_trace::Executor>
    )]
    executor: shikumi_trace::Executor,
    #[arg(long, default_value = "5")]
    iterations: u32,
    #[arg(
        help = "Where the Nix ran, as a record names it",
        long,
        value_parser = named::<shikumi_bench::record::NixEnvironment>
    )]
    nix_environment: shikumi_bench::record::NixEnvironment,
    #[arg(
        help = "The static busybox every unit runs, at <package>/bin/busybox",
        long
    )]
    busybox: PathBuf,
    #[arg(
        help = "The Rust toolchain directory whose witness every derivation starts with",
        long,
        env = shikumi_rust::TOOLCHAIN_VARIABLE
    )]
    toolchain: PathBuf,
    #[arg(long, default_value = shikumi_transport::LOCAL_SOCKET)]
    socket: PathBuf,
    #[arg(
        help = "Directory for each build's state, roots and sandbox runs",
        long
    )]
    work_dir: PathBuf,
    #[arg(
        help = "Units run at once, and connections per transport pool",
        long,
        default_value = "4"
    )]
    slots: NonZeroUsize,
    #[arg(
        help = "The machine's name in the records; the host name if unset",
        long
    )]
    machine: Option<String>,
    #[arg(
        help = "JSON lines file the records are appended to",
        long,
        required_unless_present = "again",
        conflicts_with = "again"
    )]
    out: Option<PathBuf>,
    #[arg(
        help = "Build once untimed, then time a second build changed this way, and write its trace instead of a record",
        long,
        value_parser = named::<shikumi_bench::overhead::Again>,
        requires = "traces"
    )]
    again: Option<shikumi_bench::overhead::Again>,
    #[arg(
        help = concat!(
            "Directory each timed build's trace is written to, one file per iteration: ",
            "each recorded build's, or with --again the second build's"
        ),
        long
    )]
    traces: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct WorkspaceArgs {
    #[arg(long)]
    seed: u64,
    #[arg(long, default_value = "24")]
    crates: NonZeroU32,
    #[arg(long, default_value = "4")]
    depth: NonZeroU32,
    #[arg(long, default_value = "3")]
    dependencies_per_crate: NonZeroU32,
    #[arg(long, default_value = "4")]
    modules_per_crate: NonZeroU32,
    #[arg(long, default_value = "12")]
    functions_per_module: NonZeroU32,
    #[arg(long, default_value_t = 25)]
    generic_percent: u8,
    #[command(flatten)]
    large: Option<LargeArgs>,
}

/// the large crate's options, all three or none. each is optional on its own, so leaving the
/// group out gives `None`. naming any one of them makes the group present, and the group then
/// requires the other two (clap_derive 4.6.7, src/derives/args.rs, `gen_constructor`;
/// clap_builder 4.6.7, src/parser/validator.rs, `Validator::gather_requires`).
#[derive(Debug, Args)]
#[group(multiple = true, requires_all = ["large_modules", "large_functions_per_module", "large_dependencies"])]
struct LargeArgs {
    #[arg(
        help = "Modules in the large crate; leave all three large options out for none",
        long,
        required = false
    )]
    large_modules: NonZeroU32,
    #[arg(long, required = false)]
    large_functions_per_module: NonZeroU32,
    #[arg(long, required = false)]
    large_dependencies: NonZeroU32,
}

#[derive(Debug, Args)]
struct BaselineArgs {
    #[command(flatten)]
    run: RunArgs,
    #[command(flatten)]
    workspace: WorkspaceArgs,
    #[arg(long, default_value_t = 1)]
    iterations: u32,
    #[arg(help = "Scratch directory for the generated workspaces", long)]
    work_dir: PathBuf,
    #[arg(help = "Records file to append to", long)]
    out: PathBuf,
    #[arg(help = "Machine name to record instead of the host name", long)]
    machine: Option<String>,
    #[arg(help = CARGO, long, default_value = "cargo")]
    cargo: PathBuf,
    #[arg(
        help = "Which targets Cargo builds, as a record names the selection",
        long,
        default_value = "default",
        value_parser = named::<Selection>
    )]
    selection: Selection,
}

impl WorkspaceArgs {
    fn generate(&self) -> Result<RustWorkspace, String> {
        let large_crate = self.large.as_ref().map(|large| LargeCrateParams {
            modules: large.large_modules,
            functions_per_module: large.large_functions_per_module,
            dependencies: large.large_dependencies,
        });
        let params = RustWorkspaceParams {
            crates: self.crates,
            depth: self.depth,
            dependencies_per_crate: self.dependencies_per_crate,
            modules_per_crate: self.modules_per_crate,
            functions_per_module: self.functions_per_module,
            generic_percent: Percent::new(self.generic_percent).map_err(|e| e.to_string())?,
            large_crate,
        };
        RustWorkspace::generate(self.seed, params).map_err(|e| e.to_string())
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Some(cgroup) = cli.daemon_cgroup {
        measure::charge_daemon(cgroup);
    }
    match run(cli.command) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("shikumi-bench: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<ExitCode, String> {
    let ran = match command {
        Command::Generate(Generate::RustWorkspace { workspace, out }) => {
            let workspace = workspace.generate()?;
            let tree = workspace.render();
            tree.write_new(&out)
                .map_err(|e| format!("writing {}: {e}", out.display()))?;
            println!("{}", tree.digest());
            Ok(())
        }
        Command::Generate(Generate::Overhead {
            shape,
            units,
            does,
            out,
        }) => {
            let graph = UnitGraph::generate(shape, units, does.action());
            fs::write(&out, graph.to_canonical_json())
                .map_err(|e| format!("writing {}: {e}", out.display()))?;
            println!("{}", graph.digest());
            Ok(())
        }
        Command::CargoBaseline(args) => cargo_baseline(args),
        Command::Validate { records, checkout } => validate(&records, checkout),
        Command::Store(command) => store_command(command),
        Command::MemberSources {
            manifest_path,
            toolchain,
            selection,
        } => {
            let dir = shikumi_derivation::StoreDir::default();
            let sources =
                shikumi_bench::downloads::member_sources(&manifest_path, &toolchain, selection)?;
            let mut out = BufWriter::new(io::stdout().lock());
            for path in sources {
                writeln!(out, "{}", dir.display(&path)).map_err(|e| e.to_string())?;
            }
            out.flush().map_err(|e| e.to_string())
        }
        Command::Overhead(args) => overhead(args),
        Command::Backend(args) => backend(args),
        Command::Bar(args) => bar(*args),
        Command::CompareRustc(args) => compare_rustc(args),
        Command::Waits { trace } => waits(&trace),
        Command::PerfStats { files } => perf_stats(&files),
        Command::TraceCost { count, journal_dir } => trace_cost(count, &journal_dir),
        Command::Verdict {
            records,
            baseline,
            counts,
        } => verdict(&records, &baseline, &counts),
        Command::Cores(command) => return cores(command),
        Command::Schema { write } => schema(write),
        Command::Journal { path } => journal(&path),
        Command::RegistryStage { root, trace } => registry_stage(&root, &trace),
    };
    ran.map(|()| ExitCode::SUCCESS)
}

fn journal(path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let paths =
        shikumi_trace::read_journal(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    for added in paths {
        println!("{added}");
    }
    Ok(())
}

/// one registry document through the library, its trace written however the run went, as the
/// `shikumi` command writes one.
fn registry_stage(root: &Path, trace: &Path) -> Result<(), String> {
    let tracing = std::sync::Arc::new(shikumi_trace::Trace::start());
    let produced =
        shikumi_registry::produce::Producer::from_environment(&shikumi_rust::Machine::here())
            .map_err(|e| e.to_string())?
            .with_trace(tracing.clone())
            .document(root, None);
    let finished = tracing.finish().map_err(|e| e.to_string())?;
    let mut lines = Vec::new();
    finished.write(&mut lines).map_err(|e| e.to_string())?;
    fs::write(trace, lines).map_err(|e| format!("writing {}: {e}", trace.display()))?;
    produced.map(drop).map_err(|e| e.to_string())
}

fn cores(command: CoresCommand) -> Result<ExitCode, String> {
    use shikumi_bench::cores;
    match command {
        CoresCommand::Record { out, command } => {
            let recorded = cores::record(&out, &command)?;
            let cpu = recorded.recorder_cpu.user_ns + recorded.recorder_cpu.system_ns;
            eprintln!(
                "cores record: the recorder used {:.3} CPU s over the run's {:.3} s, {:.3} cores",
                cpu as f64 / 1e9,
                recorded.wall_ns as f64 / 1e9,
                cpu as f64 / recorded.wall_ns.max(1) as f64
            );
            // the record's end line keeps the command's exact exit. this process fails with it.
            match recorded.exit.code() {
                0 => Ok(ExitCode::SUCCESS),
                code => Err(format!(
                    "the recorded command failed with exit {code}, and its record is in {}",
                    out.display()
                )),
            }
        }
        CoresCommand::Read {
            record,
            bucket_ms,
            trace,
            timings,
            timings_from,
            records,
        } => {
            let parsed = read_record(&record)?;
            let bucket_ns = bucket_ms
                .checked_mul(NonZeroU64::new(shikumi_bench::MS).expect("a millisecond isn't zero"))
                .ok_or("--bucket-ms is too long")?;
            println!("{}", cores::TimeSplit::of(&parsed));
            println!("{}", cores::RestSplit::of(&parsed));
            let broken = cores::breakdown(&parsed, bucket_ns);
            print!("{}", cores::render(&broken));
            print!(
                "{}",
                cores::render_compaction(&cores::compaction(&parsed, &broken.job_steps))
            );
            print!(
                "{}",
                cores::render_kernel(&cores::kernel(&parsed, &broken.job_steps))
            );
            print!(
                "{}",
                cores::render_memory(&cores::memory(&parsed, &broken.job_steps))
            );
            print!("{}", cores::render_io(&cores::io(&parsed)));
            print!(
                "{}",
                cores::render_stall(&parsed, &cores::stall(&parsed, &broken.job_steps))
            );
            if let Some(records) = records {
                let records = read_records(&records)?;
                // a timer runs from the first sample that listed its build's process, within a
                // sample's interval of its start, for the record's wall.
                let windows: Vec<cores::Window> = records
                    .iter()
                    .zip(shikumi_bench::faults::timers(&records, &parsed).each)
                    .filter_map(|(record, timer)| {
                        let timer = timer.ok()?;
                        let side = match record.candidate().mechanism {
                            shikumi_bench::record::Mechanism::Cargo => "Cargo".to_owned(),
                            _ => format!("Shikumi {}", shikumi_bench::placement::of_record(record)),
                        };
                        Some(cores::Window {
                            label: format!(
                                "round {} {} {side}",
                                record.iteration(),
                                record.scenario().name()
                            ),
                            from_ns: timer.seen_ns,
                            to_ns: timer.seen_ns + record.wall_time_ns(),
                        })
                    })
                    .collect();
                print!(
                    "{}",
                    cores::render_timer_writes(&cores::timer_writes(&parsed.samples, &windows))
                );
            }
            if let Some(trace) = trace {
                let text = fs::read_to_string(&trace)
                    .map_err(|e| format!("reading {}: {e}", trace.display()))?;
                let lines = shikumi_bench::traces::read(&text)
                    .map_err(|e| format!("{}: {e}", trace.display()))?
                    .lines;
                let parts = broken
                    .parts(&cores::windows(&lines))
                    .with_stagings(&cores::stagings(&lines));
                print!("{}", cores::render_spans(&parts));
            }
            if let (Some(report), Some(step)) = (timings, timings_from) {
                let text = fs::read_to_string(&report)
                    .map_err(|e| format!("reading {}: {e}", report.display()))?;
                let windows = cores::chain_in(&parsed, &text, &step)
                    .map_err(|e| format!("{}: {e}", report.display()))?;
                print!(
                    "{}",
                    cores::render_chain(&broken, &windows, parsed.header.cpus)
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        CoresCommand::Syscalls {
            record,
            cpu,
            switches,
            program,
            symbols,
        } => {
            let parsed = read_record(&record)?;
            let broken = cores::breakdown(
                &parsed,
                NonZeroU64::new(shikumi_bench::MS).expect("a millisecond isn't zero"),
            );
            let steps = cores::syscalls(
                &broken.job_steps,
                &cpu,
                switches.as_deref(),
                &symbols.kallsyms,
                &program,
            )?;
            print!("{}", cores::render_syscalls(&program, &steps));
            Ok(ExitCode::SUCCESS)
        }
        CoresCommand::Parts { records, traces } => {
            if records.len() != traces.len() {
                return Err(format!(
                    "{} records and {} traces: each --record needs the --trace its command wrote",
                    records.len(),
                    traces.len()
                ));
            }
            let mut runs = Vec::with_capacity(records.len());
            let mut memories = Vec::with_capacity(records.len());
            for (record, trace) in records.iter().zip(&traces) {
                let parsed = read_record(record)?;
                let broken = cores::breakdown(&parsed, NonZeroU64::new(1_000_000_000).unwrap());
                let text = fs::read_to_string(trace)
                    .map_err(|e| format!("reading {}: {e}", trace.display()))?;
                let lines = shikumi_bench::traces::read(&text)
                    .map_err(|e| format!("{}: {e}", trace.display()))?
                    .lines;
                let parts = broken
                    .parts(&cores::windows(&lines))
                    .with_stagings(&cores::stagings(&lines));
                println!("\n{} with {}", record.display(), trace.display());
                print!("{}", cores::render_spans(&parts));
                let memory = cores::memory(&parsed, &[]);
                print!("{}", cores::render_memory(&memory));
                runs.push(parts);
                memories.extend(memory);
            }
            print!("{}", cores::render_together(&cores::Together::of(&runs)));
            print!(
                "{}",
                cores::render_memory(&cores::together(&memories).into_iter().collect::<Vec<_>>())
            );
            Ok(ExitCode::SUCCESS)
        }
        CoresCommand::Check { record } => {
            let split = cores::TimeSplit::of(&read_record(&record)?);
            println!("{split}");
            match split.holds() {
                true => Ok(ExitCode::SUCCESS),
                false => Err(format!("{}: {split}", record.display())),
            }
        }
        // one write, so another process's stderr line can't land inside the mark.
        CoresCommand::Mark { edge, name } => io::stderr()
            .lock()
            .write_all(cores::mark_line(edge, name)?.as_bytes())
            .map(|()| ExitCode::SUCCESS)
            .map_err(|e| format!("writing the mark: {e}")),
        // a step exits as its command did, code for code, rather than failing as one.
        CoresCommand::Step { name, command } => {
            let exit = cores::step(name, &command)?;
            Ok(ExitCode::from(u8::try_from(exit.code()).unwrap_or(1)))
        }
    }
}

fn read_record(record: &Path) -> Result<shikumi_bench::cores::Record, String> {
    let text =
        fs::read_to_string(record).map_err(|e| format!("reading {}: {e}", record.display()))?;
    shikumi_bench::cores::read(&text).map_err(|e| format!("{}: {e}", record.display()))
}

fn verdict(
    records: &[(Identifier, PathBuf)],
    baseline: &[(Identifier, PathBuf)],
    counts: &[(Identifier, PathBuf)],
) -> Result<(), String> {
    let read = |files: &[(Identifier, PathBuf)]| -> Result<Vec<_>, String> {
        let mut measured = Vec::new();
        for (job, (label, path)) in (0..).zip(files) {
            let file =
                fs::File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
            for (index, line) in io::BufReader::new(file).lines().enumerate() {
                let line = line.map_err(|e| format!("reading {}: {e}", path.display()))?;
                let record = Record::from_json_line(&line)
                    .map_err(|e| format!("{}:{}: {e}", path.display(), index + 1))?;
                measured.extend(shikumi_bench::verdict::Measured::of(
                    label.as_str(),
                    job,
                    &record,
                ));
            }
        }
        Ok(measured)
    };
    let measured = read(records)?;
    let rows = shikumi_bench::verdict::rows(&measured, &read(baseline)?);
    print!("{}", shikumi_bench::verdict::render(&rows));
    print!(
        "\nthe machine through each round, over both candidates' builds:\n\n{}",
        shikumi_bench::verdict::render_conditions(&measured)
    );
    let between = shikumi_bench::verdict::between(&measured);
    if !between.is_empty() {
        print!(
            "\nShikumi candidates against each other, each on its own salted copy of the round's \
             one workload, paired within each round, judging neither:\n\n{}",
            shikumi_bench::verdict::render_between(&between)
        );
    }
    let mut counted = Vec::new();
    for (label, path) in counts {
        let file = fs::File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
        for (index, line) in io::BufReader::new(file).lines().enumerate() {
            let line = line.map_err(|e| format!("reading {}: {e}", path.display()))?;
            let one = Counted::from_json_line(&line)
                .map_err(|e| format!("{}:{}: {e}", path.display(), index + 1))?;
            counted.extend(shikumi_bench::verdict::CountedBuild::of(
                label.as_str(),
                &one,
            ));
        }
    }
    if !counted.is_empty() {
        print!(
            "\noperations per build, and per crate it builds:\n\n{}",
            shikumi_bench::verdict::render_counts(&counted)
        );
    }
    Ok(())
}

/// every record of a job's records file, as the bar wrote them.
fn read_records(records: &Path) -> Result<Vec<Record>, String> {
    let text =
        fs::read_to_string(records).map_err(|e| format!("reading {}: {e}", records.display()))?;
    text.lines()
        .enumerate()
        .map(|(index, line)| {
            Record::from_json_line(line)
                .map_err(|e| format!("{}:{}: {e}", records.display(), index + 1))
        })
        .collect()
}

fn late(
    job: &JobArgs,
    files: Option<shikumi_bench::late::CaptureFiles>,
    cpu: Option<&Path>,
    kallsyms: &Path,
) -> Result<(), String> {
    let (records, traces) = (job.records()?, job.traces.as_path());
    let started = std::time::Instant::now();
    let (builds, capture) = shikumi_bench::progress::reading("bar late", || {
        shikumi_bench::late::read_job(&records, traces, files.as_ref(), cpu, kallsyms)
    })?;
    // on stderr, so the breakdown on stdout stays the same for the same job however long it took.
    eprintln!(
        "bar late: read in {:.3} s on {} threads",
        started.elapsed().as_secs_f64(),
        shikumi_parallel::threads()
    );
    if let Some(capture) = &capture {
        eprintln!(
            "bar late: the system-wide capture read in {:.3} s",
            capture.timing.system.as_secs_f64()
        );
        eprintln!(
            "bar late: then {} reads past the late steps' windows in {:.3} s",
            capture.timing.widenings,
            capture.timing.widened.as_secs_f64()
        );
    }
    let named: Vec<shikumi_bench::late::Named<'_>> = builds
        .iter()
        .map(shikumi_bench::late::Build::named)
        .collect();
    print!("{}", shikumi_bench::late::render_timeline(&named));
    if let Some(breakdown) = shikumi_bench::late::breakdown(&builds, capture.as_ref()) {
        print!("\n{breakdown}");
    }
    if cpu.is_some() {
        print!("{}", shikumi_bench::late::render_on_cpu(&builds));
    }
    Ok(())
}

fn trace_cost(count: u32, journal_dir: &Path) -> Result<(), String> {
    let before = shikumi_bench::frames::load(Path::new(shikumi_bench::frames::LOADAVG))?;
    let costs = shikumi_bench::trace_cost::measure(count, journal_dir)?;
    let after = shikumi_bench::frames::load(Path::new(shikumi_bench::frames::LOADAVG))?;
    println!(
        "over {} repetitions each: a wait line's record {:.1} ns, of which making the line, {} \
         bytes, {:.1} ns and the rest, its append among it, {:.1} ns; the trace's finish a wait \
         {}; on a trace of the same waits, the finish's wait log take, merging the parts and \
         building each line, {}, the whole finish short of it by {:.1} ns; its write {:.1} ns; \
         watching a poll {:.1} ns; the runtime's poll hooks {:.1} ns a task poll; the finish's \
         wait for the polls under way {:.1} us, {:.1} us at most; journaling an addition {:.1} ns; \
         load before {before}, after {after}",
        costs.count,
        costs.record_ns,
        costs.line_bytes,
        costs.line_ns,
        costs.record_ns - costs.line_ns,
        spent_step(costs.finish),
        spent_step(costs.finish_take),
        costs.finish.wall.ns - costs.finish_take.wall.ns,
        costs.write_ns,
        costs.poll_ns,
        costs.hook_ns,
        costs.end_wait_ns.0 / 1e3,
        costs.end_wait_ns.1 / 1e3,
        costs.journal_ns
    );
    let cores = std::thread::available_parallelism()
        .map_err(|e| format!("reading the cores this process may use: {e}"))?;
    for threads in [std::num::NonZeroUsize::MIN, cores] {
        let before = shikumi_bench::frames::load(Path::new(shikumi_bench::frames::LOADAVG))?;
        let records = shikumi_trace::cost::records(count, threads)
            .map_err(|e| format!("timing the record's parts: {e}"))?;
        let after = shikumi_bench::frames::load(Path::new(shikumi_bench::frames::LOADAVG))?;
        println!(
            "the record's parts inside each record, in the trace's own code, {} thread(s) \
             recording into one trace at once, {} records each, one in {} marked among the rest, \
             each part less one clock read of {:.1} ns; load before {before}, after {after}:",
            records.threads.len(),
            records.each,
            shikumi_trace::cost::mark_every(threads),
            records.read_ns
        );
        let finish = records.finish;
        println!(
            "  the trace's finish after them, over the {} waits its log gave back, a wait: its \
             wait log take, merging the parts and building each line, {}; the rest of it {}; the \
             two together {:.1} ns on the clock and {} of the process's CPU",
            finish.waits,
            spent_step(finish.take),
            spent_step(records.finish_rest),
            finish.take.wall.ns + records.finish_rest.wall.ns,
            [finish.take, records.finish_rest]
                .iter()
                .map(|step| step.cpu_ns)
                .sum::<Option<f64>>()
                .map_or_else(|| "none counted".to_owned(), |ns| format!("{ns:.1} ns")),
        );
        for (thread, each) in records.threads.iter().enumerate() {
            let parts: Vec<String> = shikumi_trace::cost::PARTS
                .iter()
                .zip(each.marked.parts)
                .map(|(name, ns)| format!("{name} {ns:.1} ns"))
                .collect();
            let sum: f64 = each.marked.parts.iter().sum();
            println!(
                "  thread {thread}: {}, over {} marked records kept and {} set apart as switched \
                 out; the parts sum to {sum:.1} ns; the records with no mark read {}, the parts' \
                 sum short of it by {:.1} ns; the line made alone by the record's own code {}; the \
                 loop the marked records ran in {}",
                parts.join(", "),
                each.marked.kept,
                each.marked.switched,
                kept_step(each.plain),
                each.plain.ns - sum,
                kept_step(each.line),
                timed_step(each.marked.mixed, records.each),
            );
        }
    }
    #[cfg(target_os = "linux")]
    {
        let read_ns = shikumi_trace::cost::read_ns(count);
        let touch = shikumi_trace::cost::touch(count.min(65_536), read_ns)
            .map_err(|e| format!("timing a page's first write: {e}"))?;
        let pushes = shikumi_trace::cost::chunk_pushes(count, read_ns)
            .map_err(|e| format!("timing the chunk's pushes: {e}"))?;
        println!(
            "a page's first write, less a clock read of {read_ns:.1} ns: on a page just mapped \
             {}; on one written before {}",
            kept_step(touch.fresh),
            kept_step(touch.touched),
        );
        println!(
            "the log's chunk pushes, {} of a chunk's {} starting a page, each of those read alone \
             less its clock reads and the rest read as the run around them less every read in it: \
             in a fresh chunk {:.1} ns a push starting a page and {:.1} ns within one, {}, {} \
             chunks set apart as switched out; in a touched chunk {:.1} ns and {:.1} ns, {} set \
             apart",
            pushes.page_starts,
            pushes.per_chunk,
            pushes.fresh_page,
            pushes.fresh_within,
            usage_of(pushes.fresh_usage, pushes.pushes),
            pushes.fresh_switched,
            pushes.touched_page,
            pushes.touched_within,
            pushes.touched_switched,
        );
    }
    Ok(())
}

/// one step's time a repetition, and the thread's faults and switches a repetition across it.
fn timed_step(timed: shikumi_trace::cost::Timed, each: u32) -> String {
    format!("{:.1} ns, {}", timed.ns, usage_of(timed.usage, each))
}

/// a step done once over many waits: its wall time a wait as [`kept_step`] gives it, and the
/// process's CPU time a wait across it.
fn spent_step(spent: shikumi_trace::cost::Spent) -> String {
    let cpu = spent
        .cpu_ns
        .map_or_else(|| "none counted".to_owned(), |ns| format!("{ns:.1} ns"));
    format!(
        "{}, and of the process's CPU {cpu} a wait",
        kept_step(spent.wall)
    )
}

/// a step read a repetition at a time: its kept repetitions' mean, how many were kept and set
/// apart, and the thread's faults and switches a repetition across all of them.
fn kept_step(kept: shikumi_trace::cost::Kept) -> String {
    format!(
        "{:.1} ns over {} kept and {} set apart as switched out, {}",
        kept.ns,
        kept.kept,
        kept.switched,
        usage_of(kept.usage, kept.kept + kept.switched)
    )
}

/// the thread's faults and switches a repetition, over `each` repetitions.
fn usage_of(usage: Option<shikumi_trace::Usage>, each: u32) -> String {
    let per = |count: u64| count as f64 / f64::from(each.max(1));
    match usage {
        Some(usage) => format!(
            "{:.4} minor and {:.4} major faults, {:.4} voluntary and {:.4} involuntary switches \
             a repetition",
            per(usage.minor_faults),
            per(usage.major_faults),
            per(usage.voluntary_switches),
            per(usage.involuntary_switches)
        ),
        None => "its thread's faults and switches not counted".to_owned(),
    }
}

fn perf_stats(files: &[PathBuf]) -> Result<(), String> {
    use shikumi_parallel::rayon::prelude::*;
    let failed: Vec<String> = files
        .par_iter()
        .filter_map(|file| {
            // a file that can't be counted gets its error in its stats file, so no stats file
            // from an earlier run is read as this one's.
            let beside = PathBuf::from(format!("{}.stats.txt", file.display()));
            let counted = shikumi_bench::perf_data::record_counts(file);
            let text = match &counted {
                Ok(counts) => shikumi_bench::perf_data::render_stats(counts),
                Err(why) => format!("shikumi-bench perf-stats: {why}\n"),
            };
            let written =
                fs::write(&beside, text).map_err(|e| format!("writing {}: {e}", beside.display()));
            counted.err().or(written.err())
        })
        .collect();
    match failed.as_slice() {
        [] => Ok(()),
        _ => Err(failed.join("; ")),
    }
}

fn waits(trace: &Path) -> Result<(), String> {
    let text =
        fs::read_to_string(trace).map_err(|e| format!("reading {}: {e}", trace.display()))?;
    let lines = shikumi_bench::traces::read(&text)
        .map_err(|e| format!("{}: {e}", trace.display()))?
        .lines;
    print!("{}", shikumi_bench::late::starts_line(&lines));
    let late = shikumi_bench::steps::late(&lines);
    for step in &late {
        println!("{step}");
    }
    match late.len() {
        0 => Ok(()),
        count => Err(format!(
            "{count} steps of {} started later than their recorded reasons allow",
            trace.display()
        )),
    }
}

fn store_command(command: StoreCommand) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the runtime: {e}"))?;
    match command {
        StoreCommand::Populate {
            session,
            paths,
            batch,
        } => {
            let started = std::time::Instant::now();
            let held = runtime.block_on(store::populate(&session.session(), paths, batch))?;
            eprintln!(
                "the store holds {held} valid paths after {:.1} s",
                started.elapsed().as_secs_f64()
            );
            Ok(())
        }
        StoreCommand::Gc { cell, unrooted } => {
            measure_cell(&runtime, cell, unrooted, store::Freeing::Collect)
        }
        StoreCommand::Delete {
            cell,
            rooted_candidates,
            one_path,
        } => {
            let freeing = if one_path {
                store::Freeing::DeleteOne
            } else {
                store::Freeing::Delete {
                    rooted: rooted_candidates,
                }
            };
            measure_cell(&runtime, cell, false, freeing)
        }
        StoreCommand::Frames {
            socket,
            frame,
            sizes,
            rounds,
            daemon_cgroup,
            salt,
        } => {
            let frames = shikumi_bench::frames::Frames {
                socket,
                frame,
                sizes,
                rounds,
                daemon_cgroup,
                salt,
                loadavg: PathBuf::from(shikumi_bench::frames::LOADAVG),
            };
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{}", shikumi_bench::frames::HEADER)
                .map_err(|e| format!("writing a sample: {e}"))?;
            runtime.block_on(shikumi_bench::frames::measure(&frames, &mut |sample| {
                writeln!(stdout, "{}", sample.line())
                    .and_then(|()| stdout.flush())
                    .map_err(|e| format!("writing a sample: {e}"))
            }))
        }
        StoreCommand::FramesRead { files } => {
            let mut samples = Vec::new();
            for file in &files {
                let text = fs::read_to_string(file)
                    .map_err(|e| format!("reading {}: {e}", file.display()))?;
                samples.extend(
                    shikumi_bench::frames::read(&text)
                        .map_err(|e| format!("{}: {e}", file.display()))?,
                );
            }
            print!(
                "{}",
                shikumi_bench::frames::render(&shikumi_bench::frames::summarize(&samples))
            );
            Ok(())
        }
    }
}

/// runs one measured cell and appends each of its records to `--out` as it's made.
fn measure_cell(
    runtime: &tokio::runtime::Runtime,
    cell: CellArgs,
    unrooted: bool,
    freeing: store::Freeing,
) -> Result<(), String> {
    let name = cell
        .machine
        .map(Text::new)
        .transpose()
        .map_err(|e| format!("--machine: {e}"))?;
    let collection = store::Collection {
        units: cell.units,
        builds: cell.builds,
        keep: cell.keep,
        iterations: cell.iterations,
        machine: measure::machine(name).map_err(|e| format!("describing this machine: {e}"))?,
        run: cell.run.identity()?,
        unrooted,
        freeing,
    };
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&cell.out)
        .map_err(|e| format!("opening {}: {e}", cell.out.display()))?;
    let mut out = BufWriter::new(file);
    runtime.block_on(store::collect(
        &cell.session.session(),
        &collection,
        &mut |record| {
            out.write_all(record.to_json_line().as_bytes())
                .and_then(|()| out.flush())
                .map_err(|e| format!("writing a record: {e}"))
        },
    ))
}

fn backend(args: BackendArgs) -> Result<(), String> {
    let built = args.shikumi.built(Toolchain::Rust)?;
    let ShikumiParts {
        shikumi,
        work_dir,
        out,
    } = args.shikumi.parts(built)?;
    let workspace = args.workspace.generate()?;
    let backend = shikumi_bench::backend::Backend {
        seed: workspace.seed(),
        params: workspace.params().clone(),
        executor: args.executor,
        iterations: args.iterations,
        work_dir,
        shikumi,
        memory: memory(),
    };
    appending(&out, Record::to_json_line, |write| {
        current_thread()?.block_on(shikumi_bench::backend::measure(&backend, write))
    })
}

/// the memory filesystem the `shikumi` commands a job runs put the user's memory root on: the
/// one place the harness names it, which every job is handed, so a test can hand it another.
fn memory() -> PathBuf {
    PathBuf::from(shikumi_state::memory::MOUNT)
}

/// the bar's setup part, started once a measured run is known to be measurable. the bar judges
/// each build by the job's CPU, so a run whose job's CPU can't be read is refused before it
/// measures anything, never recorded without it.
fn measurable() -> Result<shikumi_bench::cores::Marked, String> {
    let setup = shikumi_bench::bar::BarPart::Setup.mark();
    if measure::CpuReading::now()
        .map_err(|e| format!("reading the machine's CPU: {e}"))?
        .job
        .is_none()
    {
        return Err(
            "the bar charges each build the job's CPU, its own cgroup's and the daemon's, \
                    and can't read them: name the daemon's cgroup with --daemon-cgroup, and run it \
                    in a cgroup of its own, outside the daemon's, whose cpu.stat is readable"
                .to_owned(),
        );
    }
    Ok(setup)
}

/// the isolation the bar's Cargo builds run under. it refuses a work directory or a Cargo home
/// whose config would configure Cargo's side. both come from the command line, so it's made
/// before the bar reads the machine or evaluates and builds the checkout, and a refusal comes
/// first.
fn isolated(bar: &BarArgs, home: Option<&Path>) -> Result<Isolation, String> {
    Isolation::new(&bar.shikumi.work_dir, home, std::env::vars_os()).map_err(|e| e.to_string())
}

fn bar(command: BarCommand) -> Result<(), String> {
    // a breakdown reads what a job kept, and measures nothing, so it needs none of a measured run's
    // conditions.
    let (args, fixture, setup, isolation) = match command {
        BarCommand::RustWorkspace { bar, workspace } => {
            let isolation = isolated(&bar, None)?;
            let setup = measurable()?;
            let workspace = workspace.generate()?;
            let fixture = BarFixture::RustWorkspace {
                seed: workspace.seed(),
                params: workspace.params().clone(),
            };
            (bar, fixture, setup, isolation)
        }
        BarCommand::Checkout { bar, checkout } => {
            let isolation = isolated(&bar, Some(&checkout.cargo_home))?;
            let setup = measurable()?;
            let fixture = BarFixture::Checkout {
                checkout: Checkout::new(checkout.fixture),
                label: Identifier::new(checkout.label).map_err(|e| format!("--label: {e}"))?,
                commit: checkout.revision,
                manifest: checkout.manifest,
                salt: checkout.salt,
                cargo_home: checkout.cargo_home,
            };
            (bar, fixture, setup, isolation)
        }
        BarCommand::SeedWaits { job, cores } => {
            let records = job.records()?;
            let cores = cores.as_deref().map(read_record).transpose()?;
            let samples = cores.as_ref().map(|cores| cores.samples.as_slice());
            let waits = shikumi_bench::seed_waits::read_job(&records, &job.traces, samples)?;
            print!("{}", shikumi_bench::seed_waits::render(&waits));
            return Ok(());
        }
        BarCommand::DaemonWaits { job } => {
            let waits = shikumi_bench::daemon_waits::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::daemon_waits::render(&waits));
            return Ok(());
        }
        BarCommand::BesideLead { job } => {
            let builds = shikumi_bench::beside_lead::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::beside_lead::render(&builds));
            return Ok(());
        }
        BarCommand::Checkpoints { job } => {
            let checkpoints = shikumi_bench::checkpoints::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::checkpoints::render(&checkpoints));
            return Ok(());
        }
        BarCommand::StepParts { job, step } => {
            let runs = shikumi_bench::step_parts::read_job(&job.records()?, &job.traces, step)?;
            print!("{}", shikumi_bench::step_parts::render(&runs, step));
            return Ok(());
        }
        BarCommand::Beside {
            job,
            over_ms,
            cores,
        } => {
            let over_ns = over_ms
                .checked_mul(shikumi_bench::MS)
                .ok_or_else(|| format!("--over-ms {over_ms} is past what nanoseconds hold"))?;
            let beside = shikumi_bench::beside::read_job(
                &job.records()?,
                &job.traces,
                over_ns,
                cores.as_deref(),
            )?;
            print!("{}", shikumi_bench::beside::render(&beside));
            return Ok(());
        }
        BarCommand::Admission { job, cores } => {
            let cores = read_record(&cores)?;
            let job = shikumi_bench::admission_waits::read_job(
                &job.records()?,
                &job.traces,
                &cores.samples,
            )?;
            print!("{}", shikumi_bench::admission_waits::render(&job.waits));
            let totals = shikumi_bench::admission_waits::totals(&job.waits);
            print!("{}", shikumi_bench::admission_waits::render_totals(&totals));
            print!(
                "{}",
                shikumi_bench::admission_waits::render_set_up_again(&job.builds)
            );
            return Ok(());
        }
        BarCommand::OwnerWork { job } => {
            let builds = shikumi_bench::owners::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::owners::render(&builds));
            return Ok(());
        }
        BarCommand::SessionChanges { manifests } => {
            let text = fs::read_to_string(&manifests)
                .map_err(|e| format!("reading {}: {e}", manifests.display()))?;
            let read = shikumi_bench::session_files::read(&text)
                .map_err(|e| format!("{}: {e}", manifests.display()))?;
            print!(
                "{}",
                shikumi_bench::session_files::render(&shikumi_bench::session_files::changes(&read))
            );
            return Ok(());
        }
        BarCommand::Hold {
            job,
            cpu,
            switches,
            symbols,
        } => {
            let holds = shikumi_bench::late::holds(&job.records()?, &job.traces)?;
            let windows: Vec<(usize, u64, u64)> = holds
                .iter()
                .enumerate()
                .map(|(k, hold)| (k, hold.from_ns, hold.to_ns))
                .collect();
            let kallsyms = &symbols.kallsyms;
            let period_ns = shikumi_bench::perf_data::sample_period(&cpu)?;
            let on_cpu = shikumi_bench::late::daemon_samples(&cpu, &windows, kallsyms)?;
            let switched = shikumi_bench::late::daemon_samples(&switches, &windows, kallsyms)?;
            print!(
                "{}",
                shikumi_bench::late::render_holds(&holds, &on_cpu, period_ns, &switched)
            );
            return Ok(());
        }
        BarCommand::Owner {
            extra,
            switches,
            symbols,
        } => {
            let text = fs::read_to_string(&extra)
                .map_err(|e| format!("reading {}: {e}", extra.display()))?;
            let waits: Vec<(Option<u32>, u64, u64)> = shikumi_bench::late::owner_waits(&text)?
                .into_iter()
                .map(|wait| (wait.round, wait.from_ns, wait.to_ns))
                .collect();
            let counted =
                shikumi_bench::late::daemon_samples(&switches, &waits, &symbols.kallsyms)?;
            print!("{}", shikumi_bench::late::render_owner(&counted));
            return Ok(());
        }
        BarCommand::Structure { job } => {
            let builds = shikumi_bench::structure::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::structure::render(&builds));
            return if shikumi_bench::structure::held(&builds) {
                Ok(())
            } else {
                Err(
                    "a structural check is broken; the builds that broke it are named above"
                        .to_owned(),
                )
            };
        }
        BarCommand::Units { job } => {
            let builds = shikumi_bench::units::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::units::render(&builds));
            return Ok(());
        }
        BarCommand::Compared {
            records,
            traces,
            candidate,
        } => {
            let records = read_records(&records)?;
            let walls = shikumi_bench::per_unit::walls_in(&records, &candidate);
            let rounds = shikumi_bench::progress::reading("bar compared", || {
                shikumi_bench::per_unit::rounds_in(&traces, &candidate)
            })?;
            print!(
                "{}",
                shikumi_bench::per_unit::render(&shikumi_bench::per_unit::compare(&rounds), &walls)
            );
            return Ok(());
        }
        BarCommand::Built { job } => {
            let builds = shikumi_bench::built::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::built::render(&builds));
            return Ok(());
        }
        BarCommand::Tail { job } => {
            let builds = shikumi_bench::tail::read_job(&job.records()?, &job.traces)?;
            print!("{}", shikumi_bench::tail::render(&builds));
            return Ok(());
        }
        BarCommand::Faults {
            job,
            cores,
            mounts,
            faults,
            switches,
        } => {
            let records = job.records()?;
            let traces = job.traces;
            let cores = read_record(&cores)?;
            let mounts = std::fs::read_to_string(&mounts)
                .map_err(|error| format!("{}: {error}", mounts.display()))?;
            let builds = shikumi_bench::faults::read(&shikumi_bench::faults::Inputs {
                records: &records,
                cores: &cores,
                traces: &traces,
                faults: &faults,
                switches: &switches,
                places: &shikumi_bench::faults::Places::of(&mounts),
            })?;
            print!("{}", shikumi_bench::faults::render(&builds));
            return Ok(());
        }
        BarCommand::Late {
            job,
            switches,
            wakes,
            cpu,
            symbols,
        } => {
            let given = switches.is_some() || wakes.is_some();
            let files = given.then_some(shikumi_bench::late::CaptureFiles { switches, wakes });
            return late(&job, files, cpu.as_deref(), &symbols.kallsyms);
        }
        BarCommand::Thread {
            capture,
            tid,
            from_ns,
            to_ns,
            frames,
            perf,
        } => {
            let bounds = shikumi_bench::late::Bounds {
                tids: tid,
                from_ns,
                to_ns,
                frames,
            };
            let windows = shikumi_bench::late::read_windows(&perf, &capture, bounds)?;
            print!("{}", shikumi_bench::late::render_windows(&windows));
            return Ok(());
        }
    };
    let toolchain = if args.comparison {
        Toolchain::Comparison
    } else {
        Toolchain::Rust
    };
    let rows = shikumi_bench::bar::rows_under(args.executor, &args.rows)?;
    // each checkout takes Nix several evaluations, so both are read at once.
    let checkouts: Vec<(&Path, &Path)> =
        std::iter::once((&*args.shikumi.checkout, &*args.shikumi.toolchain))
            .chain(args.second.checkout())
            .collect();
    let mut built = shikumi_bench::identity::Built::each(&checkouts, toolchain)?.into_iter();
    let first = built.next().expect("the first checkout is always read");
    let ShikumiParts {
        mut shikumi,
        work_dir,
        out,
    } = args.shikumi.parts(first)?;
    shikumi.run.placement = shikumi_bench::placement::Placement::new(args.place)?
        .named()
        .cloned();
    let cargo = CargoTools::of(&shikumi.toolchain)?;
    let second = args.second.shikumi(&shikumi, built.next())?;
    let shikumi = std::iter::once(shikumi).chain(second).collect();
    let bar = shikumi_bench::bar::Bar {
        fixture,
        rounds: args.rounds,
        counted_rounds: args.counted_rounds,
        start_within: args.start_rounds_within.map(Duration::from_secs),
        cargo,
        work_dir,
        shikumi,
        traces: args.traces,
        session_manifests: args.session_manifests,
        cargo_paths: args.cargo_paths.is_some(),
        rows,
        executor: args.executor,
        additions: match args.leave_added {
            true => shikumi_bench::bar::Additions::Left,
            false => shikumi_bench::bar::Additions::Deleted {
                stop: args.disk_stop,
            },
        },
        memory: memory(),
        isolation,
    };
    drop(setup);
    let measure = |count: &mut dyn FnMut(&Counted) -> Result<(), String>,
                   path: &mut dyn FnMut(&CargoPath) -> Result<(), String>| {
        appending(&out, Record::to_json_line, |write| {
            current_thread()?.block_on(shikumi_bench::bar::measure(&bar, write, count, path))
        })
    };
    appending(&args.counts, Counted::to_json_line, |count| {
        match &args.cargo_paths {
            Some(paths) => appending(paths, CargoPath::to_json_line, |path| measure(count, path)),
            None => measure(count, &mut |_| Ok(())),
        }
    })
}

fn current_thread() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the runtime: {e}"))
}

/// runs `measure` with a writer that appends each line `line` gives to `out`, flushed at once,
/// so a run that stops keeps every line it made.
fn appending<T>(
    out: &Path,
    line: impl Fn(&T) -> String,
    measure: impl FnOnce(&mut dyn FnMut(&T) -> Result<(), String>) -> Result<(), String>,
) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
        .map_err(|e| format!("opening {}: {e}", out.display()))?;
    let mut out = BufWriter::new(file);
    measure(&mut |item| {
        out.write_all(line(item).as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("writing to the file: {e}"))
    })
}

fn overhead(args: OverheadArgs) -> Result<(), String> {
    let name = args
        .machine
        .map(Text::new)
        .transpose()
        .map_err(|e| format!("--machine: {e}"))?;
    let overhead = shikumi_bench::overhead::Overhead {
        shape: args.shape,
        units: args.units,
        action: args.does.action(),
        executor: args.executor,
        iterations: args.iterations,
        machine: measure::machine(name).map_err(|e| format!("describing this machine: {e}"))?,
        run: args.run.identity()?,
        environment: args.nix_environment,
        busybox: args.busybox,
        witness: {
            let link = args.toolchain.join("witness");
            fs::read_link(&link).map_err(|e| format!("reading {}: {e}", link.display()))?
        },
        socket: args.socket,
        work_dir: args.work_dir,
        slots: args.slots,
        memory: memory(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the runtime: {e}"))?;
    if let (Some(again), Some(traces)) = (args.again, &args.traces) {
        return runtime.block_on(shikumi_bench::overhead::again(
            &overhead,
            again,
            traces,
            &mut io::stdout().lock(),
        ));
    }
    let out = args.out.ok_or("--out names the records file")?;
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&out)
        .map_err(|e| format!("opening {}: {e}", out.display()))?;
    let mut out = BufWriter::new(file);
    let traces = args.traces.as_deref();
    runtime.block_on(shikumi_bench::overhead::measure(
        &overhead,
        traces,
        &mut |record| {
            out.write_all(record.to_json_line().as_bytes())
                .and_then(|()| out.flush())
                .map_err(|e| format!("writing a record: {e}"))
        },
    ))
}

fn cargo_baseline(args: BaselineArgs) -> Result<(), String> {
    let name = args
        .machine
        .map(Text::new)
        .transpose()
        .map_err(|e| format!("--machine: {e}"))?;
    let config = BaselineConfig {
        workspace: args.workspace.generate()?,
        iterations: args.iterations,
        work_dir: args.work_dir,
        cargo: args.cargo,
        selection: args.selection,
        machine: measure::machine(name).map_err(|e| format!("describing this machine: {e}"))?,
        run: args.run.identity()?,
    };
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&args.out)
        .map_err(|e| format!("opening {}: {e}", args.out.display()))?;
    let mut out = BufWriter::new(file);
    baseline::run(&config, &mut |record| {
        out.write_all(record.to_json_line().as_bytes())?;
        // flushed per record so an interrupted run keeps every build it finished.
        out.flush()
    })
    .map_err(|e| e.to_string())
}

/// a checkout's label and directory, as `--checkout <label>=<dir>` gives them.
fn labelled(text: &str) -> Result<(Identifier, PathBuf), String> {
    let (label, dir) = text
        .split_once('=')
        .ok_or_else(|| format!("{text:?} isn't <label>=<dir>"))?;
    let label = Identifier::new(label).map_err(|e| e.to_string())?;
    Ok((label, PathBuf::from(dir)))
}

fn validate(path: &PathBuf, given: Vec<(Identifier, PathBuf)>) -> Result<(), String> {
    let mut checkouts = Checkouts::default();
    for (label, dir) in given {
        checkouts.insert(label, Checkout::new(dir));
    }
    let file = fs::File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let mut count = 0usize;
    let mut failures = 0usize;
    for (index, line) in io::BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|e| format!("reading {}: {e}", path.display()))?;
        let checked = Record::from_json_line(&line)
            .map_err(|e| e.to_string())
            .and_then(|record| record.check_fixture(&checkouts).map_err(|e| e.to_string()));
        match checked {
            Ok(()) => count += 1,
            Err(e) => {
                failures += 1;
                eprintln!("{}:{}: {e}", path.display(), index + 1);
            }
        }
    }
    if failures > 0 {
        return Err(format!("{failures} invalid records, {count} valid"));
    }
    if count == 0 {
        return Err(format!("{} holds no records", path.display()));
    }
    println!("{count} valid records");
    Ok(())
}

fn schema(write: Option<PathBuf>) -> Result<(), String> {
    for (name, schema) in shikumi_bench::published() {
        let rendered = shikumi_contract::render_json(&schema);
        match &write {
            Some(root) => {
                let path = root.join(name);
                fs::write(&path, rendered)
                    .map_err(|e| format!("writing {}: {e}", path.display()))?;
            }
            None => print!("{rendered}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser};

    use super::{Cli, Command, Generate, bar};

    // every subcommand's arguments are well formed, two of one name among them included, which
    // clap would otherwise find only when the subcommand is run.
    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    fn large_crate(extra: &[&str]) -> Result<bool, clap::Error> {
        let args = ["shikumi-bench", "generate", "rust-workspace", "--seed", "1"];
        let cli = Cli::try_parse_from(args.iter().chain(extra).chain(&["--out", "x"]))?;
        let Command::Generate(Generate::RustWorkspace { workspace, .. }) = cli.command else {
            unreachable!("parsed a different command");
        };
        Ok(workspace.large.is_some())
    }

    #[test]
    fn large_crate_options_come_all_or_none() {
        assert!(!large_crate(&[]).unwrap());
        let all = [
            "--large-modules",
            "2",
            "--large-functions-per-module",
            "3",
            "--large-dependencies",
            "1",
        ];
        assert!(large_crate(&all).unwrap());
        assert!(large_crate(&all[..2]).is_err());
        assert!(large_crate(&all[2..]).is_err());
    }

    // a disk stop makes room by deleting what the rounds added, which a bar that leaves it to its
    // caller never does, so the pair is refused by name.
    #[test]
    fn a_bar_that_leaves_its_paths_takes_no_disk_stop() {
        let common = "shikumi-bench bar rust-workspace --seed 1 --commit c --repetition 0 \
                      --nix-environment host --checkout c --toolchain t --work-dir w --out o \
                      --counts n";
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(common.split_whitespace().chain(extra.iter().copied()))
        };
        assert!(parse(&["--leave-added"]).is_ok());
        assert!(parse(&["--stop-at-used", "/=1"]).is_ok());
        let refused = parse(&["--leave-added", "--stop-at-used", "/=1"])
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("--leave-added") && refused.contains("--stop-at-used"),
            "{refused}"
        );
    }

    // a work directory below a Cargo config that sets rustflags is refused from the command line
    // alone, before the bar reads the machine, evaluates the checkout or builds anything. the
    // checkout here doesn't exist, so any of those steps run first fails with its own error.
    #[test]
    fn a_bar_refuses_its_work_directory_before_it_evaluates_or_builds_anything() {
        let dir = tempfile::tempdir().unwrap();
        let cargo = dir.path().join(".cargo");
        std::fs::create_dir_all(&cargo).unwrap();
        std::fs::write(
            cargo.join("config.toml"),
            "[build]\nrustflags = [\"--cfg\", \"planted\"]\n",
        )
        .unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let missing = path("no-checkout");
        let args = [
            "shikumi-bench",
            "bar",
            "checkout",
            "--fixture",
            &missing,
            "--label",
            "planted",
            "--revision",
            "HEAD",
            "--salt",
            "1",
            "--cargo-home",
            &path("cargo-home"),
            "--commit",
            "0000000000000000000000000000000000000000",
            "--repetition",
            "0",
            "--nix-environment",
            "host",
            "--checkout",
            &missing,
            "--toolchain",
            &missing,
            "--work-dir",
            &path("work"),
            "--out",
            &path("records.jsonl"),
            "--counts",
            &path("counts.jsonl"),
        ];
        let Command::Bar(command) = Cli::try_parse_from(args).unwrap().command else {
            unreachable!("parsed a different command");
        };
        let error = bar(*command).unwrap_err();
        assert!(
            error.contains("would configure the baseline's Cargo"),
            "the bar failed before it refused the work directory: {error}"
        );
        assert!(
            !dir.path().join("work").exists(),
            "the bar made its work directory before refusing it"
        );
    }
}
