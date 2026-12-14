//! `cores record`: runs a command as a child and samples beside it every CPU's and every process's
//! CPU time and I/O, the exact CPU of the cgroup the command runs in, of each step cgroup under it
//! and of each Nix daemon connection's unit, each step cgroup's stall on I/O and swap, and the
//! machine's memory, and keeps the build activities Nix reports and the step marks on the child's
//! stderr, all as one record's lines.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{ChildStderr, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use nixlog::Event;
use shikumi_contract::Text;
use shikumi_trace::monotonic_ns;

use super::*;
use crate::record::CpuTime;

/// how long the sampler waits between two samples.
pub(super) const INTERVAL: Duration = Duration::from_millis(100);

/// the /proc/schedstat version whose per-CPU lines this reads: Linux v7.3's, `SCHEDSTAT_VERSION`
/// in `kernel/sched/stats.c` line 107.
pub(super) const SCHEDSTAT_VERSION: u32 = 17;

/// where cgroup v2 is mounted; a cgroup's path in /proc/<pid>/cgroup is under it.
pub(super) const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// the slice systemd starts a socket-activated Nix daemon's per-connection units in, as its
/// cgroup path, escaped as systemd names it. a connection's builders run in a child cgroup of its
/// unit, so the unit's cpu.stat counts them too.
pub(super) const DAEMON_SLICE: &str = "/system.slice/system-nix\\x2ddaemon.slice";

/// where a record reads the machine: its machine-wide /proc files (stat, vmstat, meminfo,
/// pressure/io, pressure/cpu, pressure/memory, schedstat and sys/kernel/task_delayacct), the
/// memory filesystem the memory root is on, the cgroup v2 mount, and the job's cgroup in it.
/// [`Host::machine`] is the one the product reads; a test plants its own. a process's /proc entry
/// is always read where the process is, since the recorded command and its children are real.
#[derive(Debug, Clone)]
pub struct Host {
    proc: std::path::PathBuf,
    /// where each process is listed and read: `/proc`, which a planted host's machine-wide files
    /// stand apart from, since its tests record real commands.
    processes: String,
    /// where each block device's directory is: `/sys/block`.
    block: std::path::PathBuf,
    memory_filesystem: std::path::PathBuf,
    cgroup: String,
    job: JobAt,
    /// where a test's sampler writes how many samples it has taken, after each, so a recorded
    /// command orders itself by them.
    #[cfg(test)]
    sampled: Option<std::path::PathBuf>,
}

/// which cgroup a record takes for the job's.
#[derive(Debug, Clone)]
enum JobAt {
    /// the one the recorder runs in, as its /proc entry names it.
    Own,
    /// the one at this path under the host's cgroup mount.
    #[cfg(test)]
    Path(String),
    /// none: the record says the job's total wasn't read.
    #[cfg(test)]
    Absent,
}

/// the machine's processes, as procfs lists them.
const PROCESSES: &str = "/proc";

impl Host {
    /// this machine's /proc and cgroup v2 mount, the job the recorder's own cgroup.
    pub fn machine() -> Self {
        Self {
            proc: "/proc".into(),
            processes: PROCESSES.to_owned(),
            block: "/sys/block".into(),
            memory_filesystem: shikumi_state::memory::MOUNT.into(),
            cgroup: CGROUP_ROOT.to_owned(),
            job: JobAt::Own,
            #[cfg(test)]
            sampled: None,
        }
    }

    /// a planted /proc tree at `proc`, its memory filesystem the one `proc` is on, a planted
    /// cgroup mount at `cgroup`, and the job's cgroup at `job` under it, or none.
    #[cfg(test)]
    fn planted(proc: &Path, cgroup: &Path, job: Option<&str>) -> Self {
        Self {
            proc: proc.to_owned(),
            processes: PROCESSES.to_owned(),
            block: proc.with_file_name("block"),
            memory_filesystem: proc.to_owned(),
            cgroup: cgroup.to_string_lossy().into_owned(),
            job: job.map_or(JobAt::Absent, |job| JobAt::Path(job.to_owned())),
            sampled: None,
        }
    }

    fn file(&self, name: &str) -> std::path::PathBuf {
        self.proc.join(name)
    }

    /// where the sampler says how many samples it has taken: a test's file, and nowhere on a
    /// machine.
    #[cfg(test)]
    fn sampled(&self) -> Option<&Path> {
        self.sampled.as_deref()
    }

    #[cfg(not(test))]
    fn sampled(&self) -> Option<&Path> {
        None
    }
}

/// what a run of [`record`] measured of itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recorded {
    pub exit: Exit,
    pub recorder_cpu: CpuTime,
    /// from the command's start to the end line, in nanoseconds.
    pub wall_ns: u64,
}

/// runs `command` with its stdin and stdout passed through and its stderr read here, and writes
/// its record to `out`. every line on its stderr that isn't a Nix build activity or a step mark
/// goes on to this process's stderr.
pub fn record(out: &Path, command: &[String]) -> Result<Recorded, String> {
    record_on(out, command, &Host::machine())
}

/// [`record`], reading the machine at `host`.
fn record_on(out: &Path, command: &[String], host: &Host) -> Result<Recorded, String> {
    let (program, args) = command
        .split_first()
        .ok_or("a record needs a command to run")?;
    let ticks_per_second =
        crate::measure::ticks_per_second().map_err(|e| format!("reading the clock tick: {e}"))?;
    let cpus = cpu_count(host).map_err(|e| format!("reading /proc/stat: {e}"))?;
    let run_time = run_time_source(host);
    if let RunTimeSource::Unavailable { why } = &run_time {
        super::step::say(format_args!(
            "cores record: no per-CPU run time, so a reading takes /proc/stat's tick-sampled busy \
             instead: {why}"
        ));
    }
    let schedstat = matches!(run_time, RunTimeSource::Schedstat { .. });
    let file = File::create(out).map_err(|e| format!("creating {}: {e}", out.display()))?;
    let writer = Mutex::new(BufWriter::new(file));
    // the command starts in the recorder's cgroup, so that's the job's, read before the command
    // starts, and the cgroup its steps are told to make theirs in.
    let job_cgroup = job_cgroup_source(std::process::id(), host);
    if let JobCgroupSource::Unavailable { why } = &job_cgroup {
        super::step::say(format_args!(
            "cores record: no exact total for the job: {why}"
        ));
    }
    let job_var = match &job_cgroup {
        JobCgroupSource::CpuStat { path } => path.as_str(),
        JobCgroupSource::Unavailable { .. } => "",
    };
    let daemon = daemon_source(host);
    if let DaemonSource::Unavailable { why } = &daemon {
        super::step::say(format_args!(
            "cores record: the Nix daemon's connections aren't recorded: {why}"
        ));
    }
    let cgroups = Cgroups {
        job: match &job_cgroup {
            JobCgroupSource::CpuStat { path } => Some(path.as_str().to_owned()),
            JobCgroupSource::Unavailable { .. } => None,
        },
        daemon: matches!(daemon, DaemonSource::Units { .. }),
    };
    // the first sample is taken before the command starts, so every step the command marks,
    // from its first line on, has a sample before it to be read against, however late the
    // sampler's thread would have started beside it.
    let mut sampler =
        Sampler::new(schedstat, cgroups, host).map_err(|e| format!("starting the sampler: {e}"))?;
    let first = sampler
        .line(monotonic_ns(), false)
        .map_err(|e| format!("taking the first sample: {e}"))?;
    let before = own_cpu().map_err(|e| format!("reading the recorder's CPU: {e}"))?;
    let started_at_ns = monotonic_ns();
    let mut child = Command::new(program)
        .args(args)
        .env(JOB_CGROUP_VAR, job_var)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting {program}: {e}"))?;
    let child_pid = child.id();
    let stderr = child.stderr.take().expect("the child's stderr was piped");
    let header = write_line(
        &writer,
        &Line::Header(Header {
            schema_version: CoresVersion,
            command: command.to_vec(),
            child_pid,
            recorder_pid: std::process::id(),
            uid: own_uid(),
            cpus,
            ticks_per_second,
            started_at_ns,
            run_time,
            job_cgroup,
            daemon,
            delay_accounting: delay_accounting(host),
        }),
    );
    let first = write_bytes(&writer, &first);
    let (stop, stopped) = mpsc::channel::<()>();
    let writing = &writer;
    // the command is waited for whatever went wrong here, so a failed record never leaves it
    // running unwatched; the first failure is reported once it has exited.
    let (sampled, relayed, exited) = shikumi_parallel::thread::beside(|scope| {
        let sampler = scope
            .start("sampler", move || {
                sample_until(writing, &stopped, sampler, host.sampled())
            })
            .expect("the sampler gets a thread");
        let relay = scope
            .start("relay", move || relay(writing, stderr))
            .expect("the relay gets a thread");
        let exited = wait_exited(child_pid);
        drop(stop);
        (joined(sampler), joined(relay), exited)
    });
    let status = child
        .wait()
        .map_err(|e| format!("waiting for {program}: {e}"))?;
    header.map_err(|e| format!("writing {}: {e}", out.display()))?;
    first.map_err(|e| format!("writing {}: {e}", out.display()))?;
    sampled.map_err(|e| format!("sampling into {}: {e}", out.display()))?;
    relayed.map_err(|e| format!("reading {program}'s stderr: {e}"))?;
    exited.map_err(|e| format!("waiting for {program} to exit: {e}"))?;
    let recorder_cpu = own_cpu()
        .map_err(|e| format!("reading the recorder's CPU: {e}"))?
        .since(before);
    let end = End {
        at_ns: monotonic_ns(),
        exit: Exit::from(status),
        recorder_cpu,
    };
    write_line(&writer, &Line::End(end)).map_err(|e| format!("writing {}: {e}", out.display()))?;
    writer
        .into_inner()
        .map_err(|_| "the record's writer was poisoned".to_owned())?
        .into_inner()
        .map_err(|e| format!("writing {}: {}", out.display(), e.error()))?;
    Ok(Recorded {
        exit: end.exit,
        recorder_cpu,
        wall_ns: end.at_ns - started_at_ns,
    })
}

fn joined<T>(handle: std::thread::ScopedJoinHandle<'_, io::Result<T>>) -> io::Result<T> {
    handle
        .join()
        .map_err(|_| io::Error::other("a recorder thread panicked"))?
}

