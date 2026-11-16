//! the clocks a measurement reads: the monotonic clock steps are timed on, CPU time of a child
//! process tree or of the whole machine, and a description of the machine itself.

use std::io;
use std::process::{Command, Output};

use shikumi_contract::Text;
use shikumi_sandbox::count::Counts;
use shikumi_trace::{monotonic_ns, unix_ms};

use crate::record::{CpuTime, Machine};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    pub started_at_unix_ms: u64,
    /// the monotonic-clock reading the wall time starts from, which a timeline anchors on.
    pub start_ns: u64,
    pub wall_time_ns: u64,
    /// the measured child's and every descendant's it waited for.
    pub process_tree: CpuTime,
    /// the whole machine's over the same window, from [`machine_cpu`].
    pub machine: CpuTime,
}

/// user and system CPU time summed over every CPU of the machine, from `/proc/stat`. it's the
/// only CPU measure that sees work a daemon does on a client's behalf, so it's what a build
/// through the store is charged with; it includes whatever else the machine ran meanwhile.
pub fn machine_cpu() -> io::Result<CpuTime> {
    let stat = std::fs::read_to_string("/proc/stat")?;
    // SAFETY: sysconf only reads a configuration value.
    let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    cpu_times(&stat, u64::try_from(per_second).unwrap_or(100).max(1))
}

/// user and system time from `/proc/stat`'s first line: user and nice are user time, system, irq
/// and softirq system time, in ticks of `per_second`.
fn cpu_times(stat: &str, per_second: u64) -> io::Result<CpuTime> {
    let line = stat
        .lines()
        .find(|line| line.starts_with("cpu "))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "/proc/stat has no cpu line"))?;
    let ticks: Vec<u64> = line
        .split_ascii_whitespace()
        .skip(1)
        .map(|field| field.parse().unwrap_or(0))
        .collect();
    let field = |index: usize| ticks.get(index).copied().unwrap_or(0);
    let ns = |ticks: u64| ticks * (1_000_000_000 / per_second);
    Ok(CpuTime {
        user_ns: ns(field(0) + field(1)),
        system_ns: ns(field(2) + field(5) + field(6)),
    })
}

/// runs `command` to completion and measures it, and counts its calls when `counted`, which
/// slows each call it counts, so a counted run's times are never a measurement. CPU time comes
/// from the difference in `RUSAGE_CHILDREN` across the run, which counts the child and every
/// descendant it waited for, so rustc processes under Cargo are included. the difference is only
/// this child's while no other thread in the process reaps a child during the run, so callers
/// measure from one thread.
pub fn run_measured(
    command: &mut Command,
    counted: bool,
) -> io::Result<(Measurement, Output, Option<Counts>)> {
    let tree = children_rusage()?;
    let machine = machine_cpu()?;
    let started_at_unix_ms = unix_ms();
    let start_ns = monotonic_ns();
    let (output, counts) = match counted {
        true => {
            let (output, counts) = shikumi_sandbox::count::count(|| command.output())?;
            (output?, Some(counts))
        }
        false => (command.output()?, None),
    };
    let wall_time_ns = monotonic_ns() - start_ns;
    let measurement = Measurement {
        started_at_unix_ms,
        start_ns,
        wall_time_ns,
        process_tree: children_rusage()?.since(tree),
        machine: machine_cpu()?.since(machine),
    };
    Ok((measurement, output, counts))
}

/// the CPU time of every child this process has waited for, and their descendants it waited for.
fn children_rusage() -> io::Result<CpuTime> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes a complete rusage into the pointer it's given and reads nothing from
    // it; the buffer is zeroed, properly aligned and lives for the call.
    let status = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: getrusage returned 0, so it initialised the struct.
    let usage = unsafe { usage.assume_init() };
    let ns = |t: libc::timeval| {
        let seconds = u64::try_from(t.tv_sec).unwrap_or(0);
        let micros = u64::try_from(t.tv_usec).unwrap_or(0);
        seconds
            .saturating_mul(1_000_000_000)
            .saturating_add(micros * 1_000)
    };
    Ok(CpuTime {
        user_ns: ns(usage.ru_utime),
        system_ns: ns(usage.ru_stime),
    })
}

/// describes this machine. `name` overrides the host name, which is what a published result should
/// carry when the host name itself is private.
pub fn machine(name: Option<Text>) -> io::Result<Machine> {
    let name = match name {
        Some(name) => name,
        None => Text::new(hostname()?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?,
    };
    let logical_cpus = std::thread::available_parallelism()
        .map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX));
    Ok(Machine {
        name,
        cpu_model: cpu_model(),
        logical_cpus,
        os: Text::new(std::env::consts::OS).expect("the target os name is never empty"),
        arch: Text::new(std::env::consts::ARCH).expect("the target arch name is never empty"),
    })
}

fn hostname() -> io::Result<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: gethostname writes at most buffer.len() bytes into the buffer it's given.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
    Ok(String::from_utf8_lossy(&buffer[..end]).into_owned())
}

/// Linux reports the model in /proc/cpuinfo; elsewhere the field is null rather than a guess.
fn cpu_model() -> Option<Text> {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    cpuinfo
        .lines()
        .find_map(|line| line.strip_prefix("model name")?.split_once(':'))
        .and_then(|(_, model)| Text::new(model.trim()).ok())
}

/// has the kernel write every dirty page to the disk and waits for it, off the runtime's workers,
/// so a timed job doesn't pay for the writeback of whatever ran before it.
pub async fn flush() -> Result<(), String> {
    tokio::task::spawn_blocking(|| {
        // SAFETY: sync takes no arguments and can't fail.
        unsafe { libc::sync() }
    })
    .await
    .map_err(|e| format!("flushing the disk before a timed job: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_cpu_time_of_the_child() {
        // a busy loop in a child shell; its CPU time must show up even though this process idles.
        let mut command = Command::new("sh");
        command.args(["-c", "i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done"]);
        let (measurement, output, _) = run_measured(&mut command, false).unwrap();
        assert!(output.status.success());
        let tree = measurement.process_tree;
        assert!(tree.user_ns + tree.system_ns > 0);
        assert!(measurement.wall_time_ns > 0);
    }

    // the fields `machine_cpu` charges: user and nice as user time; system, irq and softirq as
    // system time; idle, iowait and steal left out.
    #[test]
    fn cpu_times_sum_the_user_and_system_fields() {
        let stat = "cpu  10 2 30 400 50 6 7 80 0 0\ncpu0 1 1 1 1 1 1 1 1 0 0\n";
        let times = cpu_times(stat, 100).unwrap();
        assert_eq!(times.user_ns, 12 * 10_000_000);
        assert_eq!(times.system_ns, (30 + 6 + 7) * 10_000_000);
        assert!(cpu_times("intr 1 2 3\n", 100).is_err());
    }
}
