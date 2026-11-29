//! the `shikumi` command. it parses arguments and names each subcommand; the work and its errors
//! belong to the crate that owns the subcommand's concern.
//!
//! a subcommand writes to the process's stdout and stderr through handles that lock them for
//! each write alone, never for its whole run: any thread of it printing, a worker's panic message
//! among them, would otherwise wait for the run to end, which may be waiting on that thread.

use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "shikumi",
    about = "A build system and project registry that caches in the Nix store"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// every subcommand, one variant each. another component's subcommand is added after the last
/// variant, with its arm in `run`, so no existing entry changes.
#[derive(Debug, Subcommand)]
enum Command {
    #[command(
        about = "Read the registry: the project list, one project, the document, its findings or its schemas"
    )]
    Registry(shikumi_registry::view::RegistryArgs),
    #[command(about = "Pin toolchain sources in the repository's lock, or print its schemas")]
    Lock(shikumi_lock::cli::LockArgs),
    #[command(
        about = "Build a Cargo workspace's crates, binaries and tests as units, and root them in the workspace"
    )]
    Build(shikumi_rust::cli::BuildArgs),
    #[command(name = shikumi_rust::cli::INGEST, hide = true)]
    Ingest(shikumi_rust::cli::IngestArgs),
}

fn run(command: Command) -> Result<(), String> {
    match command {
        Command::Registry(args) => {
            shikumi_registry::view::run(&args, &mut std::io::stdout(), &mut std::io::stderr())
                .map_err(|error| error.to_string())
        }
        Command::Lock(args) => {
            shikumi_lock::cli::run(&args, &mut std::io::stdout()).map_err(|error| error.to_string())
        }
        Command::Build(args) => {
            shikumi_rust::cli::run(args, &mut std::io::stdout(), &mut std::io::stderr())
                .map_err(|error| error.to_string())
        }
        Command::Ingest(args) => {
            // the build's owner runs the context cache's upkeep in its lane after its own, so a
            // registry miss leaves its collection to it.
            shikumi_rust::cli::ingest(
                args,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
                &shikumi_registry::upkeep,
            )
            .map_err(|error| error.to_string())
        }
    }
}

fn main() -> ExitCode {
    match run(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("shikumi: {message}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn the_command_line_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn the_registry_views_parse() {
        for args in [
            &["shikumi", "registry", "list"][..],
            &["shikumi", "registry", "show", "web", "--root", "repo"],
            &["shikumi", "registry", "document", "--focus", "web"],
            &["shikumi", "registry", "schema"],
            &["shikumi", "registry", "schema", "declarations"],
            &["shikumi", "registry", "check", "--format", "json"],
            &["shikumi", "registry", "declarations", "--root", "repo"],
            &["shikumi", "registry", "reference"],
            &["shikumi", "registry", "context", "--root", "repo"],
            &["shikumi", "registry", "schema", "toolchain-context"],
            &[
                "shikumi",
                "lock",
                "pin",
                "nixpkgs",
                "https://example.invalid/a.tar.gz",
            ],
            &["shikumi", "lock", "schema", "header"],
            &["shikumi", "build", "--toolchain", "toolchain"],
            &["shikumi", "ingest", "--worktree", "w", "--wait"],
            &[
                "shikumi",
                "build",
                "--manifest-path",
                "app/Cargo.toml",
                "--toolchain",
                "toolchain",
                "--executor",
                "derivations",
                "--slots",
                "4",
                "--rust-project",
                "rust-project.json",
            ],
        ] {
            Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        }
    }

    // a thread writing to stderr while `shikumi build` runs, as a worker's panic message does,
    // finishes while the build is still waiting on its daemon. the build runs in this test
    // binary's own process, so it reads the state of whoever runs the tests: the check runs in a
    // child given a state directory of its own, and a home planted for it to find, which has to
    // stay empty.
    #[test]
    fn a_thread_writing_to_stderr_mid_build_never_waits_for_the_build() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let output = shikumi_testing::rerun("tests::a_build_waiting_on_its_daemon_lets_stderr_go")
            .env("HOME", &home)
            .env("XDG_STATE_HOME", directory.path().join("state"))
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(
            stdout.contains("1 passed"),
            "the check didn't run: {stdout}"
        );
        let planted: Vec<_> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            planted,
            Vec::<std::path::PathBuf>::new(),
            "the build wrote under the home it was given, not its state directory"
        );
    }

    // the check above, in a process of its own: a socket that takes the build's connections and
    // never answers them keeps the build at its handshake.
    #[test]
    #[ignore = "run by a_thread_writing_to_stderr_mid_build_never_waits_for_the_build"]
    fn a_build_waiting_on_its_daemon_lets_stderr_go() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::time::Duration;

        let toolchain = std::env::var_os("SHIKUMI_RUST_TOOLCHAIN")
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.socket");
        let listener = UnixListener::bind(&socket).unwrap();
        let (connected, accepting) = mpsc::channel();
        // holds every connection the build makes, unanswered, until the listener goes.
        let daemon = std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                held.push(stream);
                if connected.send(()).is_err() {
                    break;
                }
            }
            held
        });
        let command = Cli::try_parse_from([
            "shikumi".into(),
            "build".into(),
            "--toolchain".into(),
            toolchain,
            "--socket".into(),
            socket.clone().into_os_string(),
            "--manifest-path".into(),
            directory.path().join("Cargo.toml").into_os_string(),
        ])
        .unwrap()
        .command;
        let build = std::thread::spawn(move || run(command));
        accepting
            .recv_timeout(Duration::from_secs(30))
            .expect("the build never connected to its daemon");
        let (written, said) = mpsc::channel();
        std::thread::spawn(move || {
            writeln!(std::io::stderr(), "a worker's line, mid-build").unwrap();
            let _ = written.send(());
        });
        let wrote = said.recv_timeout(Duration::from_secs(10)).is_ok();
        // the build ends once its connections do: the daemon's thread is released by a
        // connection of its own to the socket, which it takes and stops after.
        drop(accepting);
        let _ = std::os::unix::net::UnixStream::connect(&socket);
        drop(daemon.join().unwrap());
        assert!(
            build.join().unwrap().is_err(),
            "a build whose daemon never answered succeeded"
        );
        assert!(
            wrote,
            "a thread writing to stderr waited for the build, which holds stderr's lock"
        );
    }
}
