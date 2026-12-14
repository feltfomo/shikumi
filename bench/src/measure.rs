//! the clocks a measurement reads: the monotonic clock steps are timed on, CPU time of a child
//! process tree or of the whole machine, the most memory a build held at once, the machine's
//! memory, swap and stalls around a build, and a description of the machine itself.

use std::io;
use std::process::{Command, Output};

use shikumi_contract::Text;
use shikumi_sandbox::count::Counts;
use shikumi_trace::{monotonic_ns, unix_ms};

use crate::record::{Conditions, CpuTime, Machine, Stall};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    pub started_at_unix_ms: u64,
    /// the monotonic-clock reading the wall time starts from, which a timeline anchors on.
    pub start_ns: u64,
    pub wall_time_ns: u64,
    /// the measured child's and every descendant's it waited for.
    pub process_tree: CpuTime,
    /// the job's over the same window, its own cgroup's and the daemon's, from [`CpuReading`].
    pub job: Option<CpuTime>,
    /// the whole machine's over the same window, from [`machine_cpu`].
    pub machine: CpuTime,
    /// the most memory the measuring process's cgroup held at once over the build, from
    /// [`PeakMemory`]; none where it can't be read.
    pub peak_memory_bytes: Option<u64>,
    /// the machine around the build, from [`ConditionsReading`]; none where it can't be read.
    pub conditions: Option<Conditions>,
}

/// the most memory the cgroup this process is in held at once, from its `memory.peak`, which
/// the kernel keeps as a high-water mark, so no peak falls between two readings. a write resets
/// the mark for the file it was opened as, which Linux allows from 6.12 (`memory_peak_write` in
/// `mm/memcontrol.c`, documented under `memory.peak` in
/// `Documentation/admin-guide/cgroup-v2.rst`), so a measurement opens it as a build starts and
/// reads it once the build has exited. it counts every process
/// in the cgroup, the build's own descendants among them, and the page cache and memory
/// filesystem pages they made; a daemon's work for the build is in the daemon's cgroup, not
/// here. run alone in a cgroup of its own, as a queued measurement is, it's the build's.
#[derive(Debug)]
pub struct PeakMemory(std::fs::File);

/// the cgroups a measurement charges, as `/proc/self/cgroup` lists them: under a recorder, the
/// job's cgroup it names in [`crate::cores::JOB_CGROUP_VAR`], since a counted step runs the
/// measured build in a child cgroup of the job's, which has no `memory.peak` and holds none of the
/// rest of the job; else this process's own.
fn measured_cgroups(job: Option<String>, own: impl FnOnce() -> String) -> String {
    match job {
        Some(job) if !job.is_empty() => format!("0::{job}\n"),
        _ => own(),
    }
}

fn this_measurement_s_cgroups() -> String {
    measured_cgroups(std::env::var(crate::cores::JOB_CGROUP_VAR).ok(), || {
        std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default()
    })
}

impl PeakMemory {
    /// the mark, reset now; none where the measured cgroup has no `memory.peak` that a write
    /// resets.
    pub fn start() -> Option<Self> {
        use std::io::Write;
        let cgroups = this_measurement_s_cgroups();
        let path = Self::file(&cgroups)?;
        let mut file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .ok()?;
        file.write_all(b"reset\n").ok()?;
        Some(Self(file))
    }

    /// the most bytes the cgroup held since the mark was reset.
    pub fn read(mut self) -> Option<u64> {
        use std::io::{Read, Seek};
        self.0.seek(io::SeekFrom::Start(0)).ok()?;
        let mut text = String::new();
        self.0.read_to_string(&mut text).ok()?;
        text.trim().parse().ok()
    }

    /// the `memory.peak` of the unified hierarchy's cgroup `/proc/self/cgroup` names, whose
    /// line is `0::` and the cgroup's path.
    fn file(cgroups: &str) -> Option<std::path::PathBuf> {
        let path = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
        Some(
            std::path::Path::new("/sys/fs/cgroup")
                .join(path.trim_start_matches('/'))
                .join("memory.peak"),
        )
    }
}