fn write_line(writer: &Mutex<BufWriter<File>>, line: &Line) -> io::Result<()> {
    let mut text = serde_json::to_vec(line)?;
    text.push(b'\n');
    write_bytes(writer, &text)
}

fn write_bytes(writer: &Mutex<BufWriter<File>>, text: &[u8]) -> io::Result<()> {
    writer
        .lock()
        .map_err(|_| io::Error::other("the record's writer was poisoned"))?
        .write_all(text)
}

/// samples with `sampler`, which took the record's first sample before the command started,
/// every [`INTERVAL`] from then until `stop` is dropped, then once more: the command has exited
/// by then but isn't reaped yet, so the last sample still reads what it used.
fn sample_until(
    writer: &Mutex<BufWriter<File>>,
    stop: &mpsc::Receiver<()>,
    mut sampler: Sampler,
    sampled: Option<&Path>,
) -> io::Result<()> {
    let interval = u64::try_from(INTERVAL.as_nanos()).expect("the interval fits a u64");
    let mut next = monotonic_ns();
    let mut stopping = false;
    let mut taken = 0u64;
    loop {
        next = (next + interval).max(monotonic_ns());
        let wait = Duration::from_nanos(next.saturating_sub(monotonic_ns()));
        match stop.recv_timeout(wait) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => stopping = true,
        }
        let text = sampler.line(monotonic_ns(), stopping)?;
        write_bytes(writer, &text)?;
        taken += 1;
        if let Some(at) = sampled {
            // written beside and renamed over, so a reader never sees a count half written.
            let beside = at.with_extension("next");
            std::fs::write(&beside, taken.to_string())?;
            std::fs::rename(&beside, at)?;
        }
        if stopping {
            return Ok(());
        }
    }
}

impl Sampler {
    /// takes a sample at `at_ns`, the last where `last` says so, and gives it as a record line.
    fn line(&mut self, at_ns: u64, last: bool) -> io::Result<Vec<u8>> {
        self.take(at_ns, last)?;
        let line = Line::Sample(std::mem::take(&mut self.sample));
        let mut text = Vec::new();
        serde_json::to_writer(&mut text, &line)?;
        text.push(b'\n');
        // the sample's buffers go back to the sampler, so the next sample reuses them.
        let Line::Sample(sample) = line else {
            unreachable!("the line was built as a sample")
        };
        self.sample = sample;
        Ok(text)
    }
}

/// the cgroups a record reads: the job's, by its path under the cgroup v2 mount, and whether the
/// daemon's connection units are read.
#[derive(Debug, Clone)]
struct Cgroups {
    job: Option<String>,
    daemon: bool,
}

/// what a sample reads, and what it last listed of each live process, daemon unit and step
/// cgroup, which it lists again only when that changed. the buffers live across samples, so a
/// sample allocates only as the machine gains processes or cgroups it hasn't held before.
struct Sampler {
    dir: RawDir,
    /// the host's processes' directory, which `dir` lists and each process is read under.
    proc: String,
    /// whether each sample reads /proc/schedstat, which the recorder found readable at its start.
    schedstat: bool,
    cgroups: Cgroups,
    /// the job's cgroup's cpu.stat, as a full path.
    job_stat: Option<String>,
    /// the job's cgroup, as a full path, whose step cgroups each sample lists.
    job_dir: Option<std::ffi::CString>,
    /// the daemon's slice, as a full path, opened again for each sample: systemd may remove it
    /// once its last connection closes and make it again for the next.
    daemon_slice: Option<std::ffi::CString>,
    /// the machine-wide /proc files each sample reads, at the record's host.
    stat: std::path::PathBuf,
    vmstat: std::path::PathBuf,
    io_pressure: std::path::PathBuf,
    cpu_pressure: std::path::PathBuf,
    meminfo: std::path::PathBuf,
    memory_pressure: std::path::PathBuf,
    memory_filesystem: std::path::PathBuf,
    schedstat_file: std::path::PathBuf,
    /// the host's /sys/block, each of whose devices a sample reads the writes of.
    block: std::path::PathBuf,
    path: String,
    buffer: Vec<u8>,
    known: HashMap<u32, Known>,
    units: HashMap<String, KnownCgroup<u64>>,
    steps: HashMap<String, KnownCgroup<StepRead>>,
    generation: u64,
    sample: Sample,
}

struct Known {
    process: Process,
    generation: u64,
}

/// a child cgroup as it was last listed: what was read of it, and the sample that last saw it.
struct KnownCgroup<R> {
    read: R,
    generation: u64,
}

/// what a sample reads of a step's cgroup: its CPU, its tasks' stall on storage I/O, and its
/// swap and page-cache counts. a step is listed again when any of them changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StepRead {
    usage_usec: u64,
    io_pressure: Option<crate::record::Stall>,
    memory: Option<CgroupMemory>,
}

impl Sampler {
    fn new(schedstat: bool, cgroups: Cgroups, host: &Host) -> io::Result<Self> {
        let root = &host.cgroup;
        let daemon_slice = cgroups
            .daemon
            .then(|| std::ffi::CString::new(format!("{root}{DAEMON_SLICE}")))
            .transpose()
            .map_err(io::Error::other)?;
        let job_dir = cgroups
            .job
            .as_ref()
            .map(|job| std::ffi::CString::new(format!("{root}{job}")))
            .transpose()
            .map_err(io::Error::other)?;
        let proc = host.processes.clone();
        Ok(Self {
            dir: RawDir::open(&std::ffi::CString::new(proc.as_str()).map_err(io::Error::other)?)?,
            proc,
            schedstat,
            job_stat: cgroups
                .job
                .as_ref()
                .map(|job| format!("{root}{job}/cpu.stat")),
            job_dir,
            cgroups,
            daemon_slice,
            stat: host.file("stat"),
            vmstat: host.file("vmstat"),
            io_pressure: host.file("pressure/io"),
            cpu_pressure: host.file("pressure/cpu"),
            meminfo: host.file("meminfo"),
            memory_pressure: host.file("pressure/memory"),
            memory_filesystem: host.memory_filesystem.clone(),
            schedstat_file: host.file("schedstat"),
            block: host.block.clone(),
            path: String::with_capacity(128),
            buffer: Vec::with_capacity(4096),
            known: HashMap::new(),
            units: HashMap::new(),
            steps: HashMap::new(),
            generation: 0,
            sample: Sample::default(),
        })
    }

    /// takes one sample. the job's cgroup is read before its step cgroups and the processes, and
    /// after them in the `last` sample, so its total spans every read inside it and a row inside
    /// it isn't pushed past it by the order of reads.
    fn take(&mut self, at_ns: u64, last: bool) -> io::Result<()> {
        let Self {
            dir,
            proc,
            schedstat,
            cgroups,
            job_stat,
            job_dir,
            daemon_slice,
            stat,
            vmstat,
            io_pressure,
            cpu_pressure,
            meminfo,
            memory_pressure,
            memory_filesystem,
            schedstat_file,
            block,
            path,
            buffer,
            known,
            units,
            steps,
            generation,
            sample,
        } = self;
        *generation += 1;
        let generation = *generation;
        sample.at_ns = at_ns;
        sample.cpus.clear();
        sample.cgroup_usec = None;
        sample.processes.clear();
        sample.gone.clear();
        sample.units.clear();
        sample.units_gone.clear();
        sample.steps.clear();
        sample.steps_gone.clear();
        if !last {
            sample.cgroup_usec = read_usage(job_stat.as_deref(), buffer)?;
        }
        if let Some(job) = job_dir {
            let wanted = |name: &str| name.starts_with(STEP_DIR_PREFIX);
            read_children(
                job,
                wanted,
                read_step,
                (path, buffer),
                steps,
                generation,
                |seen| match seen {
                    Seen::Changed(name, read) => sample.steps.push(StepUsage {
                        dir: name,
                        usage_usec: read.usage_usec,
                        io_pressure: read.io_pressure,
                        memory: read.memory,
                    }),
                    Seen::Gone(name) => sample.steps_gone.push(name),
                },
            )?;
        }
        // a unit is read before the processes, so the client that opened it is in this sample.
        if let Some(slice) = daemon_slice {
            let wanted = |name: &str| name.starts_with(UNIT_PREFIX) && name.ends_with(UNIT_SUFFIX);
            read_children(
                slice,
                wanted,
                read_cpu,
                (path, buffer),
                units,
                generation,
                |seen| match seen {
                    Seen::Changed(unit, usage_usec) => {
                        sample.units.push(UnitUsage { unit, usage_usec });
                    }
                    Seen::Gone(unit) => sample.units_gone.push(unit),
                },
            )?;
        }
        buffer.clear();
        File::open(&*stat)?.read_to_end(buffer)?;
        per_cpu(buffer, &mut sample.cpus);
        buffer.clear();
        File::open(&*vmstat)?.read_to_end(buffer)?;
        // the counters only grow, and the kernel never drops one, so each sample writes over the
        // last one's entries in place rather than allocating a map's nodes again.
        compacting(buffer, sample.compaction.get_or_insert_default());
        let [pages_in, pages_out] =
            crate::measure::keyed(buffer, ["pswpin", "pswpout"]).map(crate::measure::count);
        sample.swap = pages_in
            .zip(pages_out)
            .map(|(pages_in, pages_out)| Swapped {
                pages_in,
                pages_out,
            });
        devices_written(block, buffer, &mut sample.devices);
        sample.io_pressure = read_pressure(io_pressure, buffer);
        sample.cpu_pressure = read_pressure(cpu_pressure, buffer);
        buffer.clear();
        File::open(&*meminfo)?.read_to_end(buffer)?;
        let [available, shmem, anon, dirty, writeback, cached] = crate::measure::keyed(
            buffer,
            [
                "MemAvailable",
                "Shmem",
                "AnonPages",
                "Dirty",
                "Writeback",
                "Cached",
            ],
        )
        .map(crate::measure::kib);
        let pressure = read_pressure(memory_pressure, buffer);
        sample.memory = available
            .zip(shmem)
            .zip(anon)
            .map(|((available, shmem), anon)| {
                Box::new(MachineMemory {
                    available,
                    shmem,
                    anon,
                    filesystem_used: shikumi_state::memory::space_at(memory_filesystem)
                        .map(|space| space.size.saturating_sub(space.free)),
                    pressure,
                    dirty,
                    writeback,
                    cached,
                })
            });
        if *schedstat {
            buffer.clear();
            File::open(&*schedstat_file)?.read_to_end(buffer)?;
            run_times(buffer, |cpu, ns| {
                if let Ok(at) = sample.cpus.binary_search_by_key(&cpu, |busy| busy.cpu) {
                    sample.cpus[at].run_ns = Some(ns);
                }
            });
        }
        let reads_cgroups = cgroups.job.is_some() || cgroups.daemon;
        dir.names(|name| {
            let Some(pid) = pid_name(name) else {
                return;
            };
            // a process that exits between the listing and its read is simply not in this sample.
            let Some(mut process) = read_process((proc, pid), path, buffer) else {
                return;
            };
            let was = known.get(&pid).map(|known| known.process);
            let reused = was.filter(|was| was.start_ticks != process.start_ticks);
            if let Some(was) = was.filter(|_| reused.is_none()) {
                process.cgroup = was.cgroup;
            }
            let listed = was.is_none_or(|was| was != process);
            if listed && reads_cgroups {
                match read_placement(pid, cgroups, path, buffer) {
                    Some(placement) => process.cgroup = placement,
                    // it exited between its two reads: an unchanged process stays as it was
                    // listed, and a new one waits for the next sample.
                    None => {
                        if let Some(reused) = reused {
                            sample.gone.push(reused.key());
                            known.remove(&pid);
                        } else if let Some(known) = known.get_mut(&pid) {
                            known.generation = generation;
                        }
                        return;
                    }
                }
            }
            if let Some(reused) = reused {
                sample.gone.push(reused.key());
            }
            if listed {
                sample.processes.push(process);
            }
            known.insert(
                pid,
                Known {
                    process,
                    generation,
                },
            );
        });
        known.retain(|_, known| {
            let live = known.generation == generation;
            if !live {
                sample.gone.push(known.process.key());
            }
            live
        });
        if last {
            sample.cgroup_usec = read_usage(job_stat.as_deref(), buffer)?;
        }
        Ok(())
    }
}

