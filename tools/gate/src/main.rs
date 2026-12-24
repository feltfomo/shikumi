//! the repository's gate. it evaluates every output of the flake, then builds every check. it sizes
//! the build slots and each build's cores from the machine it runs on, and admits the checks that
//! declare memory by what the machine has. it times the run against the last green gate, keeps a
//! green gate's dependency builds for the next, and lists what each run built.

mod added;
mod admit;
mod keep;
mod memory;
mod signals;
mod times;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, thread};

use admit::{Checks, Job, Room};
use memory::{Sources, mib};
use shikumi_nixlog::Event;
use times::{Kept, Times, Timing};

/// where a green run's times are kept, under the checkout's root. `.runtime/` is gitignored.
const KEPT: &str = ".runtime/gate/last-green";

fn main() -> ExitCode {
    let started = Instant::now();
    let run = added::run_name(SystemTime::now(), std::process::id());
    // `available_parallelism` follows this process's CPU affinity and its cgroup's quota rather
    // than the machine's count.
    let cores = match thread::available_parallelism() {
        Ok(cores) => cores,
        Err(error) => {
            eprintln!("gate: reading how many cores this process may use: {error}");
            return ExitCode::from(2);
        }
    };
    let forwarded: Vec<OsString> = env::args_os().skip(1).collect();
    let tools = keep::Tools::from_path();
    if let Some(what) = forwarded.first().and_then(|arg| keep::Release::named(arg)) {
        return released(&tools, what);
    }
    eprintln!("gate: --max-jobs {cores} --cores {cores}, from the cores this process may use");
    let sources = Sources::host();
    let room = match sources.machine() {
        Ok(machine) => {
            eprintln!(
                "gate: {} MiB of memory available and {} MiB in all, which the checks that \
                 declare memory are admitted by",
                mib(machine.memory),
                mib(machine.total)
            );
            Room::Read(machine)
        }
        Err(error) => {
            eprintln!(
                "gate: reading the machine's memory: {error}; the checks that declare memory run \
                 one at a time"
            );
            Room::Unread
        }
    };
    let shown = if sets_log_format(&forwarded) {
        Shown::AsNixWrote
    } else {
        Shown::Rendered
    };
    if let Err(error) = signals::install() {
        eprintln!("gate: installing its signal handlers: {error}");
        return ExitCode::from(2);
    }
    let nix = Nix {
        tools: tools.clone(),
        cores,
        forwarded,
        sources,
    };
    let mut relay = Relay::new(shown);
    let evaluated = std::sync::Mutex::new(Vec::new());
    let status = match admit::run(
        || {
            let checks = listed(&tools)?;
            *evaluated
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = checks.derivations();
            Ok(checks)
        },
        room,
        &nix,
        started,
        &mut |line, at| relay.line(line, at),
        &mut |said| eprintln!("{said}"),
    ) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("gate: {error}");
            return ExitCode::from(2);
        }
    };
    let (times, built) = relay.finish(started.elapsed());
    match env::current_dir().ok().as_deref().and_then(checkout) {
        Some(root) => {
            let checks = evaluated
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let written = env::current_exe()
                .map_err(|error| format!("finding the gate's own program: {error}"))
                .and_then(|entry| added::write(&tools, &root, &run, &built, &checks, &entry));
            match written {
                Ok(line) => eprintln!("{line}"),
                Err(error) => eprintln!("gate: naming what it built: {error}"),
            }
            compare(&times, status.success(), &root.join(KEPT));
            if status.success() {
                // the gate's result is Nix's. a keep that fails leaves the builds to the run's
                // own cleanup, as if none were kept.
                match keep::after_green(&tools, &root) {
                    Ok(lines) => lines.iter().for_each(|line| eprintln!("{line}")),
                    Err(error) => eprintln!("gate: keeping the dependency builds: {error}"),
                }
            }
        }
        None => eprintln!("gate: no Git checkout holds this directory, so no green gate is kept"),
    }
    exit_code(status)
}

/// the checks the flake defines for the system Nix builds for, each with its derivation and what
/// it declares, and each declared check's prerequisites, read from its derivation's references.
fn listed(tools: &keep::Tools) -> Result<Checks, String> {
    let system = keep::run(Command::new(&tools.nix).args([
        "eval",
        "--raw",
        "--impure",
        "--expr",
        "builtins.currentSystem",
    ]))
    .map_err(|error| error.to_string())?;
    let listing = keep::run(
        Command::new(&tools.nix)
            .args(["eval", "--raw"])
            .arg(format!(".#checks.{system}"))
            .args(["--apply", admit::LISTING]),
    )
    .map_err(|error| error.to_string())?;
    Checks::parse(&listing)?.needing(|derivation| {
        keep::run(
            keep::nix_store(tools)
                .args(["--query", "--references"])
                .arg(derivation),
        )
        .map(|listed| listed.lines().map(str::to_owned).collect())
        .map_err(|error| error.to_string())
    })
}