/// the daemon's cgroup, by its path in the unified hierarchy, which [`charge_daemon`] sets once
/// for the process.
static DAEMON_CGROUP: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// names the daemon's cgroup, whose CPU every measurement from now on charges to the job beside
/// the job's own. a daemon's work for a build runs in the daemon's cgroup, never the client's,
/// and how it's placed is the host's: one service, or a slice of one per connection. the cgroup
/// is charged whole, every other client's work in it too, so the figure is the build's alone
/// only while nothing else uses the daemon. two readings can't pick out the build's own
/// connections: one service has none to pick, and a connection that closes inside the window
/// takes its unit's cgroup with it before the second reading; `cores record` samples the units
/// for that.
pub fn charge_daemon(cgroup: std::path::PathBuf) {
    let _ = DAEMON_CGROUP.set(cgroup);
}

/// a reading of the CPU a measurement charges: the job's, its own cgroup's and the daemon's
/// together, and the machine's beside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuReading {
    /// none where either cgroup's `cpu.stat` can't be read, or no daemon cgroup was named.
    pub job: Option<CpuTime>,
    pub machine: CpuTime,
}

impl CpuReading {
    pub fn now() -> io::Result<Self> {
        let cgroups = this_measurement_s_cgroups();
        Ok(Self {
            job: job_cpu(
                std::path::Path::new("/sys/fs/cgroup"),
                &cgroups,
                DAEMON_CGROUP.get().map(std::path::PathBuf::as_path),
            ),
            machine: machine_cpu()?,
        })
    }

    /// what was spent between `earlier` and this reading. a counter that went backwards, as a
    /// cgroup removed and made again under the same path does, has lost what it counted in
    /// between, so it's refused rather than read as nothing spent.
    pub fn since(self, earlier: Self) -> io::Result<Self> {
        let spent = |what: &str, now: CpuTime, then: CpuTime| match now.user_ns >= then.user_ns
            && now.system_ns >= then.system_ns
        {
            true => Ok(now.since(then)),
            false => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{what}'s CPU counter went backwards, from {then:?} to {now:?}"),
            )),
        };
        Ok(Self {
            job: self
                .job
                .zip(earlier.job)
                .map(|(now, then)| spent("the job", now, then))
                .transpose()?,
            machine: spent("the machine", self.machine, earlier.machine)?,
        })
    }
}

/// the CPU the cgroup `cgroups` names as this process's, and `daemon`, spent in all, from each
/// `cpu.stat` under `root`; none if either can't be read or the daemon's is the job's own or
/// inside it, where its work would count twice.
fn job_cpu(
    root: &std::path::Path,
    cgroups: &str,
    daemon: Option<&std::path::Path>,
) -> Option<CpuTime> {
    let own = cgroups.lines().find_map(|line| line.strip_prefix("0::"))?;
    let own = std::path::Path::new(own.trim_start_matches('/'));
    let daemon = daemon?.strip_prefix("/").ok()?;
    if daemon.starts_with(own) || own.starts_with(daemon) {
        return None;
    }
    let stat = |cgroup: &std::path::Path| -> Option<CpuTime> {
        let text = std::fs::read_to_string(root.join(cgroup).join("cpu.stat")).ok()?;
        let field = |name: &str| {
            text.lines().find_map(|line| {
                line.strip_prefix(name)?
                    .strip_prefix(' ')?
                    .parse::<u64>()
                    .ok()
            })
        };
        Some(CpuTime {
            user_ns: field("user_usec")? * 1_000,
            system_ns: field("system_usec")? * 1_000,
        })
    };
    let (a, b) = (stat(own)?, stat(daemon)?);
    Some(CpuTime {
        user_ns: a.user_ns + b.user_ns,
        system_ns: a.system_ns + b.system_ns,
    })
}

