//! a command run to its end with what it cost: its wall time, and the CPU time of the command and
//! every process it waited for, read from `wait4`'s usage.

use std::io;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::report::Cost;

/// a command that ran to its end, or was killed past its deadline.
#[derive(Debug)]
pub(crate) struct Ran {
    pub(crate) status: ExitStatus,
    pub(crate) cost: Cost,
    /// whether it outlived its deadline and was killed.
    pub(crate) timed_out: bool,
}

/// runs `command` to its end and gives its stdout, or fails as `<what>: <program> exited <status>:
/// <stderr>`. a stream the command already sends elsewhere isn't captured.
pub(crate) fn output(command: &mut Command, what: &str) -> Result<String, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let ran = command
        .output()
        .map_err(|error| format!("{what}: {program}: {error}"))?;
    if ran.status.success() {
        Ok(String::from_utf8_lossy(&ran.stdout).into_owned())
    } else {
        Err(format!(
            "{what}: {program} exited {}: {}",
            ran.status,
            String::from_utf8_lossy(&ran.stderr).trim()
        ))
    }
}

/// copies the tree at `from` to `to`, every file readable and writable by whoever copies it,
/// since what's copied is often from the store, where nothing is writable.
pub(crate) fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    output(
        shikumi_descriptors::command("cp")
            .args(["-r", "--no-preserve=mode"])
            .arg(from)
            .arg(to),
        &format!("copying {} to {}", from.display(), to.display()),
    )
    .map(drop)
}

/// runs `command` to its end, killing it once it's run `deadline`.
pub(crate) fn run(command: &mut Command, deadline: Option<Duration>) -> io::Result<Ran> {
    let started = Instant::now();
    let child = command.spawn()?;
    wait(child, started, deadline)
}

/// waits for `child`, started at `started`, killing it past `deadline`.
fn wait(mut child: Child, started: Instant, deadline: Option<Duration>) -> io::Result<Ran> {
    let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
    let mut timed_out = false;
    loop {
        let mut status = 0;
        // SAFETY: a zeroed rusage is a valid value for wait4 to fill.
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // std and rustix reap a child without its usage, which is what gives the CPU time.
        // SAFETY: pid is this process's own child, not yet waited for, and both pointers are to
        // locals that outlive the call.
        let waited = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut usage) };
        if waited < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if waited == pid {
            let cpu = |time: libc::timeval| {
                u64::try_from(time.tv_sec).unwrap_or(0) * 1000
                    + u64::try_from(time.tv_usec).unwrap_or(0) / 1000
            };
            return Ok(Ran {
                status: ExitStatus::from_raw(status),
                cost: Cost {
                    wall_ms: millis(started.elapsed()),
                    cpu_ms: cpu(usage.ru_utime) + cpu(usage.ru_stime),
                },
                timed_out,
            });
        }
        if !timed_out && deadline.is_some_and(|deadline| started.elapsed() > deadline) {
            timed_out = true;
            child.kill()?;
        }
        // a child's end comes as SIGCHLD, which nothing here waits on, so the loop looks again at
        // a pace that costs nothing beside a VM's minutes.
        shikumi_parallel::pause(Duration::from_millis(200));
    }
}

/// runs `command` as [`run`] does, with its stdout read a line at a time on a thread of its own,
/// each line passed to `each` and then written to this process's stdout.
pub(crate) fn run_reading(
    command: &mut Command,
    deadline: Option<Duration>,
    mut each: impl FnMut(&str) + Send + 'static,
) -> io::Result<Ran> {
    command.stdout(std::process::Stdio::piped());
    let started = Instant::now();
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout to read"))?;
    let reader = shikumi_parallel::thread::dedicated("boot-console", move || {
        use std::io::BufRead;
        let mut out = std::io::stdout();
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            each(&line);
            let _ = std::io::Write::write_all(&mut out, format!("{line}\n").as_bytes());
        }
    })?;
    let ran = wait(child, started, deadline);
    reader.join();
    ran
}

pub(crate) fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// every core's busy time, read from the kernel's CPU counters at one path, which is /proc/stat
/// on a machine and a file of a test's own in a test.
#[derive(Debug, Clone)]
pub(crate) struct Busy {
    stat: PathBuf,
}

impl Busy {
    pub(crate) fn new(stat: PathBuf) -> Self {
        Self { stat }
    }

    /// the busy time so far, in milliseconds, as every reader of the counters charges it. a step's
    /// CPU is the difference across it, which counts the daemon's builds as well as the step's own
    /// processes. zero where the counters can't be read.
    pub(crate) fn ms(&self) -> u64 {
        let Ok(stat) = std::fs::read_to_string(&self.stat) else {
            return 0;
        };
        let Ok(ticks) = shikumi_parallel::sched::ticks_per_second() else {
            return 0;
        };
        busy_ms(&stat, ticks.get())
    }
}

fn busy_ms(stat: &str, per_second: u64) -> u64 {
    let Some(line) = stat.lines().find(|line| line.starts_with("cpu ")) else {
        return 0;
    };
    let (user, system) = shikumi_parallel::sched::busy_ticks(
        line.split_ascii_whitespace()
            .skip(1)
            .map(|field| field.parse().unwrap_or(0)),
    );
    (user + system) * 1000 / per_second
}

#[cfg(test)]
mod tests {
    use super::*;

    // steal is time the host gave another guest, so a step's busy time leaves it out, as the
    // bench's readers do.
    #[test]
    fn busy_time_leaves_steal_out() {
        // user nice system idle iowait irq softirq steal, in ticks of 100 a second.
        let stat = "cpu  100 10 50 900 40 5 5 300 0 0\ncpu0 100 10 50 900 40 5 5 300 0 0\n";
        assert_eq!(busy_ms(stat, 100), 1700);
    }

    #[test]
    fn counters_that_can_t_be_read_give_none() {
        let busy = Busy::new(PathBuf::from("/nonexistent/stat"));
        assert_eq!(busy.ms(), 0);
        assert_eq!(busy_ms("intr 1\n", 100), 0);
    }

    #[test]
    fn a_failing_program_is_named_with_its_status_and_stderr() {
        let error = output(
            shikumi_descriptors::command("sh").args(["-c", "echo nope >&2; exit 3"]),
            "probing",
        )
        .expect_err("a failing program passed");
        assert!(error.starts_with("probing: sh exited"), "{error}");
        assert!(error.ends_with("nope"), "{error}");
    }
}