/// `gate release` and `gate released`. the paths let go go to stdout, for the store-delete tool.
fn released(tools: &keep::Tools, what: keep::Release) -> ExitCode {
    let listed = env::current_dir()
        .map_err(|error| error.to_string())
        .and_then(|dir| {
            let root = checkout(&dir).ok_or("no Git checkout holds this directory")?;
            keep::release(tools, &root, what).map_err(|error| error.to_string())
        });
    match listed {
        Ok(paths) => {
            print!("{paths}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("gate: {error}");
            ExitCode::from(2)
        }
    }
}

/// how the gate runs Nix.
struct Nix {
    tools: keep::Tools,
    cores: NonZeroUsize,
    forwarded: Vec<OsString>,
    sources: Sources,
}

impl admit::Runner for Nix {
    fn start(&self, job: &Job) -> io::Result<Child> {
        command(
            &self.tools.nix,
            job,
            self.cores,
            self.forwarded.iter().cloned(),
        )
        .stderr(Stdio::piped())
        .spawn()
    }

    fn available(&self) -> Option<u64> {
        self.sources.available().ok()
    }
}

/// the budget goes on the command line because the host's Nix configuration sets `max-jobs` and
/// `cores` for everything else its daemon builds, and the flake's derivations honour the
/// `NIX_BUILD_CORES` that follows from them.
///
/// `cores` is both the slot count and each build's cores, in each build the gate runs. every
/// build may use every core. the cargo compiles overlap at the start and the kernel shares the
/// cores between them. the binaries' compile, which most checks wait on, gets every core once
/// it's alone. with a slot per core, a ready build waits for a slot only when it would have no
/// core of its own anyway. a declared check's build holds one VM test, whose own cores are its
/// VMs'.
///
/// every build names derivations the listing evaluated once, so none evaluates the flake again.
/// `--keep-going` makes a red gate name every failing check rather than the first. internal-json
/// lets the gate time each build. Nix takes the last value a setting is given, so the caller's
/// arguments come last and can still narrow the budget or pick the log's format.
fn command(
    nix: &OsString,
    job: &Job,
    cores: NonZeroUsize,
    forwarded: impl IntoIterator<Item = OsString>,
) -> Command {
    let mut command = Command::new(nix);
    // a derivation's outputs, which Nix builds from its store path without evaluating the flake.
    let outputs = |derivation: &str| format!("{derivation}^*");
    match job {
        Job::Evaluate => {
            command.args(["flake", "check", "--no-build"]);
        }
        Job::Undeclared(derivations) => {
            command
                .args(["build", "--no-link"])
                .args(derivations.iter().map(|derivation| outputs(derivation)));
        }
        Job::Declared(declared) => {
            command.args(["build", "--no-link", &outputs(&declared.derivation)]);
        }
    }
    command
        .args([
            "-L",
            "--keep-going",
            "--log-format",
            "internal-json",
            "--max-jobs",
        ])
        .arg(cores.to_string())
        .arg("--cores")
        .arg(cores.to_string())
        .args(forwarded);
    command
}

/// how the gate passes Nix's stderr on.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Shown {
    /// as Nix wrote it, for a caller that picked the log's format, such as the bench's recorder
    /// reading internal-json itself.
    AsNixWrote,
    /// messages and build log lines as Nix prints them without internal-json, as
    /// `bench/src/cores/sampler.rs` shows them.
    Rendered,
}

fn sets_log_format(forwarded: &[OsString]) -> bool {
    forwarded.iter().any(|arg| {
        let arg = arg.as_encoded_bytes();
        arg == b"--log-format" || arg.starts_with(b"--log-format=")
    })
}

/// every Nix's stderr, relayed as it comes. it times each build from its start to its stop, and
/// keeps every derivation a build was started of. Nix's activity ids carry its pid, so the ids of
/// the gate's several Nix processes don't collide.
struct Relay {
    shown: Shown,
    timing: Timing,
    built: BTreeSet<String>,
    out: Vec<u8>,
}

impl Relay {
    fn new(shown: Shown) -> Relay {
        Relay {
            shown,
            timing: Timing::default(),
            built: BTreeSet::new(),
            out: Vec::new(),
        }
    }