/// user and system CPU time summed over every CPU of the machine, from `/proc/stat`. it sees
/// everything the machine ran over a window, whatever ran it, so it stands beside the job's as
/// the load the build ran under.
pub fn machine_cpu() -> io::Result<CpuTime> {
    let stat = std::fs::read_to_string("/proc/stat")?;
    cpu_times(&stat, ticks_per_second()?.get())
}

/// the kernel's clock ticks a second, which /proc's CPU times count in.
pub(crate) fn ticks_per_second() -> io::Result<std::num::NonZeroU64> {
    // SAFETY: sysconf only reads a configuration value.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks)
        .ok()
        .and_then(std::num::NonZeroU64::new)
        .ok_or_else(|| io::Error::other("sysconf gives no clock tick rate"))
}

/// a `/proc/stat` cpu line's busy ticks from its fields after the name, as user and system time:
/// user and nice are user time, system, irq and softirq system time, and idle, iowait and steal
/// are left out. every reader of /proc/stat charges busy time this way.
pub(crate) fn busy_ticks(fields: impl Iterator<Item = u64>) -> (u64, u64) {
    let mut busy = (0, 0);
    for (index, ticks) in fields.take(7).enumerate() {
        match index {
            0 | 1 => busy.0 += ticks,
            2 | 5 | 6 => busy.1 += ticks,
            _ => {}
        }
    }
    busy
}

/// user and system time from `/proc/stat`'s first line, in ticks of `per_second`.
fn cpu_times(stat: &str, per_second: u64) -> io::Result<CpuTime> {
    let line = stat
        .lines()
        .find(|line| line.starts_with("cpu "))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "/proc/stat has no cpu line"))?;
    let (user, system) = busy_ticks(
        line.split_ascii_whitespace()
            .skip(1)
            .map(|field| field.parse().unwrap_or(0)),
    );
    let ns = |ticks: u64| ticks * (1_000_000_000 / per_second);
    Ok(CpuTime {
        user_ns: ns(user),
        system_ns: ns(system),
    })
}

/// the machine around a build, read as it starts and again as it ends: what [`Conditions`]
/// records. each read is of one /proc file whose text a parser below takes, so a test plants the
/// text, never the machine's.
#[derive(Debug, Clone, Copy)]
pub struct ConditionsReading {
    memory: MemoryReading,
    swapped: (u64, u64),
    memory_stall: Option<Stall>,
    io_stall: Option<Stall>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct MemoryReading {
    available: u64,
    free: u64,
    swap_total: u64,
    swap_free: u64,
}

impl ConditionsReading {
    /// the machine now; none where /proc/meminfo or /proc/vmstat can't be read.
    /// a kernel without pressure files gives stalls of none.
    pub fn now() -> Option<Self> {
        let read = |path: &str| std::fs::read_to_string(path).ok();
        Some(Self {
            memory: memory(&read("/proc/meminfo")?)?,
            swapped: swapped(&read("/proc/vmstat")?)?,
            memory_stall: read("/proc/pressure/memory").and_then(|text| pressure(&text)),
            io_stall: read("/proc/pressure/io").and_then(|text| pressure(&text)),
        })
    }

