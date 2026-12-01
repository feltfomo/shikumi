//! the repository's gate: `nix flake check` over every check the flake defines, with its build slots
//! and each build's cores sized from the machine this process runs on, its time against the last
//! green gate's, the dependency builds a green gate keeps for the next, and what each run built.
//! the gate's entry is built from no crate outside this repository, as `flake.nix` says.

mod added;
mod keep;
mod signals;
mod times;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::num::NonZeroUsize;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::time::{Instant, SystemTime};
use std::{env, fs, thread};

use nixlog::Event;
use times::{Kept, Times, Timing};

/// where a green run's times are kept, under the checkout's root; `.runtime/` is gitignored.
const KEPT: &str = ".runtime/gate/last-green";

fn main() -> ExitCode {
    let started = Instant::now();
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
    let shown = if sets_log_format(&forwarded) {
        Shown::AsNixWrote
    } else {
        Shown::Rendered
    };
    if let Err(error) = signals::install() {
        eprintln!("gate: installing its signal handlers: {error}");
        return ExitCode::from(2);
    }
    let (status, times, built) = match run(command(cores, forwarded), shown, started) {
        Ok(ran) => ran,
        Err(error) => {
            eprintln!("gate: running nix: {error}");
            return ExitCode::from(2);
        }
    };
    match env::current_dir().ok().as_deref().and_then(checkout) {
        Some(root) => {
            match added::write(&tools, &root, &built) {
                Ok(line) => eprintln!("{line}"),
                Err(error) => eprintln!("gate: naming what it built: {error}"),
            }
            compare(&times, status.success(), &root.join(KEPT));
            if status.success() {
                // the gate's result is Nix's: a keep that fails leaves the builds to the run's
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

/// `gate release` and `gate released`: the paths let go on stdout, for the store-delete tool.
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

/// the budget goes on the command line because the host's Nix configuration sets `max-jobs` and
/// `cores` for everything else its daemon builds, and the flake's derivations honour the
/// `NIX_BUILD_CORES` that follows from them.
///
/// `cores` is both the slot count and each build's cores. every build may use every core: the
/// cargo compiles overlap at the start and the kernel shares the cores between them, and the
/// binaries' compile, which most checks wait on, gets every core once it's alone. a slot per core
/// means a ready build waits for a slot only when it would have no core of its own anyway.
///
/// `--keep-going` so a red gate names every failing check rather than the first. internal-json
/// so the gate can time each build. the caller's arguments, such as `--log-format
/// internal-json`, come last, and Nix takes the last value a setting is given, so a caller can
/// still narrow the budget or pick the log's format.
fn command(cores: NonZeroUsize, forwarded: impl IntoIterator<Item = OsString>) -> Command {
    let mut command = Command::new("nix");
    command
        .args(["flake", "check", "-L", "--keep-going"])
        .args(["--log-format", "internal-json", "--max-jobs"])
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

/// runs Nix to its end, relaying its stderr and timing each build from it as it goes, and gives
/// every derivation it started a build of. the times are measured from `started`, this process's
/// start.
fn run(
    mut command: Command,
    shown: Shown,
    started: Instant,
) -> io::Result<(ExitStatus, Times, BTreeSet<String>)> {
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    signals::started(child.id());
    let stderr = child.stderr.take().expect("stderr is piped above");
    let relayed = relay(BufReader::new(stderr), shown, started);
    // Nix is waited for even when its log can't be read, so it isn't left running unreaped.
    let status = child.wait();
    signals::reaped();
    let (timing, built) = relayed?;
    Ok((status?, timing.finish(started.elapsed()), built))
}

/// reads Nix's stderr to its end, which comes when every process holding the pipe has closed it.
fn relay(
    mut reader: impl BufRead,
    shown: Shown,
    started: Instant,
) -> io::Result<(Timing, BTreeSet<String>)> {
    let mut timing = Timing::default();
    let mut built = BTreeSet::new();
    let mut terminal = io::stderr().lock();
    let mut line = Vec::new();
    let mut out = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok((timing, built));
        }
        let at = started.elapsed();
        let event = nixlog::event(&line);
        out.clear();
        match &event {
            None => out.extend_from_slice(&line),
            Some(_) if shown == Shown::AsNixWrote => out.extend_from_slice(&line),
            Some(event) => {
                if let Some(text) = nixlog::shown(event, |id| timing.running_name(id)) {
                    out.extend_from_slice(text.as_bytes());
                }
            }
        }
        // a terminal that went away mustn't end the timing, or leave Nix blocked on a full pipe
        // nobody reads.
        let _ = terminal.write_all(&out);
        match event {
            Some(Event::BuildStart { id, derivation }) => {
                timing.start(id, &derivation, at);
                built.insert(derivation);
            }
            Some(Event::Stop { id }) => timing.stop(id, at),
            _ => {}
        }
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
/// and built something; a run that built nothing, such as one the cache answered whole, would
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
    // own for a caller to narrow the budget or pick the log's format.
    #[test]
    fn the_callers_arguments_come_last() {
        let forwarded = ["--max-jobs", "1", "--log-format", "bar"].map(OsString::from);
        let command = command(NonZeroUsize::new(16).unwrap(), forwarded.clone());
        let args: Vec<_> = command.get_args().collect();
        assert!(
            args.ends_with(&forwarded.each_ref().map(OsString::as_os_str)),
            "the caller's arguments aren't last: {args:?}"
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

    // a stand-in for Nix writes two builds' lines and fails: its exit code comes back as it was,
    // and the builds are timed from its log. the line shown for each is checked by `log`'s tests.
    #[test]
    fn a_run_times_its_builds_and_keeps_nix_s_exit_code() {
        let script = r#"
            echo '@nix {"action":"start","id":1,"type":105,"fields":["/nix/store/a-clippy.drv"]}' >&2
            echo '@nix {"action":"result","id":1,"type":101,"fields":["warning: x"]}' >&2
            echo '@nix {"action":"stop","id":1}' >&2
            echo '@nix {"action":"start","id":2,"type":105,"fields":["/nix/store/b-nextest.drv"]}' >&2
            echo '@nix {"action":"stop","id":2}' >&2
            echo 'plain line' >&2
            exit 3
        "#;
        let mut stand_in = Command::new("sh");
        stand_in.args(["-c", script]);
        let started = Instant::now();
        let (status, times, built) = run(stand_in, Shown::Rendered, started).unwrap();
        assert_eq!(status.code(), Some(3));
        assert_eq!(exit_code(status), ExitCode::from(3));
        assert_eq!(
            times.builds.keys().collect::<Vec<_>>(),
            ["clippy", "nextest"]
        );
        // what a run built is the derivations its stream started, so a run that frees what it
        // added can name them.
        assert_eq!(
            built.into_iter().collect::<Vec<_>>(),
            ["/nix/store/a-clippy.drv", "/nix/store/b-nextest.drv"]
        );
        assert!(times.before_first_build.is_some_and(|at| at <= times.wall));
    }

    // a green run that built something replaces the kept times; a red run, or one that built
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