/// each device under `block`'s sectors written, the seventh field of its `stat`
/// (Documentation/block/stat.rst at linux-7.3), written over `into`'s entries in place, a device
/// added once it's first seen; none where `block` can't be listed, and a device whose stat can't
/// be read is left as it was.
fn devices_written(block: &Path, buffer: &mut Vec<u8>, into: &mut Option<Vec<DeviceWrites>>) {
    let Ok(entries) = std::fs::read_dir(block) else {
        *into = None;
        return;
    };
    let into = into.get_or_insert_default();
    for entry in entries.flatten() {
        buffer.clear();
        let read = File::open(entry.path().join("stat")).and_then(|mut f| f.read_to_end(buffer));
        let written = read.ok().and_then(|_| {
            std::str::from_utf8(buffer)
                .ok()?
                .split_ascii_whitespace()
                .nth(6)?
                .parse::<u64>()
                .ok()
        });
        let Some(written) = written else { continue };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        match into.iter_mut().find(|device| device.name.as_str() == name) {
            Some(device) => device.sectors = written,
            None => {
                if let Ok(name) = Text::new(name) {
                    into.push(DeviceWrites {
                        name,
                        sectors: written,
                    });
                }
            }
        }
    }
}

/// the compaction counters /proc/vmstat's text lists, each a name and a count on a line of its own.
fn compacting(vmstat: &[u8], into: &mut std::collections::BTreeMap<Compaction, u64>) {
    for line in vmstat.split(|b| *b == b'\n') {
        let mut fields = line.split(|b| *b == b' ');
        let (Some(name), Some(count)) = (fields.next(), fields.next()) else {
            continue;
        };
        let Some(counter) = Compaction::ALL
            .iter()
            .find(|counter| counter.as_str().as_bytes() == name)
        else {
            continue;
        };
        if let Some(count) = number(count) {
            into.insert(*counter, count);
        }
    }
}

/// the `usage_usec` of the cgroup whose cpu.stat is at `stat`, if the record reads one. the
/// recorder runs in the job's cgroup, so the cgroup lives as long as the record does, and a read
/// that fails is the record's failure.
fn read_usage(stat: Option<&str>, buffer: &mut Vec<u8>) -> io::Result<Option<u64>> {
    let Some(stat) = stat else {
        return Ok(None);
    };
    buffer.clear();
    File::open(stat)
        .and_then(|mut file| file.read_to_end(buffer))
        .map_err(|e| io::Error::new(e.kind(), format!("reading {stat}: {e}")))?;
    usage_usec(buffer)
        .map(Some)
        .ok_or_else(|| io::Error::other(format!("{stat} has no usage_usec line")))
}

/// what [`read_children`] found of one child cgroup.
enum Seen<R> {
    /// new, or what's read of it changed since it was last listed.
    Changed(Text, R),
    /// listed before, and gone now.
    Gone(Text),
}

/// the contents of the file `name` in the cgroup whose directory `path` holds, into `buffer`,
/// with `path` as it was after; false if it can't be read.
/// the stall a pressure file at `path` gives, read through `buffer`: none where it can't be read
/// or parsed, as a kernel built without pressure stall information has no file.
fn read_pressure(path: &std::path::Path, buffer: &mut Vec<u8>) -> Option<crate::record::Stall> {
    buffer.clear();
    File::open(path)
        .and_then(|mut file| file.read_to_end(buffer))
        .ok()?;
    crate::measure::pressure(std::str::from_utf8(buffer).ok()?)
}

fn read_in(path: &mut String, name: &str, buffer: &mut Vec<u8>) -> bool {
    let at = path.len();
    path.push('/');
    path.push_str(name);
    buffer.clear();
    let read = File::open(path.as_str())
        .and_then(|mut file| file.read_to_end(buffer))
        .is_ok();
    path.truncate(at);
    read
}

/// a cgroup's `usage_usec`, or none if its cpu.stat can't be read, as a removed cgroup's can't.
fn read_cpu(path: &mut String, buffer: &mut Vec<u8>) -> Option<u64> {
    read_in(path, "cpu.stat", buffer)
        .then(|| usage_usec(buffer))
        .flatten()
}

/// a step cgroup's CPU, its stall on I/O and its memory.stat counts, or none if its cpu.stat
/// can't be read. a cgroup with no io.pressure, as a kernel without pressure stall information
/// gives, has none, and a memory.stat key the kernel doesn't keep is none on its own.
fn read_step(path: &mut String, buffer: &mut Vec<u8>) -> Option<StepRead> {
    let usage_usec = read_cpu(path, buffer)?;
    let io_pressure = read_in(path, "io.pressure", buffer)
        .then(|| crate::measure::pressure(std::str::from_utf8(buffer).ok()?))
        .flatten();
    let memory = read_in(path, "memory.stat", buffer).then(|| {
        let [
            pswpin,
            pswpout,
            file_dirty,
            file_writeback,
            workingset_refault_anon,
        ] = crate::measure::keyed(
            buffer,
            [
                "pswpin",
                "pswpout",
                "file_dirty",
                "file_writeback",
                "workingset_refault_anon",
            ],
        )
        .map(crate::measure::count);
        CgroupMemory {
            pswpin,
            pswpout,
            file_dirty,
            file_writeback,
            workingset_refault_anon,
        }
    });
    Some(StepRead {
        usage_usec,
        io_pressure,
        memory,
    })
}

/// lists every child cgroup of `parent` whose name is `wanted` and that's new or of which `read`
/// gives something other than it last listed, and each one listed before that's gone.
fn read_children<R: Copy + PartialEq>(
    parent: &std::ffi::CStr,
    wanted: impl Fn(&str) -> bool,
    read: impl Fn(&mut String, &mut Vec<u8>) -> Option<R>,
    (path, buffer): (&mut String, &mut Vec<u8>),
    known: &mut HashMap<String, KnownCgroup<R>>,
    generation: u64,
    mut seen: impl FnMut(Seen<R>),
) -> io::Result<()> {
    let parent_text = parent.to_str().map_err(io::Error::other)?;
    match RawDir::open(parent) {
        Ok(mut dir) => dir.names(|name| {
            let Ok(name) = std::str::from_utf8(name) else {
                return;
            };
            if !wanted(name) {
                return;
            }
            path.clear();
            write!(path, "{parent_text}/{name}").expect("writing to a String can't fail");
            // a cgroup removed between the listing and its read is gone from this sample.
            let Some(now) = read(path, buffer) else {
                return;
            };
            let changed = match known.get_mut(name) {
                Some(known) => {
                    known.generation = generation;
                    std::mem::replace(&mut known.read, now) != now
                }
                None => {
                    known.insert(
                        name.to_owned(),
                        KnownCgroup {
                            read: now,
                            generation,
                        },
                    );
                    true
                }
            };
            if changed && let Ok(name) = Text::new(name) {
                seen(Seen::Changed(name, now));
            }
        }),
        // the daemon's slice is gone while no connection is open, and every unit with it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("listing {parent_text}: {e}"),
            ));
        }
    }
    known.retain(|name, known| {
        let live = known.generation == generation;
        if !live && let Ok(name) = Text::new(name.as_str()) {
            seen(Seen::Gone(name));
        }
        live
    });
    Ok(())
}

/// where process `pid` is among `cgroups`, from its /proc/<pid>/cgroup, or none if that can't be
/// read. a process outside cgroup v2 is in neither of the record's cgroups.
fn read_placement(
    pid: u32,
    cgroups: &Cgroups,
    path: &mut String,
    buffer: &mut Vec<u8>,
) -> Option<Placement> {
    path.clear();
    write!(path, "/proc/{pid}/cgroup").expect("writing to a String can't fail");
    buffer.clear();
    File::open(path.as_str()).ok()?.read_to_end(buffer).ok()?;
    Some(cgroup_path(buffer).map_or(Placement::Elsewhere, |at| {
        placement(at, cgroups.job.as_deref(), cgroups.daemon)
    }))
}

/// the cgroup v2 path a /proc/<pid>/cgroup body gives: its `0::` line's, which cgroups(7) says
/// the unified hierarchy's line is. a body without one is a process outside cgroup v2.
pub(super) fn cgroup_path(body: &[u8]) -> Option<&str> {
    body.split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"0::"))
        .and_then(|path| std::str::from_utf8(path).ok())
        .filter(|path| path.starts_with('/'))
}

