//! `shikumi-platform`, the platform matrix: Shikumi run in VMs of mainstream distributions, each
//! with Nix installed the way its users install it. [the platform
//! matrix](../../../docs/architecture/harnesses.md#the-platform-matrix) says where each subcommand
//! runs.

mod facts;
mod guest;
mod host;
mod noop;
mod process;
mod reference;
mod report;
mod vm;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "shikumi-platform",
    about = "Runs Shikumi in VMs of mainstream distributions"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    #[command(
        about = "Build and run machines one at a time, keeping each result and freeing what it added"
    )]
    Run(host::RunArgs),
    #[command(
        about = "Boot one machine through its install, its run and its planted faults, inside its Nix build"
    )]
    Vm(vm::VmArgs),
    #[command(about = "Run a machine's checks, as root inside it")]
    Guest(guest::GuestArgs),
    #[command(about = "Print what the machine is, as JSON")]
    Facts {
        /// an empty directory of this user's own for the sandbox's probe.
        #[arg(long)]
        work: PathBuf,
        /// the root the machine's files are read under.
        #[arg(long, default_value = "/")]
        root: PathBuf,
    },
    #[command(about = "Judge a machine's result, exiting 1 when the machine fails")]
    Judge {
        /// the machine's result.json.
        result: PathBuf,
    },
    #[command(about = "Build the default fixture, then hold the no-op guards to it")]
    Noop(noop::NoOpArgs),
    #[command(
        about = "Print the tables of the matrix's names, or write them into the page that holds them"
    )]
    Reference {
        /// the repository's root, whose page to write them into.
        #[arg(long)]
        write: Option<PathBuf>,
    },
    #[command(about = "Print the machine result's schema, or write it where it's tracked")]
    Schema {
        /// the repository's root, to write the schema under.
        #[arg(long)]
        write: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    let outcome = match Cli::parse().command {
        Command::Run(args) => host::run(&args).map(|passed| {
            if passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }),
        Command::Vm(args) => vm::run(&args).and_then(|result| {
            let path = args.out.join("result.json");
            std::fs::write(&path, shikumi_contract::render_json(&result))
                .map_err(|error| format!("{}: {error}", path.display()))?;
            for line in host::judge(&result) {
                println!("platform {}: {}", result.machine, line.text);
            }
            Ok(ExitCode::SUCCESS)
        }),
        Command::Guest(args) => guest::run(&args).map(|report| {
            for step in &report.steps {
                println!(
                    "{} {}: {}",
                    step.check.as_str(),
                    step.outcome.as_str(),
                    step.message
                );
            }
            ExitCode::SUCCESS
        }),
        Command::Facts { work, root } => {
            let root = facts::Root::new(root);
            println!(
                "{}",
                shikumi_contract::render_json(&facts::read(&root, &work))
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Judge { result } => host::judge_file(&result).map(|passed| {
            if passed {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }),
        Command::Noop(args) => noop::run(&args).map(|said| {
            println!("{said}");
            ExitCode::SUCCESS
        }),
        Command::Reference { write } => match write {
            Some(root) => {
                let path = root.join(reference::PAGE_PATH);
                std::fs::read_to_string(&path)
                    .map_err(|error| format!("{}: {error}", path.display()))
                    .and_then(|page| {
                        reference::regenerate(&page)
                            .ok_or_else(|| format!("{} has no generated block", path.display()))
                    })
                    .and_then(|page| {
                        std::fs::write(&path, page)
                            .map_err(|error| format!("{}: {error}", path.display()))
                    })
                    .map(|()| ExitCode::SUCCESS)
            }
            None => {
                print!("{}", reference::block());
                Ok(ExitCode::SUCCESS)
            }
        },
        Command::Schema { write } => {
            let text = shikumi_contract::render_json(&report::schema());
            match write {
                Some(root) => {
                    let path = root.join(report::SCHEMA_PATH);
                    std::fs::write(&path, text)
                        .map(|()| ExitCode::SUCCESS)
                        .map_err(|error| format!("{}: {error}", path.display()))
                }
                None => {
                    print!("{text}");
                    Ok(ExitCode::SUCCESS)
                }
            }
        }
    };
    outcome.unwrap_or_else(|message| {
        eprintln!("shikumi-platform: {message}");
        ExitCode::FAILURE
    })
}
