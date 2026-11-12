use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufWriter, Write};
use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use shikumi_bench::baseline::{self, BaselineConfig};
use shikumi_bench::fixture::overhead::{Action, Shape, UnitGraph};
use shikumi_bench::fixture::rust_workspace::{
    LargeCrateParams, Percent, RustWorkspace, RustWorkspaceParams,
};
use shikumi_bench::record::{Record, Selection};
use shikumi_bench::{measure, store};
use shikumi_contract::Text;

#[derive(Debug, Parser)]
#[command(name = "shikumi-bench", version, about = "Shikumi's benchmark harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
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
    },
    #[command(
        about = "Measure the store's own operations; these fill or collect the store, so they run only where it's declared disposable",
        subcommand
    )]
    Store(StoreCommand),
    #[command(
        about = "Build the overhead fixture through the engine and append one record per build, or trace a build that finds an earlier one's work"
    )]
    Overhead(OverheadArgs),
    #[command(
        about = "Time `shikumi build` on generated workspaces, each new to the store, and append one cold record per build"
    )]
    Backend(BackendArgs),
    #[command(
        about = "Time `shikumi build` against Cargo with incremental on through every Rust scenario, taking turns in each round, and append one record per build"
    )]
    Bar(BarArgs),
    #[command(
        about = "Print the published JSON schemas, or write each to its tracked path under a repository root"
    )]
    Schema {
        #[arg(help = "The repository root to write the schemas under", long)]
        write: Option<PathBuf>,
    },
}

/// what `--output-bytes` means, where a graph is generated and where one is measured.
const OUTPUT_BYTES: &str =
    "How long each unit's output is, cut from copies of its program; empty without it";

const CARGO: &str = "The cargo program the Cargo builds run";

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
        #[arg(help = OUTPUT_BYTES, long)]
        output_bytes: Option<NonZeroU64>,
        #[arg(help = "File to write the unit graph to", long)]
        out: PathBuf,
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
    #[command(flatten)]
    workspace: WorkspaceArgs,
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
    /// the first round's or build's workspace, whose seed and parameters the rest follow.
    workspace: shikumi_bench::fixture::rust_workspace::RustWorkspace,
    shikumi: shikumi_bench::backend::Shikumi,
    work_dir: PathBuf,
    /// the records file.
    out: PathBuf,
}

impl ShikumiArgs {
    fn parts(self) -> Result<ShikumiParts, String> {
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
            machine: measure::machine(name).map_err(|e| format!("describing this machine: {e}"))?,
            environment: self.nix_environment,
            run: self.run.identity()?,
        };
        Ok(ShikumiParts {
            workspace: self.workspace.generate()?,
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

#[derive(Debug, Args)]
struct BarArgs {
    #[command(flatten)]
    shikumi: ShikumiArgs,
    #[arg(
        help = "Rounds to time; each one's workspace is generated from the seed plus its number",
        long,
        default_value = "3"
    )]
    rounds: u32,
    #[arg(help = CARGO, long, default_value = "cargo")]
    cargo: PathBuf,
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
    #[arg(help = OUTPUT_BYTES, long)]
    output_bytes: Option<NonZeroU64>,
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

/// all three or none. each option is optional on its own, so leaving the group out gives `None`;
/// naming any one of them makes the group present, and the group then requires the other two.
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
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("shikumi-bench: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(command: Command) -> Result<(), String> {
    match command {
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
            output_bytes,
            out,
        }) => {
            let graph = UnitGraph::generate(shape, units, Action::sized(output_bytes));
            fs::write(&out, graph.to_canonical_json())
                .map_err(|e| format!("writing {}: {e}", out.display()))?;
            println!("{}", graph.digest());
            Ok(())
        }
        Command::CargoBaseline(args) => cargo_baseline(args),
        Command::Validate { records } => validate(&records),
        Command::Store(command) => store_command(command),
        Command::Overhead(args) => overhead(args),
        Command::Backend(args) => backend(args),
        Command::Bar(args) => bar(args),
        Command::Schema { write } => schema(write),
    }
}

fn store_command(command: StoreCommand) -> Result<(), String> {
    // one current-thread runtime, as the store transport is driven everywhere else.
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
    let ShikumiParts {
        workspace,
        shikumi,
        work_dir,
        out,
    } = args.shikumi.parts()?;
    let backend = shikumi_bench::backend::Backend {
        seed: workspace.seed(),
        params: workspace.params().clone(),
        executor: args.executor,
        iterations: args.iterations,
        work_dir,
        shikumi,
    };
    appending(&out, |write| {
        current_thread()?.block_on(shikumi_bench::backend::measure(&backend, write))
    })
}

fn bar(args: BarArgs) -> Result<(), String> {
    let ShikumiParts {
        workspace,
        shikumi,
        work_dir,
        out,
    } = args.shikumi.parts()?;
    let bar = shikumi_bench::bar::Bar {
        seed: workspace.seed(),
        params: workspace.params().clone(),
        rounds: args.rounds,
        cargo: args.cargo,
        work_dir,
        shikumi,
    };
    appending(&out, |write| {
        current_thread()?.block_on(shikumi_bench::bar::measure(&bar, write))
    })
}

/// one current-thread runtime, as the store transport is driven everywhere else.
fn current_thread() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("starting the runtime: {e}"))
}

/// runs `measure` with a writer that appends each record to `out` as a line, flushed at once, so
/// a run that stops keeps every record it made.
fn appending(
    out: &Path,
    measure: impl FnOnce(&mut dyn FnMut(&Record) -> Result<(), String>) -> Result<(), String>,
) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(out)
        .map_err(|e| format!("opening {}: {e}", out.display()))?;
    let mut out = BufWriter::new(file);
    measure(&mut |record| {
        out.write_all(record.to_json_line().as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| format!("writing a record: {e}"))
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
        output_bytes: args.output_bytes,
        executor: args.executor,
        iterations: args.iterations,
        machine: measure::machine(name).map_err(|e| format!("describing this machine: {e}"))?,
        run: args.run.identity()?,
        environment: args.nix_environment,
        busybox: args.busybox,
        socket: args.socket,
        work_dir: args.work_dir,
        slots: args.slots,
    };
    // one current-thread runtime, as the store transport is driven everywhere else.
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

fn validate(path: &PathBuf) -> Result<(), String> {
    let file = fs::File::open(path).map_err(|e| format!("opening {}: {e}", path.display()))?;
    let mut count = 0usize;
    let mut failures = 0usize;
    for (index, line) in io::BufReader::new(file).lines().enumerate() {
        let line = line.map_err(|e| format!("reading {}: {e}", path.display()))?;
        let checked = Record::from_json_line(&line)
            .map_err(|e| e.to_string())
            .and_then(|record| record.check_fixture().map_err(|e| e.to_string()));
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
    use clap::Parser;

    use super::{Cli, Command, Generate};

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
}
