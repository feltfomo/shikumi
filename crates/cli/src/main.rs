//! the `shikumi` command. it parses arguments and names each subcommand. the work and its errors
//! belong to the crate that owns the subcommand's concern.

use std::process::ExitCode;

use clap::{Parser, Subcommand};

/// mimalloc takes its memory with `mmap`, never from the program break (libmimalloc-sys 0.1.49,
/// c_src/mimalloc/v3/src/prim/unix/prim.c), so no allocation of a build's workers grows glibc's
/// main arena with `brk`.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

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

/// runs `command`, every reader of the machine's boot and processes given `machine`.
///
/// a subcommand writes to the process's stdout and stderr through handles that lock them for each
/// write alone, never for its whole run. otherwise any thread of it printing, a worker's panic
/// message among them, would wait for the run to end, which may be waiting on that thread.
fn run(command: Command, machine: &shikumi_rust::Machine) -> Result<(), String> {
    match command {
        Command::Registry(args) => shikumi_registry::view::run(
            &args,
            machine,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        )
        .map_err(|error| error.to_string()),
        Command::Lock(args) => {
            shikumi_lock::cli::run(&args, &mut std::io::stdout()).map_err(|error| error.to_string())
        }
        Command::Build(args) => shikumi_rust::cli::run(
            args,
            machine,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        )
        .map_err(|error| error.to_string()),
        Command::Ingest(args) => {
            // the build's owner runs the context cache's upkeep in its lane after its own, so a
            // registry miss leaves its collection to it.
            shikumi_rust::cli::ingest(
                args,
                machine,
                &mut std::io::stdout(),
                &mut std::io::stderr(),
                &shikumi_registry::upkeep,
            )
            .map_err(|error| error.to_string())
        }
    }
}

fn main() -> ExitCode {
    // the one place the command reads the machine's boot and processes from. every reader takes
    // them from here.
    let machine = shikumi_rust::Machine::here();
    match run(Cli::parse().command, &machine) {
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
    // binary's own process, so it would read the state of whoever runs the tests, and the Cargo
    // config above where they run. the check runs in a child given a directory, a state directory
    // and a memory filesystem of its own, and a home planted for it to find, which has to stay
    // empty. the memory filesystem has room for a build to work there.
    #[test]
    fn a_thread_writing_to_stderr_mid_build_never_waits_for_the_build() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let test = "tests::a_build_waiting_on_its_daemon_lets_stderr_go";
        let output = shikumi_testing::rerun_with_memory(test, 4 << 30)
            .current_dir(directory.path())
            .env("HOME", &home)
            .env("CARGO_HOME", directory.path().join("cargo"))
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
    // never answers them keeps the build at its handshake. it's a build of derivations, since one
    // in the owned sandbox asks no daemon for what this package needs.
    #[test]
    #[ignore = "run by a_thread_writing_to_stderr_mid_build_never_waits_for_the_build"]
    fn a_build_waiting_on_its_daemon_lets_stderr_go() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::time::Duration;

        shikumi_testing::in_memory_of_its_own();
        let toolchain = std::env::var_os("SHIKUMI_RUST_TOOLCHAIN")
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("daemon.socket");
        let listener = UnixListener::bind(&socket).unwrap();
        let package = directory.path().join("package");
        std::fs::create_dir_all(package.join("src")).unwrap();
        for (file, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"p\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn f() {}\n"),
        ] {
            std::fs::write(package.join(file), text).unwrap();
        }
        // what comes first: a connection, or the build's end with what it said.
        let (connected, accepting) = mpsc::channel();
        let ending = connected.clone();
        // holds every connection the build makes, unanswered, until the listener goes.
        let daemon = std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                held.push(stream);
                if connected.send(None).is_err() {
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
            "--executor".into(),
            "derivations".into(),
            "--manifest-path".into(),
            package.join("Cargo.toml").into_os_string(),
        ])
        .unwrap()
        .command;
        let build = std::thread::spawn(move || {
            let ended = run(command, &shikumi_rust::Machine::none());
            let _ = ending.send(Some(ended.clone()));
            ended
        });
        match accepting.recv_timeout(Duration::from_secs(30)) {
            Ok(None) => {}
            Ok(Some(ended)) => panic!("the build ended before it asked its daemon: {ended:?}"),
            Err(error) => panic!("the build neither asked its daemon nor ended: {error}"),
        }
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

    // the binary's allocations never grow the program break, even where glibc's malloc would serve
    // them from its main arena, which grows with `brk`. the check runs in a child whose glibc is
    // told to keep that one arena for every thread, as a test's own thread otherwise wouldn't be.
    #[test]
    #[cfg(target_env = "gnu")]
    fn the_binary_s_allocations_never_grow_the_program_break() {
        let output = shikumi_testing::rerun("tests::allocating_leaves_the_program_break_as_it_was")
            .env("GLIBC_TUNABLES", "glibc.malloc.arena_max=1")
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
    }

    // the check above, in a process of its own: 256 MiB in blocks under glibc's mmap threshold,
    // each of which glibc's main arena would take from the program break, all live at once.
    #[test]
    #[cfg(target_env = "gnu")]
    #[ignore = "run by the_binary_s_allocations_never_grow_the_program_break"]
    fn allocating_leaves_the_program_break_as_it_was() {
        const BLOCK: usize = 64 * 1024;
        const BLOCKS: usize = 4096;
        // SAFETY: sbrk(0) moves nothing and returns the current program break.
        let before = unsafe { libc::sbrk(0) } as usize;
        let blocks: Vec<Vec<u8>> = (0..BLOCKS).map(|_| vec![1; BLOCK]).collect();
        // SAFETY: as above.
        let after = unsafe { libc::sbrk(0) } as usize;
        assert_eq!(blocks.len(), BLOCKS);
        let grew = after.saturating_sub(before);
        assert!(
            grew < BLOCK * BLOCKS / 16,
            "allocating {} MiB grew the program break by {grew} bytes",
            (BLOCK * BLOCKS) >> 20
        );
    }

    // the binary's heap asks for no transparent huge pages. the mapping mimalloc serves a large
    // allocation from isn't advised `MADV_HUGEPAGE`, whose `hg` flag the kernel shows in the
    // mapping's smaps entry. so a fault on it is the host's default rather than a huge page the
    // heap asked for.
    #[test]
    #[cfg(target_os = "linux")]
    fn the_heap_s_mappings_are_not_huge_page_advised() {
        let held = vec![1u8; 64 << 20];
        let at = held.as_ptr() as usize;
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut inside = false;
        let mut flags = None;
        for line in smaps.lines() {
            let range = line
                .split_whitespace()
                .next()
                .and_then(|range| range.split_once('-'))
                .and_then(|(from, to)| {
                    Some((
                        usize::from_str_radix(from, 16).ok()?,
                        usize::from_str_radix(to, 16).ok()?,
                    ))
                });
            if let Some((from, to)) = range {
                inside = (from..to).contains(&at);
            } else if inside && let Some(listed) = line.strip_prefix("VmFlags:") {
                flags = Some(
                    listed
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect::<Vec<_>>(),
                );
            }
        }
        let flags = flags.expect("the allocation's mapping is in smaps");
        assert!(
            !flags.iter().any(|flag| flag == "hg"),
            "the heap's mapping is advised for huge pages: {flags:?}"
        );
        drop(held);
    }
}