/// the `usage_usec` a cgroup's cpu.stat body gives: the CPU every task in the cgroup and its
/// descendants has used, in microseconds, which cgroup v2 keeps whether or not the cpu
/// controller is enabled there.
pub(super) fn usage_usec(body: &[u8]) -> Option<u64> {
    body.split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"usage_usec "))
        .and_then(|value| number(value.trim_ascii()))
}

/// where a process whose cgroup is `path` is, given the job's cgroup and whether the daemon's
/// units are read.
fn placement(path: &str, job: Option<&str>, daemon: bool) -> Placement {
    if let Some(job) = job
        && within(path, job)
    {
        let child = path[job.len()..].trim_start_matches('/');
        if child.starts_with(STEP_DIR_PREFIX) {
            Placement::JobStep
        } else {
            Placement::Job
        }
    } else if daemon && within(path, DAEMON_SLICE) {
        Placement::Daemon
    } else {
        Placement::Elsewhere
    }
}

/// whether `path` is the cgroup `cgroup` or one under it.
fn within(path: &str, cgroup: &str) -> bool {
    path.strip_prefix(cgroup)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// where the record's exact total for the job comes from: the cgroup v2 process `pid` runs in, if
/// its cpu.stat reads, or why not. the root cgroup counts the whole machine, so it's no job's own.
fn job_cgroup_source(pid: u32, host: &Host) -> JobCgroupSource {
    let unavailable = |why: String| JobCgroupSource::Unavailable {
        why: Text::new(why).expect("a reason is never blank"),
    };
    let found: String;
    let path = match &host.job {
        #[cfg(test)]
        JobAt::Path(job) => job.as_str(),
        #[cfg(test)]
        JobAt::Absent => return unavailable("the planted host has no job cgroup".to_owned()),
        JobAt::Own => {
            let file = format!("/proc/{pid}/cgroup");
            let body = match std::fs::read(&file) {
                Ok(body) => body,
                Err(e) => return unavailable(format!("{file} can't be read: {e}")),
            };
            let Some(path) = cgroup_path(&body) else {
                return unavailable(format!("{file} has no cgroup v2 line"));
            };
            found = path.to_owned();
            found.as_str()
        }
    };
    if path == "/" {
        return unavailable(
            "the command runs in the root cgroup, which every process on the machine shares"
                .to_owned(),
        );
    }
    let stat = format!("{}{path}/cpu.stat", host.cgroup);
    match std::fs::read(&stat) {
        Ok(text) if usage_usec(&text).is_some() => JobCgroupSource::CpuStat {
            path: Text::new(path).expect("a cgroup path starts with a slash"),
        },
        Ok(_) => unavailable(format!("{stat} has no usage_usec line")),
        Err(e) => unavailable(format!("{stat} can't be read: {e}")),
    }
}

/// whether the kernel keeps each task's delays, /proc/sys/kernel/task_delayacct's `1` or `0`
/// (Documentation/accounting/delay-accounting.rst at Linux v7.3), or none where the file can't
/// be read or says neither. it's the user's setting, read and never changed.
fn delay_accounting(host: &Host) -> Option<bool> {
    match std::fs::read(host.file("sys/kernel/task_delayacct"))
        .ok()?
        .trim_ascii()
    {
        b"1" => Some(true),
        b"0" => Some(false),
        _ => None,
    }
}

/// where the record's daemon connections come from: the daemon's slice, if it's there.
fn daemon_source(host: &Host) -> DaemonSource {
    let slice = format!("{}{DAEMON_SLICE}", host.cgroup);
    match std::fs::metadata(&slice) {
        Ok(meta) if meta.is_dir() => DaemonSource::Units {
            slice: Text::new(DAEMON_SLICE).expect("the slice's path isn't blank"),
        },
        Ok(_) => DaemonSource::Unavailable {
            why: Text::new(format!("{slice} isn't a directory")).expect("a reason is never blank"),
        },
        Err(e) => DaemonSource::Unavailable {
            why: Text::new(format!(
                "{slice} can't be read: {e}; a daemon that isn't socket-activated, or has no \
                 connection open as the record starts, has none"
            ))
            .expect("a reason is never blank"),
        },
    }
}

/// what begins and ends a daemon connection unit's name.
const UNIT_PREFIX: &str = "nix-daemon@";
const UNIT_SUFFIX: &str = ".service";

/// the client pid a daemon connection unit's name carries. a socket-activated daemon's unit is
/// `nix-daemon@<n>-<n>-<pid>_<n>-<uid>.service`, its third dash-separated field before the `_`
/// the connecting client's pid, as Lix 2.95.4's socket-activated daemon was seen to name them
/// under systemd, where `ps -p` of that field was the live client. a name of another shape is
/// refused by name rather than read for a pid it may not hold.
pub(super) fn unit_client_pid(unit: &str) -> Result<u32, String> {
    let refused =
        || format!("{unit} isn't named {UNIT_PREFIX}<n>-<n>-<client pid>_<n>-<uid>{UNIT_SUFFIX}");
    let instance = unit
        .strip_prefix(UNIT_PREFIX)
        .and_then(|rest| rest.strip_suffix(UNIT_SUFFIX))
        .ok_or_else(refused)?;
    let (head, _) = instance.split_once('_').ok_or_else(refused)?;
    let mut fields = head.split('-');
    let (Some(_), Some(_), Some(pid), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(refused());
    };
    number(pid.as_bytes())
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or_else(refused)
}

/// a directory listed with `getdents64` into a buffer it keeps, through rustix's `RawDir`, so a
/// listing allocates nothing: `/proc`, held open across samples and read again from its start
/// for each one, and the cgroups a sample lists. std's `read_dir`, and rustix's own `Dir`, make
/// every entry's name a `CString`, which a sample of thousands of processes ten times a second
/// can't afford.
struct RawDir {
    fd: rustix::fd::OwnedFd,
    /// only its spare capacity is used, as `getdents64` fills it.
    buffer: Vec<u8>,
}

impl RawDir {
    fn open(path: &std::ffi::CStr) -> io::Result<Self> {
        use rustix::fs::{Mode, OFlags};
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        Ok(Self {
            fd,
            buffer: Vec::with_capacity(64 * 1024),
        })
    }

    /// calls `each` with the name of every entry the directory lists now.
    fn names(&mut self, mut each: impl FnMut(&[u8])) {
        // a failed rewind or read ends the listing early, and the sample has fewer entries,
        // which a remainder line then holds.
        if rustix::fs::seek(&self.fd, rustix::fs::SeekFrom::Start(0)).is_err() {
            return;
        }
        let mut entries = rustix::fs::RawDir::new(&self.fd, self.buffer.spare_capacity_mut());
        while let Some(Ok(entry)) = entries.next() {
            each(entry.file_name().to_bytes());
        }
    }
}

/// the pid a `/proc` entry's name spells, if it's all digits.
fn pid_name(name: &[u8]) -> Option<u32> {
    number(name).and_then(|pid| u32::try_from(pid).ok())
}

fn read_process(
    (proc, pid): (&str, u32),
    path: &mut String,
    buffer: &mut Vec<u8>,
) -> Option<Process> {
    path.clear();
    write!(path, "{proc}/{pid}").expect("writing to a String can't fail");
    let uid = std::fs::metadata(path.as_str()).ok()?.uid();
    let at = path.len();
    path.push_str("/stat");
    buffer.clear();
    File::open(path.as_str()).ok()?.read_to_end(buffer).ok()?;
    let mut process = parse_stat(pid, uid, buffer)?;
    path.truncate(at);
    path.push_str("/io");
    buffer.clear();
    // a process refuses its I/O to anyone who can't trace it, as another user's does, which
    // leaves it listed without. it's asked again each sample: the check is against the process's
    // credentials and dumpable flag as they are at the read, which it can change.
    if File::open(path.as_str())
        .and_then(|mut file| file.read_to_end(buffer))
        .is_ok()
    {
        process.io = parse_io(buffer);
    }
    Some(process)
}

/// a process's counters from its /proc/<pid>/io: none unless all three storage counts are
/// there, and each call count none on its own where its key isn't.
fn parse_io(io: &[u8]) -> Option<ProcessIo> {
    use crate::measure::{count, keyed};
    let [read_bytes, write_bytes, cancelled_write_bytes, rchar, wchar] = keyed(
        io,
        [
            "read_bytes",
            "write_bytes",
            "cancelled_write_bytes",
            "rchar",
            "wchar",
        ],
    )
    .map(count);
    Some(ProcessIo {
        read_bytes: read_bytes?,
        write_bytes: write_bytes?,
        cancelled_write_bytes: cancelled_write_bytes?,
        read_call_bytes: rchar,
        write_call_bytes: wchar,
    })
}

/// a process from its /proc/<pid>/stat, whose fields after its name start at proc(5)'s third, the
/// state.
fn parse_stat(pid: u32, uid: u32, stat: &[u8]) -> Option<Process> {
    let (name, mut fields) = shikumi_parallel::sched::stat_fields(stat)?;
    let comm = Comm::new(name);
    let ppid = number(fields.nth(1)?)?;
    let user_ticks = number(fields.nth(9)?)?;
    let system_ticks = number(fields.next()?)?;
    let reaped_ticks = number(fields.next()?)? + number(fields.next()?)?;
    let start_ticks = number(fields.nth(4)?)?;
    Some(Process {
        pid,
        start_ticks,
        ppid: u32::try_from(ppid).ok()?,
        uid,
        comm,
        user_ticks,
        system_ticks,
        reaped_ticks: Some(reaped_ticks),
        // the sampler reads the cgroup only for a process it lists, and its I/O beside its stat.
        cgroup: Placement::Elsewhere,
        io: None,
    })
}

/// each CPU's busy ticks from /proc/stat's per-CPU lines, charged as [`crate::measure::busy_ticks`]
/// charges them.
fn per_cpu(stat: &[u8], into: &mut Vec<CpuBusy>) {
    for line in stat.split(|&b| b == b'\n') {
        // the machine-wide `cpu ` line has no number after its name.
        let Some(rest) = line.strip_prefix(b"cpu") else {
            continue;
        };
        if !rest.first().is_some_and(u8::is_ascii_digit) {
            continue;
        }
        let mut fields = rest.split(|&b| b == b' ').filter(|field| !field.is_empty());
        let Some(cpu) = fields.next().and_then(number) else {
            continue;
        };
        // user, nice, system, idle, iowait, irq and softirq, in that order (Linux v7.3.1,
        // Documentation/filesystems/proc.rst, "1.7 Miscellaneous kernel statistics in /proc/stat").
        let mut ticks = [0u64; 7];
        for (at, field) in ticks.iter_mut().zip(fields) {
            *at = number(field).unwrap_or(0);
        }
        let (user, system) = crate::measure::busy_ticks(ticks.into_iter());
        if let Ok(cpu) = u32::try_from(cpu) {
            into.push(CpuBusy {
                cpu,
                busy_ticks: user + system,
                run_ns: None,
                interrupt_ticks: Some(ticks[5] + ticks[6]),
            });
        }
    }
}

/// where this machine's per-CPU run time comes from: /proc/schedstat if it reads at the version
/// [`run_times`] knows and lists a CPU, or why not. it exists only in a kernel built with
/// `CONFIG_SCHEDSTATS` (`kernel/sched/build_utility.c` lines 73-74 at v7.3), which selects
/// `CONFIG_SCHED_INFO` (`lib/Kconfig.debug` lines 1353-1356), the code that keeps the run time.
fn run_time_source(host: &Host) -> RunTimeSource {
    let unavailable = |why: String| RunTimeSource::Unavailable {
        why: Text::new(why).expect("a reason is never blank"),
    };
    let text = match std::fs::read(host.file("schedstat")) {
        Ok(text) => text,
        Err(e) => return unavailable(format!("/proc/schedstat can't be read: {e}")),
    };
    let version = text
        .split(|&b| b == b'\n')
        .find_map(|line| line.strip_prefix(b"version "))
        .and_then(number);
    if version != Some(u64::from(SCHEDSTAT_VERSION)) {
        return unavailable(format!(
            "/proc/schedstat is at version {}, and this reads version {SCHEDSTAT_VERSION}",
            version.map_or_else(|| "none".to_owned(), |version| version.to_string())
        ));
    }
    let mut cpus = 0;
    run_times(&text, |_, _| cpus += 1);
    if cpus == 0 {
        return unavailable("/proc/schedstat lists no CPU".to_owned());
    }
    RunTimeSource::Schedstat {
        version: SCHEDSTAT_VERSION,
    }
}

/// each online CPU's run time from /proc/schedstat at [`SCHEDSTAT_VERSION`]: `show_schedstat`
/// in Linux v7.3's `kernel/sched/stats.c`, lines 124-130, writes `cpu<N>` and then nine numbers,
/// the seventh `rq_cpu_time`, for each CPU `schedstat_start` (lines 175-195) walks in the online
/// mask. `rq_cpu_time` gains a task's run, on `rq_clock`, as it leaves the CPU
/// (`sched_info_depart` in `kernel/sched/stats.h`, lines 305-313, and `rq_sched_info_depart`,
/// lines 24-29), so it counts what the tasks' own runtimes count, the interrupts that land while
/// a task runs too, but a run still going isn't in it until the task leaves.
fn run_times(schedstat: &[u8], mut each: impl FnMut(u32, u64)) {
    for line in schedstat.split(|&b| b == b'\n') {
        let Some(rest) = line.strip_prefix(b"cpu") else {
            continue;
        };
        let mut fields = rest.split(|&b| b == b' ').filter(|field| !field.is_empty());
        let Some(cpu) = fields.next().and_then(number) else {
            continue;
        };
        if let (Ok(cpu), Some(ns)) = (u32::try_from(cpu), fields.nth(6).and_then(number)) {
            each(cpu, ns);
        }
    }
}

fn number(digits: &[u8]) -> Option<u64> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u64, |n, &digit| {
        digit
            .is_ascii_digit()
            .then(|| n.checked_mul(10)?.checked_add(u64::from(digit - b'0')))?
    })
}