    /// the conditions from this reading at a build's start to `end`, at its end: memory and swap
    /// as it started, the least memory available while it ran, as [`LeastAvailable`] read it,
    /// and what swapped and stalled in between.
    pub fn until(self, end: Self, least_available: Option<u64>) -> Conditions {
        let grew = |start: Option<Stall>, end: Option<Stall>| Some(end?.since(start?));
        Conditions {
            memory_available_bytes: self.memory.available,
            memory_available_least_bytes: least_available,
            memory_free_bytes: self.memory.free,
            swap_total_bytes: self.memory.swap_total,
            swap_free_bytes: self.memory.swap_free,
            swapped_in_pages: end.swapped.0.saturating_sub(self.swapped.0),
            swapped_out_pages: end.swapped.1.saturating_sub(self.swapped.1),
            memory_stall: grew(self.memory_stall, end.memory_stall),
            io_stall: grew(self.io_stall, end.io_stall),
        }
    }
}

/// each of `names`' line in a keyed /proc file, /proc/meminfo, /proc/vmstat or /proc/<pid>/io:
/// the number after the name, which a colon or a space ends, and whatever unit follows it. none
/// for a name the file has no line of, or whose number doesn't fit. the one reader every keyed
/// file goes through, so each is read, and overflows, the same way.
pub(crate) fn keyed<'a, const N: usize>(
    text: &'a [u8],
    names: [&str; N],
) -> [Option<(u64, &'a [u8])>; N] {
    let mut found = [None; N];
    for line in text.split(|&b| b == b'\n') {
        let Some(end) = line.iter().position(|&b| b == b':' || b == b' ') else {
            continue;
        };
        let Some(at) = names
            .iter()
            .position(|name| name.as_bytes() == &line[..end])
        else {
            continue;
        };
        let rest = line[end + 1..].trim_ascii();
        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        let number = std::str::from_utf8(&rest[..digits])
            .ok()
            .and_then(|digits| digits.parse().ok());
        found[at] = number.map(|number| (number, rest[digits..].trim_ascii()));
    }
    found
}

/// a keyed count with no unit after it.
pub(crate) fn count(entry: Option<(u64, &[u8])>) -> Option<u64> {
    entry.filter(|(_, unit)| unit.is_empty()).map(|(n, _)| n)
}

/// a keyed /proc/meminfo value, whose kB are KiB, in bytes: the kernel shifts pages by
/// `PAGE_SHIFT - 10` to print them.
pub(crate) fn kib(entry: Option<(u64, &[u8])>) -> Option<u64> {
    entry
        .filter(|(_, unit)| *unit == b"kB")
        .and_then(|(kib, _)| kib.checked_mul(1024))
}

/// how often [`LeastAvailable`] reads the machine's available memory: a dip shorter than this
/// can fall between two readings.
const AVAILABLE_EVERY: std::time::Duration = std::time::Duration::from_millis(100);

/// the least `MemAvailable` /proc/meminfo gave while a build ran, read every [`AVAILABLE_EVERY`]
/// on a thread of its own from [`LeastAvailable::start`] to [`LeastAvailable::stop`]. the kernel
/// keeps no low mark of it across the machine, as it keeps `memory.peak` for a cgroup, so a dip
/// between a build's start and its end shows only in readings taken while it runs. the thread
/// ends with the value, joined by `stop` or the drop.
#[derive(Debug)]
pub struct LeastAvailable {
    stop: Option<std::sync::mpsc::Sender<()>>,
    reading: Option<std::thread::JoinHandle<Option<u64>>>,
}

impl LeastAvailable {
    /// starts reading the machine's /proc/meminfo.
    pub fn start() -> Self {
        Self::reading("/proc/meminfo".into(), AVAILABLE_EVERY)
    }

    /// starts reading the meminfo text at `path` every `every`, a test's planted file or the
    /// machine's. a thread that can't start leaves nothing read.
    fn reading(path: std::path::PathBuf, every: std::time::Duration) -> Self {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let read = move || {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| available(&text))
        };
        let reading = std::thread::Builder::new()
            .name("least-available".to_owned())
            .spawn(move || {
                let mut least = read();
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(every)
                {
                    least = lower(least, read());
                }
                // the reading as the build ended, so a build shorter than one interval is read.
                lower(least, read())
            })
            .ok();
        Self {
            stop: Some(stop),
            reading,
        }
    }

    /// the least read, once the thread has taken its last reading; none if nothing could be.
    pub fn stop(mut self) -> Option<u64> {
        self.end()
    }

    fn end(&mut self) -> Option<u64> {
        drop(self.stop.take());
        self.reading.take()?.join().ok().flatten()
    }
}