    /// one line a Nix wrote, which came `at` after the gate started.
    fn line(&mut self, line: &[u8], at: Duration) {
        let event = shikumi_nixlog::event(line);
        self.out.clear();
        match &event {
            None => self.out.extend_from_slice(line),
            Some(_) if self.shown == Shown::AsNixWrote => self.out.extend_from_slice(line),
            Some(event) => {
                if let Some(text) = shikumi_nixlog::shown(event, |id| self.timing.running_name(id))
                {
                    self.out.extend_from_slice(text.as_bytes());
                }
            }
        }
        // a terminal that went away mustn't end the timing, or leave Nix blocked on a full pipe
        // nobody reads.
        let _ = io::stderr().lock().write_all(&self.out);
        match event {
            Some(Event::BuildStart { id, derivation }) => {
                self.timing.start(id, &derivation, at);
                self.built.insert(derivation);
            }
            Some(Event::Stop { id }) => self.timing.stop(id, at),
            _ => {}
        }
    }

    fn finish(self, wall: Duration) -> (Times, BTreeSet<String>) {
        (self.timing.finish(wall), self.built)
    }
}

/// the nearest directory at or above `dir` that holds `.git`, a directory in a checkout and a
/// file in a worktree.
fn checkout(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

/// prints this run against the last green one kept at `kept`, then keeps this one if it's green
/// and built something. a run that built nothing, such as one the cache answered whole, would
/// make the next run's every build look new.
fn compare(times: &Times, green: bool, kept: &Path) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let wall = times.wall.as_secs_f64();
    match fs::read_to_string(kept) {
        Ok(text) => match Kept::parse(&text) {
            Ok(last) => {
                for line in times::report(times, &last, now) {
                    eprintln!("{line}");
                }
            }
            Err(error) => eprintln!(
                "gate: {wall:.1} s; the green gate kept in {} isn't read: {error}",
                kept.display()
            ),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => eprintln!(
            "gate: {wall:.1} s; no green gate is kept in {} to compare with",
            kept.display()
        ),
        Err(error) => eprintln!(
            "gate: {wall:.1} s; reading the green gate kept in {}: {error}",
            kept.display()
        ),
    }
    if !green {
        eprintln!("gate: this gate failed, so the last green gate's times stay");
        return;
    }
    if times.builds.is_empty() {
        eprintln!(
            "gate: this gate built nothing it could time, so the last green gate's times stay"
        );
        return;
    }
    let record = Kept {
        ended: now,
        times: times.clone(),
    };
    if let Err(error) = write_whole(kept, &record.render()) {
        eprintln!(
            "gate: keeping this green gate's times in {}: {error}",
            kept.display()
        );
    }
}

/// written beside and renamed over, so a reader never sees half a file.
fn write_whole(at: &Path, text: &str) -> io::Result<()> {
    let dir = at.parent().expect("the written path has a directory");
    fs::create_dir_all(dir)?;
    let partial = at.with_extension("partial");
    fs::write(&partial, text)?;
    fs::rename(&partial, at)
}

/// Nix's own exit code, or the shell's 128 plus the signal that ended it.
fn exit_code(status: ExitStatus) -> ExitCode {
    let code = status
        .code()
        .or_else(|| status.signal().map(|sig| 128 + sig))
        .unwrap_or(2);
    ExitCode::from(u8::try_from(code).unwrap_or(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Nix takes a setting's last value, so the caller's arguments have to come after the gate's
    // own for a caller to narrow the budget or pick the log's format, in every Nix the gate runs.
    #[test]
    fn the_callers_arguments_come_last() {
        let forwarded = ["--max-jobs", "1", "--log-format", "bar"].map(OsString::from);
        let declared = admit::Declared {
            name: "conformance-x".to_owned(),
            derivation: "/nix/store/conformance-x.drv".to_owned(),
            memory: 1,
            prerequisites: Vec::new(),
        };
        for job in [
            Job::Evaluate,
            Job::Undeclared(vec!["/nix/store/format.drv".to_owned()]),
            Job::Declared(declared),
        ] {
            let command = command(
                &"nix".into(),
                &job,
                NonZeroUsize::new(16).unwrap(),
                forwarded.clone(),
            );
            let args: Vec<_> = command.get_args().collect();
            assert!(
                args.ends_with(&forwarded.each_ref().map(OsString::as_os_str)),
                "{job:?}: the caller's arguments aren't last: {args:?}"
            );
        }
    }

    // every build names the derivations the listing evaluated, so no build fetches and evaluates
    // the flake again before its own build starts, on the gate's critical path.
    #[test]
    fn a_build_names_derivations_and_never_the_flake() {
        let declared = admit::Declared {
            name: "conformance-x".to_owned(),
            derivation: "/nix/store/conformance-x.drv".to_owned(),
            memory: 1,
            prerequisites: Vec::new(),
        };
        let undeclared = vec![
            "/nix/store/format.drv".to_owned(),
            "/nix/store/driver.drv".to_owned(),
        ];
        let built = |job: Job| -> Vec<String> {
            command(
                &"nix".into(),
                &job,
                NonZeroUsize::new(16).unwrap(),
                Vec::new(),
            )
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .filter(|arg| arg.starts_with('/') || arg.starts_with(".#"))
            .collect()
        };
        assert_eq!(
            built(Job::Declared(declared)),
            ["/nix/store/conformance-x.drv^*"]
        );
        assert_eq!(
            built(Job::Undeclared(undeclared)),
            ["/nix/store/format.drv^*", "/nix/store/driver.drv^*"]
        );
    }

    // a caller that picks the log's format gets Nix's lines as they came, in either spelling.
    #[test]
    fn a_caller_s_log_format_is_seen() {
        let args = |list: &[&str]| list.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(sets_log_format(&args(&["--log-format", "internal-json"])));
        assert!(sets_log_format(&args(&["-v", "--log-format=raw"])));
        assert!(!sets_log_format(&args(&["--max-jobs", "1"])));
    }

    // two builds' lines are timed, and what a run built is the derivations its streams started,
    // so a run that frees what it added can name them. nixlog's tests check the line shown for
    // each.
    #[test]
    fn the_relay_times_its_builds_and_names_what_they_built() {
        let lines = [
            r#"@nix {"action":"start","id":1,"type":105,"fields":["/nix/store/a-clippy.drv"]}"#,
            r#"@nix {"action":"result","id":1,"type":101,"fields":["warning: x"]}"#,
            r#"@nix {"action":"start","id":2,"type":105,"fields":["/nix/store/b-nextest.drv"]}"#,
            r#"@nix {"action":"stop","id":1}"#,
            r#"@nix {"action":"stop","id":2}"#,
            "plain line",
        ];
        let mut relay = Relay::new(Shown::Rendered);
        for (at, line) in lines.iter().enumerate() {
            relay.line(
                format!("{line}\n").as_bytes(),
                Duration::from_secs(at as u64 + 1),
            );
        }
        let (times, built) = relay.finish(Duration::from_secs(10));
        assert_eq!(
            times.builds.keys().collect::<Vec<_>>(),
            ["clippy", "nextest"]
        );
        assert_eq!(
            built.into_iter().collect::<Vec<_>>(),
            ["/nix/store/a-clippy.drv", "/nix/store/b-nextest.drv"]
        );
        assert!(times.before_first_build.is_some_and(|at| at <= times.wall));
    }

    // a failing Nix's exit code is the gate's.
    #[test]
    fn a_nix_s_exit_code_is_the_gate_s() {
        assert_eq!(exit_code(ExitStatus::from_raw(3 << 8)), ExitCode::from(3));
        assert_eq!(exit_code(ExitStatus::from_raw(15)), ExitCode::from(143));
    }

    // a green run that built something replaces the kept times. a red run, or one that built
    // nothing, leaves them, and the next run compares with what's kept.
    #[test]
    fn only_a_green_run_that_built_something_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join(KEPT);
        let built = |wall: u64| Times {
            wall: std::time::Duration::from_secs(wall),
            before_first_build: Some(std::time::Duration::from_secs(1)),
            builds: [(
                "clippy".to_owned(),
                times::Built {
                    count: 1,
                    wall: std::time::Duration::from_secs(wall - 1),
                },
            )]
            .into(),
        };
        let read = || {
            Kept::parse(&fs::read_to_string(&kept).unwrap())
                .unwrap()
                .times
        };
        compare(&built(100), true, &kept);
        assert_eq!(read(), built(100));
        compare(&built(200), false, &kept);
        let nothing = Times {
            builds: Default::default(),
            ..built(300)
        };
        compare(&nothing, true, &kept);
        assert_eq!(read(), built(100));
        compare(&built(50), true, &kept);
        assert_eq!(read(), built(50));
    }

    #[test]
    fn a_worktree_s_git_file_marks_its_checkout() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".git"), "gitdir: elsewhere\n").unwrap();
        let inner = dir.path().join("crates/x");
        fs::create_dir_all(&inner).unwrap();
        assert_eq!(checkout(&inner).as_deref(), Some(dir.path()));
    }
}