fn cpu_count(host: &Host) -> io::Result<u32> {
    let mut cpus = Vec::new();
    per_cpu(&std::fs::read(host.file("stat"))?, &mut cpus);
    u32::try_from(cpus.len()).map_err(io::Error::other)
}

fn own_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

/// the CPU every thread of this process has used.
fn own_cpu() -> io::Result<CpuTime> {
    crate::measure::rusage(libc::RUSAGE_SELF)
}

/// waits for the command to exit without reaping it, so its last CPU time can still be read.
fn wait_exited(pid: u32) -> io::Result<()> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let pid = i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::other(format!("{pid} isn't a process id")))?;
    loop {
        // NOWAIT leaves the child to be reaped by `Child::wait`.
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => return Ok(()),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
    }
}

/// what the relay does with one line of the command's stderr.
#[derive(Debug, PartialEq)]
enum Relayed {
    /// a build activity's start or stop, or a step mark, into the record, boxed since a line can
    /// be a whole sample.
    Kept(Box<Line>),
    /// a message or a build's log line, shown on this process's stderr as Nix shows it without
    /// internal-json, so a run that fails still says why.
    Shown(String),
    /// an internal-json line the record has no use for and Nix wouldn't have printed.
    Dropped,
    /// anything else, on to this process's stderr as it came.
    Passed,
}

/// what `line` is to the record, received at `at_ns`. `builds` holds the build activities
/// started and not yet stopped, each with the derivation's name its log lines are shown under, so
/// only their stops are kept.
fn relayed(line: &[u8], at_ns: u64, builds: &mut HashMap<u64, String>) -> Relayed {
    if let Some(mark) = StepMark::parse(line) {
        return Relayed::Kept(Box::new(Line::Step(StepLine { at_ns, mark })));
    }
    let Some(event) = nixlog::event(line) else {
        return Relayed::Passed;
    };
    match event {
        Event::BuildStart { id, derivation } => match Text::new(derivation) {
            Ok(derivation) => {
                builds.insert(id, nixlog::shown_name(derivation.as_str()).to_owned());
                Relayed::Kept(Box::new(Line::BuildStart(BuildStart {
                    at_ns,
                    id,
                    derivation,
                })))
            }
            Err(_) => Relayed::Passed,
        },
        Event::Stop { id } if builds.remove(&id).is_some() => {
            Relayed::Kept(Box::new(Line::BuildStop(BuildStop { at_ns, id })))
        }
        event => match nixlog::shown(&event, |id| builds.get(&id).map(String::as_str)) {
            Some(text) => Relayed::Shown(text),
            None => Relayed::Dropped,
        },
    }
}