impl Drop for LeastAvailable {
    fn drop(&mut self) {
        self.end();
    }
}

/// the lower of two readings, either of which may be missing.
fn lower(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// /proc/meminfo's `MemAvailable`, as bytes.
fn available(meminfo: &str) -> Option<u64> {
    let [available] = keyed(meminfo.as_bytes(), ["MemAvailable"]).map(kib);
    available
}

/// /proc/meminfo's available, free and swap lines, as bytes.
fn memory(meminfo: &str) -> Option<MemoryReading> {
    let [available, free, swap_total, swap_free] = keyed(
        meminfo.as_bytes(),
        ["MemAvailable", "MemFree", "SwapTotal", "SwapFree"],
    )
    .map(kib);
    Some(MemoryReading {
        available: available?,
        free: free?,
        swap_total: swap_total?,
        swap_free: swap_free?,
    })
}

/// /proc/vmstat's pages swapped in and out since boot.
fn swapped(vmstat: &str) -> Option<(u64, u64)> {
    let [swapped_in, swapped_out] = keyed(vmstat.as_bytes(), ["pswpin", "pswpout"]).map(count);
    Some((swapped_in?, swapped_out?))
}

/// a pressure file's `some` and `full` totals since boot, in microseconds: each line names its
/// kind first and its `total=` last. the one parser every pressure file goes through.
pub(crate) fn pressure(text: &str) -> Option<Stall> {
    let total = |kind: &str| {
        text.lines()
            .find(|line| line.starts_with(kind))?
            .split(' ')
            .find_map(|field| field.strip_prefix("total="))?
            .parse()
            .ok()
    };
    Some(Stall {
        some_us: total("some ")?,
        full_us: total("full ")?,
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
    let around = ConditionsReading::now();
    let least = LeastAvailable::start();
    let cpu = CpuReading::now()?;
    let peak = PeakMemory::start();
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
    let cpu = CpuReading::now()?.since(cpu)?;
    let least = least.stop();
    let conditions = around
        .zip(ConditionsReading::now())
        .map(|(start, end)| start.until(end, least));
    let measurement = Measurement {
        started_at_unix_ms,
        start_ns,
        wall_time_ns,
        process_tree: children_rusage()?.since(tree),
        job: cpu.job,
        machine: cpu.machine,
        peak_memory_bytes: peak.and_then(PeakMemory::read),
        conditions,
    };
    Ok((measurement, output, counts))
}

/// the CPU time of every child this process has waited for, and their descendants it waited for.
fn children_rusage() -> io::Result<CpuTime> {
    rusage(libc::RUSAGE_CHILDREN)
}

/// `getrusage(who)`'s user and system time.
pub(crate) fn rusage(who: libc::c_int) -> io::Result<CpuTime> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes a complete rusage into the pointer it's given and reads nothing from
    // it; the buffer is zeroed, properly aligned and lives for the call.
    let status = unsafe { libc::getrusage(who, usage.as_mut_ptr()) };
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
/// so a timed job doesn't pay for the writeback of whatever ran before it. it runs as the job step
/// `step`, whose start mark carries what there was to write, read just before the flush.
pub async fn flush_step(step: Text) {
    shikumi_parallel::blocking(move || {
        let _step = crate::cores::Marked::flushing(step, writeback());
        sync();
    })
    .await
}

fn sync() {
    // SAFETY: sync takes no arguments and can't fail.
    unsafe { libc::sync() }
}

/// how many bytes of /proc/meminfo a writeback reading takes. the whole file was 1.7 KB on a
/// Linux 7.3 host, with `Dirty` and `Writeback` its 19th and 20th lines, about 530 bytes in, so a
/// file that outgrows this still has them inside it.
const MEMINFO_BYTES: usize = 4096;

/// what the kernel has yet to write, from one read of /proc/meminfo into a buffer on the stack.
fn writeback() -> crate::cores::Writeback {
    use std::io::Read as _;
    let mut buffer = [0u8; MEMINFO_BYTES];
    let read = std::fs::File::open("/proc/meminfo").and_then(|mut file| {
        let mut len = 0;
        while len < buffer.len() {
            match file.read(&mut buffer[len..]) {
                Ok(0) => break,
                Ok(n) => len += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(len)
    });
    match read {
        Ok(len) => meminfo_writeback(&buffer[..len]),
        Err(e) => unread(&format!("reading /proc/meminfo: {e}")),
    }
}

/// `Dirty` and `Writeback` from /proc/meminfo's text, in bytes.
fn meminfo_writeback(meminfo: &[u8]) -> crate::cores::Writeback {
    let [dirty, writeback] = keyed(meminfo, ["Dirty", "Writeback"]).map(kib);
    match (dirty, writeback) {
        (Some(dirty_bytes), Some(writeback_bytes)) => crate::cores::Writeback::Read {
            dirty_bytes,
            writeback_bytes,
        },
        _ => unread("/proc/meminfo has no Dirty and Writeback lines in kB that parse"),
    }
}

fn unread(why: &str) -> crate::cores::Writeback {
    crate::cores::Writeback::Unread {
        why: Text::new(why).expect("a reason for an unread writeback is never blank"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a pressure file's totals are its `some` and `full` lines' last fields, and a file without
    // both gives none.
    #[test]
    fn a_pressure_file_s_totals_are_its_some_and_full_lines() {
        let text = "some avg10=1.00 avg60=2.00 avg300=3.00 total=123456\n\
                    full avg10=0.50 avg60=1.00 avg300=1.50 total=7890\n";
        assert_eq!(
            pressure(text),
            Some(Stall {
                some_us: 123456,
                full_us: 7890
            })
        );
        assert_eq!(pressure("some avg10=1.00 total=5\n"), None);
    }

    // the conditions read from planted /proc text: memory and swap in bytes from kB, and what
    // swapped and stalled between two readings.
    #[test]
    fn conditions_come_from_proc_s_own_text() {
        let meminfo = "MemTotal: 100 kB\nMemFree: 10 kB\nMemAvailable: 40 kB\nSwapTotal: 8 kB\n\
                       SwapFree: 6 kB\n";
        assert_eq!(
            memory(meminfo),
            Some(MemoryReading {
                available: 40 * 1024,
                free: 10 * 1024,
                swap_total: 8 * 1024,
                swap_free: 6 * 1024,
            })
        );
        assert_eq!(swapped("pgpgin 5\npswpin 7\npswpout 9\n"), Some((7, 9)));
        let reading = |pages: (u64, u64), stall: u64| ConditionsReading {
            memory: MemoryReading::default(),
            swapped: pages,
            memory_stall: Some(Stall {
                some_us: stall,
                full_us: stall / 2,
            }),
            io_stall: None,
        };
        let conditions = reading((7, 9), 100).until(reading((10, 19), 300), Some(5));
        assert_eq!(conditions.memory_available_least_bytes, Some(5));
        assert_eq!(
            (conditions.swapped_in_pages, conditions.swapped_out_pages),
            (3, 10)
        );
        assert_eq!(
            conditions.memory_stall,
            Some(Stall {
                some_us: 200,
                full_us: 100
            })
        );
        assert_eq!(conditions.io_stall, None);
    }

    // the least available memory is read while the build runs, from the file it's given: a dip
    // planted between readings is kept, the reading as it stops is taken, and stopping joins the
    // thread whatever it read.
    #[test]
    fn the_least_available_is_read_while_the_build_runs() {
        let directory = tempfile::tempdir().unwrap();
        let meminfo = directory.path().join("meminfo");
        let plant = |kib: u64| {
            let next = directory.path().join("next");
            std::fs::write(&next, format!("MemTotal: 100 kB\nMemAvailable: {kib} kB\n")).unwrap();
            std::fs::rename(&next, &meminfo).unwrap();
        };
        plant(40);
        let least = LeastAvailable::reading(meminfo.clone(), std::time::Duration::from_millis(5));
        std::thread::sleep(std::time::Duration::from_millis(50));
        plant(3);
        std::thread::sleep(std::time::Duration::from_millis(50));
        plant(30);
        assert_eq!(least.stop(), Some(3 * 1024));
        let ended = LeastAvailable::reading(meminfo, std::time::Duration::from_secs(3600));
        assert_eq!(
            ended.stop(),
            Some(30 * 1024),
            "the reading as it stopped wasn't taken"
        );
        let nothing = LeastAvailable::reading(
            directory.path().join("absent"),
            std::time::Duration::from_millis(5),
        );
        assert_eq!(nothing.stop(), None);
    }

    // a flush's writeback is /proc/meminfo's `Dirty` and `Writeback` in bytes, never
    // `WritebackTmp`, and a file that lacks either, or gives one in another unit, is unread
    // rather than zero.
    #[test]
    fn a_flush_s_writeback_is_meminfo_s_dirty_and_writeback_in_bytes() {
        use crate::cores::Writeback;
        let meminfo = b"MemTotal:       65536 kB\nDirty:              1104 kB\n\
                        Writeback:            12 kB\nWritebackTmp:     999 kB\n";
        assert_eq!(
            meminfo_writeback(meminfo),
            Writeback::Read {
                dirty_bytes: 1104 * 1024,
                writeback_bytes: 12 * 1024,
            }
        );
        for broken in [
            &b"Dirty:  1104 kB\nWritebackTmp:  0 kB\n"[..],
            b"Dirty:  1104 pages\nWriteback:  0 kB\n",
            b"",
        ] {
            assert!(
                matches!(meminfo_writeback(broken), Writeback::Unread { .. }),
                "{}",
                String::from_utf8_lossy(broken)
            );
        }
        // this host's own file reads, whatever it holds.
        if cfg!(target_os = "linux") {
            assert!(matches!(writeback(), Writeback::Read { .. }));
        }
    }

    // under a recorder, a build measured inside its step's cgroup charges the job's cgroup, which
    // has the job's memory.peak and cpu.stat; with no recorder, or one with no job cgroup, it's
    // the process's own.
    #[test]
    fn a_measurement_inside_a_counted_step_reads_the_job_s_cgroup() {
        let own = || "0::/app.slice/job.scope/shikumi-step-7-0-build\n".to_owned();
        let job = measured_cgroups(Some("/app.slice/job.scope".to_owned()), own);
        assert_eq!(
            PeakMemory::file(&job),
            Some(std::path::PathBuf::from(
                "/sys/fs/cgroup/app.slice/job.scope/memory.peak"
            ))
        );
        assert_eq!(measured_cgroups(Some(String::new()), own), own());
        assert_eq!(measured_cgroups(None, own), own());
    }

    // the peak is read from the unified hierarchy's line alone, whatever the v1 controllers say,
    // and a process with no unified cgroup has none.
    #[test]
    fn the_peak_is_the_unified_cgroup_s() {
        let cgroups = "12:memory:/legacy\n0::/user.slice/app.slice/gate.scope\n";
        assert_eq!(
            PeakMemory::file(cgroups),
            Some(std::path::PathBuf::from(
                "/sys/fs/cgroup/user.slice/app.slice/gate.scope/memory.peak"
            ))
        );
        assert_eq!(PeakMemory::file("12:memory:/legacy\n"), None);
    }

    // a build is charged the job's CPU, its own cgroup's and the daemon's. a hog outside both, here
    // this test's own spinning thread and another cgroup's counter growing, moves the machine's
    // figure and leaves the job's where it was; a daemon cgroup inside the job's would count its
    // work twice, so no job's figure is read at all.
    #[test]
    fn a_hog_outside_the_job_moves_the_machine_s_cpu_and_not_the_job_s() {
        let root = tempfile::tempdir().unwrap();
        let stat = |cgroup: &str, user_usec: u64, system_usec: u64| {
            let dir = root.path().join(cgroup);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("cpu.stat"),
                format!(
                    "usage_usec {}\nuser_usec {user_usec}\nsystem_usec {system_usec}\n",
                    user_usec + system_usec
                ),
            )
            .unwrap();
        };
        stat("job.scope", 100, 50);
        stat("system.slice/daemon.slice", 10, 5);
        stat("other.scope", 0, 0);
        let cgroups = "0::/job.scope\n";
        let daemon = std::path::Path::new("/system.slice/daemon.slice");
        let read = || {
            (
                job_cpu(root.path(), cgroups, Some(daemon)),
                machine_cpu().unwrap(),
            )
        };
        let (job_before, machine_before) = read();
        let spun = std::time::Instant::now();
        let mut n = 0u64;
        while spun.elapsed() < std::time::Duration::from_millis(200) {
            n = std::hint::black_box(n.wrapping_add(1));
        }
        stat("other.scope", 200_000, 0);
        let (job_after, machine_after) = read();
        assert_eq!(
            job_before,
            Some(CpuTime {
                user_ns: 110_000,
                system_ns: 55_000
            })
        );
        assert_eq!(
            job_after, job_before,
            "a hog outside the job moved the job's CPU"
        );
        let spent = machine_after.since(machine_before);
        assert!(
            spent.user_ns + spent.system_ns > 0,
            "the hog didn't move the machine's CPU"
        );
        assert_eq!(
            job_cpu(root.path(), "0::/system.slice\n", Some(daemon)),
            None,
            "a daemon cgroup inside the job's would count its work twice"
        );
    }

    // a cgroup's counter that went backwards between two readings, as a daemon slice systemd
    // removed and made again does, has no spend over the window to give: the reading refuses it
    // rather than clamping it to nothing.
    #[test]
    fn a_counter_that_went_backwards_is_refused() {
        let cpu = |ns: u64| CpuTime {
            user_ns: ns,
            system_ns: ns,
        };
        let reading = |job: u64, machine: u64| CpuReading {
            job: Some(cpu(job)),
            machine: cpu(machine),
        };
        let refused = |spent: io::Result<CpuReading>, what: &str| {
            let error = spent.expect_err("a counter that went backwards was clamped");
            assert!(error.to_string().starts_with(what), "{error}");
        };
        refused(reading(5, 20).since(reading(10, 10)), "the job's");
        refused(reading(20, 5).since(reading(10, 10)), "the machine's");
        assert_eq!(
            reading(20, 30).since(reading(10, 10)).unwrap(),
            reading(10, 20)
        );
    }

    // the daemon's cgroup is charged whole, as `charge_daemon` says: on a daemon whose
    // connections each run in a unit of their own under it, another client's connection is in
    // the job's figure too.
    #[test]
    fn the_daemon_s_cgroup_is_charged_with_every_client_s_work_in_it() {
        let root = tempfile::tempdir().unwrap();
        let stat = |cgroup: &str, usage_usec: u64| {
            let dir = root.path().join(cgroup);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("cpu.stat"),
                format!("usage_usec {usage_usec}\nuser_usec {usage_usec}\nsystem_usec 0\n"),
            )
            .unwrap();
        };
        stat("job.scope", 100);
        stat("daemon.slice/nix-daemon@0-1-100_0-1000.service", 10);
        stat("daemon.slice/nix-daemon@0-2-200_0-1001.service", 7);
        stat("daemon.slice", 17);
        let job = job_cpu(
            root.path(),
            "0::/job.scope\n",
            Some(std::path::Path::new("/daemon.slice")),
        );
        assert_eq!(
            job.map(|cpu| cpu.user_ns),
            Some(117_000),
            "the job is charged its own cgroup and the daemon's whole"
        );
    }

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