/// reads the command's stderr to its end. it ends when every process holding the pipe has
/// closed it, so a descendant that outlives the command and keeps its stderr keeps the record
/// open until it closes it.
fn relay(writer: &Mutex<BufWriter<File>>, stderr: ChildStderr) -> io::Result<()> {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut builds = HashMap::new();
    // held until the command's stderr closes, so the recorder writes nothing else to stderr
    // while the command runs: its warnings go out before the command starts. a write from
    // another thread in that time would wait here for the command, and a thread that waits so,
    // such as one the command waits on in turn, hangs the record.
    let mut terminal = io::stderr().lock();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        let at_ns = monotonic_ns();
        let relayed = relayed(&line, at_ns, &mut builds);
        // every line but a step mark is kept as it came, so a reading can follow what Nix
        // reported that the record's own lines don't keep, such as a copy into the store.
        if !matches!(&relayed, Relayed::Kept(kept) if matches!(**kept, Line::Step(_))) {
            write_line(writer, &Line::Stderr(StderrLine::of(&line, at_ns)))?;
        }
        match relayed {
            Relayed::Kept(kept) => write_line(writer, &kept)?,
            Relayed::Shown(text) => {
                let _ = terminal.write_all(text.as_bytes());
            }
            Relayed::Dropped => {}
            // a terminal that went away mustn't end the record, or leave the command blocked on
            // a full pipe nobody reads.
            Relayed::Passed => {
                let _ = terminal.write_all(&line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    // a process's three block-layer counters are read by name from its /proc/<pid>/io, and one
    // missing leaves the process without I/O rather than with a zero; its call counts are read
    // beside them, each none on its own where its key isn't there.
    #[test]
    fn a_process_s_io_is_read_by_name_and_all_three_or_none() {
        let io = b"rchar: 900\nwchar: 800\nsyscr: 3\nread_bytes: 4096\nwrite_bytes: 8192\n\
                   cancelled_write_bytes: 512\n";
        assert_eq!(
            parse_io(io),
            Some(ProcessIo {
                read_bytes: 4096,
                write_bytes: 8192,
                cancelled_write_bytes: 512,
                read_call_bytes: Some(900),
                write_call_bytes: Some(800),
            })
        );
        assert_eq!(parse_io(b"read_bytes: 1\nwrite_bytes: 2\n"), None);
        assert_eq!(
            parse_io(b"read_bytes: 1\nwrite_bytes: 2\ncancelled_write_bytes: 0\n")
                .map(|io| (io.read_call_bytes, io.write_call_bytes)),
            Some((None, None)),
            "a call count the line lacks is none, never a count of none"
        );
    }

    // /proc/vmstat's compaction counters come back by name and every other line is passed over;
    // a sample's map keeps its entries and takes each new count over the last.
    #[test]
    fn vmstat_s_compaction_counters_are_read_by_name() {
        let mut counted = std::collections::BTreeMap::new();
        compacting(
            b"nr_free_pages 12\ncompact_stall 3\ncompact_daemon_wake 40\npgmigrate_success 7\n\
              compact_fail x\n",
            &mut counted,
        );
        assert_eq!(
            counted
                .iter()
                .map(|(k, v)| (k.as_str(), *v))
                .collect::<Vec<_>>(),
            [
                ("compact_stall", 3),
                ("compact_daemon_wake", 40),
                ("pgmigrate_success", 7)
            ]
        );
        compacting(b"compact_stall 5\n", &mut counted);
        assert_eq!(counted[&Compaction::CompactStall], 5);
        assert_eq!(counted.len(), 3);
    }

    // a step mark comes back from its line, the relay keeps it with its receive time, and a
    // line that only looks like one, or Nix's own, isn't one.
    #[test]
    fn a_step_line_reads_back_and_is_kept_by_the_relay() {
        let mark = StepMark {
            edge: Edge::Start,
            name: Text::new("round 3 no-op cargo").unwrap(),
            cgroup: Some(StepCgroup::Uncounted {
                dir: None,
                reason: Uncounted::OutsideJob {
                    at: Text::new("/app.slice/other.scope").unwrap(),
                },
            }),
            writeback: None,
        };
        let line = mark.line();
        assert!(line.starts_with(StepMark::PREFIX) && line.ends_with('\n'));
        assert_eq!(StepMark::parse(line.as_bytes()), Some(mark.clone()));
        assert_eq!(
            relayed(line.as_bytes(), 7, &mut HashMap::new()),
            Relayed::Kept(Box::new(Line::Step(StepLine { at_ns: 7, mark })))
        );
        assert_eq!(
            StepMark::parse(b"@shikumi-step {\"edge\":\"start\"}\n"),
            None
        );
        assert_eq!(
            StepMark::parse(b"@nix {\"action\":\"stop\",\"id\":1}\n"),
            None
        );
        assert_eq!(
            relayed(b"@shikumi-stepper\n", 7, &mut HashMap::new()),
            Relayed::Passed
        );
    }

    // a message and a build's log line come out on stderr as Nix prints them without
    // internal-json, the log line under its derivation's name, so a failing run still says why;
    // a line nothing prints is dropped.
    #[test]
    fn messages_and_build_log_lines_are_shown_and_the_rest_dropped() {
        let mut builds = HashMap::new();
        let start = br#"@nix {"action":"start","id":7,"level":3,"type":105,"text":"building","parent":0,"fields":["/nix/store/abc-nextest.drv","",1,1]}"#;
        assert!(matches!(
            relayed(start, 1, &mut builds),
            Relayed::Kept(kept) if matches!(*kept, Line::BuildStart(_))
        ));
        let log = br#"@nix {"action":"result","id":7,"type":101,"fields":["test result: ok"]}"#;
        assert_eq!(
            relayed(log, 2, &mut builds),
            Relayed::Shown("nextest> test result: ok\n".to_owned())
        );
        let message = br#"@nix {"action":"msg","level":0,"msg":"error: builder failed"}"#;
        assert_eq!(
            relayed(message, 3, &mut builds),
            Relayed::Shown("error: builder failed\n".to_owned())
        );
        let phase = br#"@nix {"action":"result","id":7,"type":104,"fields":["buildPhase"]}"#;
        assert_eq!(relayed(phase, 4, &mut builds), Relayed::Dropped);
        assert_eq!(relayed(b"plain\n", 5, &mut builds), Relayed::Passed);
    }

    // /proc/schedstat's per-CPU lines as Linux v7.3 writes them: the seventh number after the
    // name is the run time; the version, timestamp and domain lines aren't CPUs.
    #[test]
    fn schedstat_cpu_lines_give_each_cpu_s_run_time() {
        let text = b"version 17\ntimestamp 4326726794\n\
            cpu0 0 0 0 0 0 0 8689685074603 4449756655770 79925041\n\
            domain0 SMT 0101 0 0 0 0 0 0 0 0 0 0 0\n\
            cpu3 1 0 2 3 4 5 77 8 9\n";
        let mut got = Vec::new();
        run_times(text, |cpu, ns| got.push((cpu, ns)));
        assert_eq!(got, [(0, 8_689_685_074_603), (3, 77)]);
    }

    // a command whose CPU is all in children that start and end between two samples, as a
    // registry run's evaluators and `nix-store` do: the command's row holds what the kernel says
    // its tree used, at its own tick's rounding, and the by-program lines say it came from
    // reaped children. a reader that counts only listed processes gets almost none of it.
    #[test]
    fn children_that_live_between_two_samples_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let script = concat!(
            "i=0; while [ $i -lt 40 ]; do ",
            "sh -c 'j=0; while [ $j -lt 12000 ]; do j=$((j+1)); done'; i=$((i+1)); done"
        );
        let command = ["sh".to_owned(), "-c".to_owned(), script.to_owned()];
        let spent = |usage: CpuTime| usage.user_ns + usage.system_ns;
        let before = spent(crate::measure::rusage(libc::RUSAGE_CHILDREN).unwrap());
        let host = planted_host(dir.path(), None);
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let used = spent(crate::measure::rusage(libc::RUSAGE_CHILDREN).unwrap()) - before;
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let breakdown = breakdown(&record, SECOND);
        let counted = breakdown.steps[0].usage.ns;
        // each process's ticks round down on their own, so the row can fall short by a tick a
        // child; it can't hold less than three quarters of a tree this size.
        assert!(
            counted * 4 >= used * 3,
            "the command's tree used {used} ns and its row holds {counted} ns: {:?}",
            breakdown.programs
        );
        assert!(
            breakdown
                .programs
                .iter()
                .any(|program| program.reaped_ns > 0),
            "no program's reaped children were counted: {:?}",
            breakdown.programs
        );
    }

    /// a planted machine for a record to read: two CPUs in /proc/stat, schedstat at the version
    /// the recorder reads with each CPU's run time, still pressure and vmstat, and, given a
    /// usage, a job cgroup `/job` whose cpu.stat says it; with none, no job cgroup, so the
    /// command's CPU is its processes'.
    fn planted_host(dir: &Path, job_usage_usec: Option<u64>) -> Host {
        let proc = dir.join("proc");
        std::fs::create_dir_all(proc.join("pressure")).unwrap();
        std::fs::write(
            proc.join("stat"),
            "cpu  2 0 2 20 0 0 0 0 0 0\ncpu0 1 0 1 10 0 0 0 0 0 0\ncpu1 1 0 1 10 0 0 0 0 0 0\n",
        )
        .unwrap();
        std::fs::write(
            proc.join("vmstat"),
            "compact_stall 0\npswpin 30\npswpout 70\n",
        )
        .unwrap();
        std::fs::create_dir_all(proc.join("sys/kernel")).unwrap();
        std::fs::write(proc.join("sys/kernel/task_delayacct"), "0\n").unwrap();
        std::fs::write(
            proc.join("pressure/io"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .unwrap();
        std::fs::write(
            proc.join("pressure/cpu"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=11\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        )
        .unwrap();
        std::fs::write(
            proc.join("meminfo"),
            "MemTotal:       64 kB\nMemAvailable:   40 kB\nCached:         16 kB\n\
             Shmem:          12 kB\nAnonPages:      20 kB\nDirty:           2 kB\n\
             Writeback:       1 kB\n",
        )
        .unwrap();
        std::fs::write(
            proc.join("pressure/memory"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=7\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=3\n",
        )
        .unwrap();
        std::fs::write(
            proc.join("schedstat"),
            "version 17\ntimestamp 1\ncpu0 0 0 0 0 0 0 1111 0 0\ncpu1 0 0 0 0 0 0 2222 0 0\n",
        )
        .unwrap();
        let cgroup = dir.join("cgroup");
        std::fs::create_dir_all(&cgroup).unwrap();
        let Some(usage_usec) = job_usage_usec else {
            return Host::planted(&proc, &cgroup, None);
        };
        std::fs::create_dir_all(cgroup.join("job")).unwrap();
        std::fs::write(
            cgroup.join("job/cpu.stat"),
            format!("usage_usec {usage_usec}\nuser_usec 0\nsystem_usec 0\n"),
        )
        .unwrap();
        Host::planted(&proc, &cgroup, Some("/job"))
    }

    /// a command that spins for 450 ms of wall time, however fast the machine counts: it runs
    /// until a `sleep` it started ends, so it lasts a known span and uses CPU all of it.
    const SPINS: &str = "sleep 0.45 & s=$!; while kill -0 $s 2>/dev/null; do :; done; ";

    // a real run: a shell spins for a known span as the recorded command's child, and prints one
    // build activity's start and stop on its stderr. the record holds every planted CPU's line,
    // with its planted run time, in every sample, the shell with CPU time, both activity lines,
    // and the planted job's usage.
    #[test]
    fn the_sampler_records_a_real_command() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let script = format!(
            "echo '{start}' >&2; {SPINS}echo '{stop}' >&2",
            start = concat!(
                "@nix {\"action\":\"start\",\"id\":5,\"level\":3,\"type\":105,\"text\":\"\",",
                "\"parent\":0,\"fields\":[\"/nix/store/zzzz-z.drv\",\"\",1,1]}"
            ),
            stop = "@nix {\"action\":\"stop\",\"id\":5}",
        );
        let command = ["sh".to_owned(), "-c".to_owned(), script];
        let host = planted_host(dir.path(), None);
        let recorded = record_on(&out, &command, &host).unwrap();
        assert_eq!(recorded.exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        // 450 ms against a 100 ms interval: a sample as it starts, at least three between, and
        // one as it ends.
        assert!(
            record.samples.len() >= 3,
            "{} samples",
            record.samples.len()
        );
        assert_eq!(record.header.cpus, 2);
        assert!(record.samples.iter().all(|sample| sample.cpus.len() == 2));
        // the planted meminfo's kB are KiB, and the planted memory filesystem is the test's own.
        for sample in &record.samples {
            let memory = sample
                .memory
                .as_deref()
                .expect("a sample without the machine's memory");
            assert_eq!(
                (memory.available, memory.shmem, memory.anon),
                (40 << 10, 12 << 10, 20 << 10)
            );
            assert_eq!(
                memory.pressure,
                Some(crate::record::Stall {
                    some_us: 7,
                    full_us: 3
                })
            );
            assert!(memory.filesystem_used.is_some());
        }
        assert_eq!(
            record.header.run_time,
            RunTimeSource::Schedstat {
                version: SCHEDSTAT_VERSION
            }
        );
        let run_ns: Vec<Option<u64>> = record
            .samples
            .iter()
            .flat_map(|sample| &sample.cpus)
            .map(|cpu| cpu.run_ns)
            .collect();
        assert!(
            run_ns
                .chunks(2)
                .all(|cpus| cpus == [Some(1111), Some(2222)]),
            "{run_ns:?}"
        );
        let child = record.header.child_pid;
        let ticks = record
            .samples
            .iter()
            .flat_map(|sample| &sample.processes)
            .filter(|process| process.pid == child)
            .map(|process| process.user_ticks + process.system_ticks)
            .max();
        assert!(
            ticks.is_some_and(|ticks| ticks > 0),
            "the child's CPU is sampled: {ticks:?}"
        );
        assert_eq!(record.starts.len(), 1);
        assert_eq!(
            record.starts[0].derivation.as_str(),
            "/nix/store/zzzz-z.drv"
        );
        assert_eq!(record.stops.len(), 1);
        assert_eq!(record.stops[0].id, 5);
        let breakdown = breakdown(&record, SECOND);
        assert!(breakdown.steps[0].usage.ns / TICK_NS > 0);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        eprintln!(
            "run time: {:?}; machine {} ns, tick-sampled {} ns, remainder {} ns",
            record.header.run_time, breakdown.machine, breakdown.tick_sampled, breakdown.remainder
        );
        // a host with no job cgroup gives none, and the header says why.
        assert!(record.samples.iter().all(|s| s.cgroup_usec.is_none()));
        assert!(matches!(breakdown.job, Exact::NotRecorded(_)));
    }

    // a job cgroup at the host's mount is the record's: the header names it, and every sample
    // reads its planted usage.
    #[test]
    fn a_planted_job_s_usage_is_read_in_every_sample() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let host = planted_host(dir.path(), Some(1_000));
        let command = ["sh".to_owned(), "-c".to_owned(), SPINS.to_owned()];
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(
            record.header.job_cgroup,
            JobCgroupSource::CpuStat {
                path: Text::new("/job").unwrap()
            }
        );
        assert!(
            record.samples.len() >= 3
                && record
                    .samples
                    .iter()
                    .all(|sample| sample.cgroup_usec == Some(1_000)),
            "{:?}",
            record
                .samples
                .iter()
                .map(|s| s.cgroup_usec)
                .collect::<Vec<_>>()
        );
    }

    // each sample reads every block device's sectors written from the host's /sys/block, the
    // seventh field of its stat.
    #[test]
    fn a_sample_reads_each_block_device_s_sectors_written() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let host = planted_host(dir.path(), None);
        let device = dir.path().join("block/dm-0");
        std::fs::create_dir_all(&device).unwrap();
        std::fs::write(
            device.join("stat"),
            "     100        0     2000       30      400        0    81920       50        0       60       80\n",
        )
        .unwrap();
        let command = ["sh".to_owned(), "-c".to_owned(), SPINS.to_owned()];
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let written: Vec<u64> = record
            .samples
            .iter()
            .filter_map(|sample| sample.devices.as_ref())
            .filter_map(|devices| {
                devices
                    .iter()
                    .find(|device| device.name.as_str() == "dm-0")
                    .map(|device| device.sectors)
            })
            .collect();
        assert!(
            !written.is_empty() && written.iter().all(|written| *written == 81920),
            "{written:?}"
        );
    }

    // each step cgroup's stall on I/O and its memory.stat counts are read in a sample beside its
    // CPU, with the machine's swap, dirty and writeback pages and its delay accounting; a step
    // cgroup without io.pressure, and a memory.stat without a key, give none for that count
    // alone, never a count of none.
    #[test]
    fn a_step_cgroup_s_stall_and_swap_are_read_and_a_missing_one_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let host = planted_host(dir.path(), Some(1_000));
        let job = dir.path().join("cgroup/job");
        let full = job.join("shikumi-step-1-1-full");
        let bare = job.join("shikumi-step-1-2-bare");
        for step in [&full, &bare] {
            std::fs::create_dir_all(step).unwrap();
            std::fs::write(step.join("cpu.stat"), "usage_usec 500\n").unwrap();
        }
        std::fs::write(
            full.join("io.pressure"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=5000000\n\
             full avg10=0.00 avg60=0.00 avg300=0.00 total=4000000\n",
        )
        .unwrap();
        std::fs::write(
            full.join("memory.stat"),
            "anon 4096\nfile_dirty 8192\nfile_writeback 0\nworkingset_refault_anon 3\n\
             pswpin 2\npswpout 1000\n",
        )
        .unwrap();
        std::fs::write(bare.join("memory.stat"), "anon 4096\npswpin 9\n").unwrap();
        let command = ["sh".to_owned(), "-c".to_owned(), SPINS.to_owned()];
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(record.header.delay_accounting, Some(false));
        let listed = |dir: &str| {
            record
                .samples
                .iter()
                .flat_map(|sample| &sample.steps)
                .find(|step| step.dir.as_str() == dir)
                .cloned()
                .unwrap_or_else(|| panic!("{dir} was never listed"))
        };
        let full = listed("shikumi-step-1-1-full");
        assert_eq!(
            full.io_pressure,
            Some(crate::record::Stall {
                some_us: 5_000_000,
                full_us: 4_000_000
            })
        );
        assert_eq!(
            full.memory,
            Some(CgroupMemory {
                pswpin: Some(2),
                pswpout: Some(1000),
                file_dirty: Some(8192),
                file_writeback: Some(0),
                workingset_refault_anon: Some(3),
            })
        );
        let bare = listed("shikumi-step-1-2-bare");
        assert_eq!(
            bare.io_pressure, None,
            "no io.pressure is none, not a stall"
        );
        assert_eq!(
            bare.memory,
            Some(CgroupMemory {
                pswpin: Some(9),
                ..CgroupMemory::default()
            })
        );
        for sample in &record.samples {
            assert_eq!(
                sample.swap,
                Some(Swapped {
                    pages_in: 30,
                    pages_out: 70
                })
            );
            let memory = sample
                .memory
                .as_deref()
                .expect("a sample without the machine's memory");
            assert_eq!(
                (memory.dirty, memory.writeback, memory.cached),
                (Some(2 << 10), Some(1 << 10), Some(16 << 10))
            );
        }
    }

    // the record's first sample is taken before the command starts, so a step the command marks
    // as its first act has a sample before it, however late the sampler's thread would start
    // beside the command on a loaded machine; a step with none before it is read as no step.
    #[test]
    fn the_first_sample_comes_before_the_command_starts() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let host = planted_host(dir.path(), None);
        let command = ["sh".to_owned(), "-c".to_owned(), "true".to_owned()];
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let first = record.samples.first().expect("the record has a sample");
        assert!(
            first.at_ns < record.header.started_at_ns,
            "the first sample, at {} ns, came after the command started, at {} ns",
            first.at_ns,
            record.header.started_at_ns
        );
    }

    // every sample carries the machine's CPU pressure as /proc/pressure/cpu gives it, the planted
    // machine's 11 µs of some and none of full.
    #[test]
    fn each_sample_reads_the_machine_s_cpu_pressure() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let host = planted_host(dir.path(), None);
        let command = ["true".to_owned()];
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert!(!record.samples.is_empty(), "the record took no sample");
        for sample in &record.samples {
            assert_eq!(
                sample.cpu_pressure,
                Some(crate::record::Stall {
                    some_us: 11,
                    full_us: 0
                })
            );
        }
    }

    // a real writer inside a step: the command marks a step, writes 64 MiB in its test's
    // directory from a subshell's `dd`, ends the step, then writes 32 MiB more outside it, which
    // the step's window leaves out. the command orders itself by the sampler's own samples,
    // never by a sleep against the interval: after each thing it does it waits for the second
    // count past the one it read, since the sample that writes the first may have read /proc
    // before that thing was done, and a subshell that exits on such a sample leaves its reaped
    // `dd` on the command. the reading puts the 64 MiB on the pids below the command, whole,
    // however the samples fell: on `dd` where a sample saw it after its last write, on the
    // subshell that reaped it where none saw it, and split between the two where one saw it
    // mid-write, which the next test forces. it's held to write calls, which the kernel counts
    // on any filesystem, so the test holds the same whatever filesystem the directory is on.
    //
    // the window lists every writer on the machine, and other programs write in it as they
    // please, so what the step's own writing is held to is the command's processes: the pids
    // whose sampled parents reach the command. a writer outside the command, this test's own
    // thread, writes 64 MiB inside the step, ordered there by files the two wait on, so a count
    // of every writer can't pass.
    #[test]
    fn a_step_s_writes_are_held_whole_by_the_command_s_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let sampled = dir.path().join("sampled");
        let host = Host {
            sampled: Some(sampled.clone()),
            ..planted_host(dir.path(), None)
        };
        let start = mark_line(Edge::Start, "write".to_owned()).unwrap();
        let end = mark_line(Edge::End, "write".to_owned()).unwrap();
        let (started, outside_done) = (dir.path().join("started"), dir.path().join("outside-done"));
        let script = format!(
            "next_sample() {{ n=$(cat '{sampled}' 2>/dev/null || echo 0); \
             while [ \"$(cat '{sampled}' 2>/dev/null || echo 0)\" -le \"$((n + 1))\" ]; do sleep 0.01; done; }}; \
             printf '%s' '{start}' >&2; : > '{started}'; \
             n=0; while [ ! -e '{outside_done}' ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done; \
             next_sample; \
             (dd if=/dev/zero of='{file}' bs=1M count=64 status=none; next_sample); \
             printf '%s' '{end}' >&2; next_sample; \
             (dd if=/dev/zero of='{after}' bs=1M count=32 status=none; next_sample)",
            sampled = sampled.display(),
            started = started.display(),
            outside_done = outside_done.display(),
            file = dir.path().join("written").display(),
            after = dir.path().join("after").display(),
        );
        let outside = {
            let written = dir.path().join("outside");
            std::thread::spawn(move || {
                while !started.exists() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let mut file = std::fs::File::create(&written).unwrap();
                let slice = vec![0u8; 1 << 20];
                for _ in 0..64 {
                    std::io::Write::write_all(&mut file, &slice).unwrap();
                }
                std::fs::File::create(&outside_done).unwrap();
            })
        };
        let command = ["sh".to_owned(), "-c".to_owned(), script];
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        outside.join().unwrap();
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let parents: std::collections::BTreeMap<u32, u32> = record
            .samples
            .iter()
            .flat_map(|sample| &sample.processes)
            .map(|process| (process.pid, process.ppid))
            .collect();
        let commands = |pid: u32| {
            let mut at = pid;
            while at != record.header.child_pid {
                match parents.get(&at) {
                    Some(&parent) if parent != at && parent != 0 => at = parent,
                    _ => return false,
                }
            }
            true
        };
        let steps = breakdown(&record, SECOND).job_steps;
        let read = stall(&record, &steps);
        let write = read
            .iter()
            .find(|step| step.name == "write")
            .unwrap_or_else(|| panic!("no write step read: {read:?}"));
        let calls = |writer: &Writer| writer.bytes.write_call_bytes.unwrap_or(0);
        let below: Vec<&Writer> = write
            .writers
            .iter()
            .filter(|writer| writer.pid != record.header.child_pid && commands(writer.pid))
            .collect();
        let inside: u64 = below.iter().copied().map(calls).sum();
        assert!(
            inside >= 64 << 20,
            "the pids below the command hold less than the step's 64 MiB of write calls: \
             {below:?}, of every writer {:?}",
            write.writers
        );
        // the outside writer's 64 MiB would take the sum past this as surely as the 32 MiB
        // written after the step's end.
        assert!(
            inside < (64 + 32) << 20,
            "the pids below the command hold more than the step wrote: {below:?}"
        );
    }

    // a child that a sample lists mid-write, then writes the rest and is reaped before the next
    // sample: the listing is all the samples saw of it, so the rest is on the process that
    // reaped it, and the two hold every byte together. the test takes the samples itself, each
    // once the state it reads is reached: `dd`'s first 32 MiB in its file, then `dd` reaped by
    // the shell, which says so with a file before it waits to be let go.
    #[test]
    fn a_child_s_writes_after_its_last_sample_land_on_its_reaper() {
        const HALF: u64 = 32 << 20;
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for fifo in ["feed", "release"] {
            let made = Command::new("mkfifo").arg(path(fifo)).status().unwrap();
            assert!(made.success(), "mkfifo {fifo}: {made}");
        }
        let script = format!(
            "dd if='{feed}' of='{written}' bs=1M count=64 iflag=fullblock status=none; \
             : > '{reaped}'; read -r _ < '{release}' || :",
            feed = path("feed").display(),
            written = path("written").display(),
            reaped = path("reaped").display(),
            release = path("release").display(),
        );
        let mut sampler = Sampler::new(
            false,
            Cgroups {
                job: None,
                daemon: false,
            },
            &planted_host(dir.path(), None),
        )
        .unwrap();
        let mut samples = Vec::new();
        let mut sample = |samples: &mut Vec<Sample>| {
            sampler.take(monotonic_ns(), false).unwrap();
            samples.push(sampler.sample.clone());
        };
        let until = |what: &str, reached: &dyn Fn() -> bool| {
            let started = std::time::Instant::now();
            while !reached() {
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "{what} never happened"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let mut shell = Command::new("sh").arg("-c").arg(&script).spawn().unwrap();
        // opening the feed waits for `dd` to open it, so `dd` is running from here on.
        let mut feed = File::create(path("feed")).unwrap();
        sample(&mut samples);
        let block = vec![0u8; 1 << 20];
        let half = |feed: &mut File| {
            for _ in 0..HALF >> 20 {
                feed.write_all(&block).unwrap();
            }
        };
        half(&mut feed);
        until("dd writing its first 32 MiB", &|| {
            std::fs::metadata(path("written")).is_ok_and(|file| file.len() == HALF)
        });
        sample(&mut samples);
        half(&mut feed);
        drop(feed);
        until("the shell reaping dd", &|| path("reaped").exists());
        sample(&mut samples);
        drop(File::create(path("release")).unwrap());
        assert!(shell.wait().unwrap().success());

        let pid = shell.id();
        let dd = samples[1]
            .processes
            .iter()
            .find(|process| process.ppid == pid)
            .unwrap_or_else(|| panic!("the mid-write sample doesn't list dd: {:?}", samples[1]))
            .pid;
        let (owns, _) = own_io(&samples, 0, samples.len() - 1);
        let calls = |of: u32| {
            owns.iter()
                .find(|own| own.key.pid == of)
                .and_then(|own| own.bytes.write_call_bytes)
                .unwrap_or(0)
        };
        assert_eq!(calls(dd), HALF, "dd holds what the sample saw it write");
        assert!(
            calls(pid) >= HALF,
            "the shell that reaped dd holds the 32 MiB dd wrote after the sample: {owns:?}"
        );
        assert!(
            calls(pid) < 2 * HALF,
            "the shell holds dd's first 32 MiB again, which dd's row already holds: {owns:?}"
        );
    }

    // a job's stderr is kept line by line, each with when it came, an internal-json activity the
    // record has no line of its own for included, and in the order it came; a step mark is kept
    // as the step it marks and not again.
    #[test]
    fn a_job_s_stderr_is_kept_with_each_line_s_time() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("record.jsonl");
        let copying = concat!(
            r#"@nix {"action":"start","id":7,"level":4,"type":100,"#,
            r#""text":"copying /nix/store/zzzz-z to the store","parent":0,"fields":[]}"#
        );
        let mark = mark_line(Edge::Start, "a step".to_owned()).unwrap();
        let script = format!(
            "echo '{copying}' >&2; echo '{}' >&2; echo plain >&2",
            mark.trim_end()
        );
        let command = ["sh".to_owned(), "-c".to_owned(), script];
        let host = planted_host(dir.path(), None);
        assert_eq!(record_on(&out, &command, &host).unwrap().exit.code(), 0);
        let record = read(&std::fs::read_to_string(&out).unwrap()).unwrap();
        let texts: Vec<&str> = record
            .stderr
            .iter()
            .map(|line| line.text.as_str())
            .collect();
        assert_eq!(texts, [copying, "plain"], "the job's stderr, as kept");
        assert_eq!(record.steps.len(), 1, "the step mark, as its step");
        let (copied, plain) = (record.stderr[0].at_ns, record.stderr[1].at_ns);
        assert!(
            record.header.started_at_ns <= copied && copied <= plain && plain <= record.end.at_ns,
            "the lines' times fall in the run, in order: {copied} then {plain}"
        );
    }

    // the fields a sample reads: /proc/<pid>/stat counted from the name's last parenthesis, and
    // /proc/stat's per-CPU busy fields, without the machine-wide line.
    #[test]
    fn stat_lines_parse_from_the_last_parenthesis() {
        let stat = b"42 (a) (b c) S 7 42 42 0 -1 4194560 100 0 0 0 11 12 13 14 20 0 1 0 999 1 2\n";
        let process = parse_stat(42, 5, stat).unwrap();
        assert_eq!(process.comm.as_str(), "a) (b c");
        assert_eq!(
            (
                process.ppid,
                process.user_ticks,
                process.system_ticks,
                process.reaped_ticks,
                process.start_ticks
            ),
            (7, 11, 12, Some(13 + 14), 999)
        );
        let mut cpus = Vec::new();
        per_cpu(
            b"cpu  9 9 9 9 9 9 9 9\ncpu0 1 2 3 400 50 6 7 80 0 0\ncpu1 1 0 0 0 0 0 0 0\nintr 5\n",
            &mut cpus,
        );
        assert_eq!(
            cpus,
            [
                CpuBusy {
                    cpu: 0,
                    busy_ticks: 1 + 2 + 3 + 6 + 7,
                    run_ns: None,
                    interrupt_ticks: Some(6 + 7),
                },
                CpuBusy {
                    cpu: 1,
                    busy_ticks: 1,
                    run_ns: None,
                    interrupt_ticks: Some(0),
                }
            ]
        );
    }

    // the name this host's daemon gave a connection's unit gives the client's pid; a name of
    // another shape is refused, naming it, rather than read for a pid.
    #[test]
    fn a_unit_name_gives_its_client_pid_or_is_named() {
        assert_eq!(
            unit_client_pid("nix-daemon@21431-58761-2908514_19679809-1000.service"),
            Ok(2_908_514)
        );
        for name in [
            "nix-daemon@1-2_3-1000.service",
            "nix-daemon@1-2-3-4_5-1000.service",
            "nix-daemon@1-2-x9_3-1000.service",
            "nix-daemon@1-2-+9_3-1000.service",
            "nix-daemon@1-2-3-1000.service",
            "nix-daemon@1-2-3_4-1000.socket",
            "getty@1-2-3_4-1000.service",
        ] {
            assert!(
                unit_client_pid(name).is_err_and(|why| why.starts_with(name)),
                "{name} is refused by name"
            );
        }
    }

    // what the recorder reads: the cgroup v2 line of /proc/<pid>/cgroup, a cgroup's cpu.stat
    // usage, and where a cgroup path sits among the job's cgroup and the daemon's slice.
    #[test]
    fn cgroup_files_parse_and_place_a_process() {
        assert_eq!(
            cgroup_path(b"0::/user.slice/user-1000.slice/app.slice/job.scope\n"),
            Some("/user.slice/user-1000.slice/app.slice/job.scope")
        );
        assert_eq!(
            cgroup_path(b"12:cpu,cpuacct:/old\n1:name=systemd:/x\n0::/new.scope\n"),
            Some("/new.scope")
        );
        assert_eq!(cgroup_path(b"12:cpu,cpuacct:/old\n"), None);
        assert_eq!(cgroup_path(b""), None);
        let stat = b"usage_usec 176518652417\nuser_usec 122193295547\nsystem_usec 54325356870\n\
            nice_usec 4028835369\ncore_sched.force_idle_usec 0\nnr_periods 0\n";
        assert_eq!(usage_usec(stat), Some(176_518_652_417));
        assert_eq!(usage_usec(b"user_usec 5\n"), None);
        assert_eq!(usage_usec(b"usage_usec x\n"), None);
        let job = Some("/app.slice/job.scope");
        let unit = "/system.slice/system-nix\\x2ddaemon.slice/nix-daemon@1-2-3_4-1000.service";
        assert_eq!(placement("/app.slice/job.scope", job, true), Placement::Job);
        assert_eq!(
            placement("/app.slice/job.scope/sub", job, true),
            Placement::Job
        );
        assert_eq!(
            placement("/app.slice/job.scope2", job, true),
            Placement::Elsewhere
        );
        assert_eq!(
            placement(&format!("{unit}/supervisor"), job, true),
            Placement::Daemon
        );
        assert_eq!(placement(unit, job, false), Placement::Elsewhere);
        assert_eq!(placement(unit, None, true), Placement::Daemon);
        assert_eq!(
            placement("/app.slice/job.scope", None, true),
            Placement::Elsewhere
        );
    }
}
