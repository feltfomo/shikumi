//! a cores record's lines, written as JSON lines whose schema is published, and the record read
//! back from them, checked.

use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{Text, contract_version};
use shikumi_parallel::rayon::prelude::*;

use crate::record::CpuTime;

contract_version!(
    /// a record's version.
    CoresVersion,
    2,
    9,
    reads_minors_from = 0
);

pub(super) const NS_PER_SECOND: u64 = 1_000_000_000;

/// one line of a record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
#[schemars(
    title = "Shikumi cores record line",
    transform = shikumi_contract::require_all_variant_properties
)]
pub enum Line {
    /// the first line, and only the first.
    Header(Header),
    /// what every CPU and every changed process had used at one moment.
    Sample(Sample),
    /// a build activity started, as Nix reported it.
    BuildStart(BuildStart),
    /// a build activity this record saw start stopped.
    BuildStop(BuildStop),
    /// a job step started or ended, as a process in the command's tree marked it.
    Step(StepLine),
    /// a line of the command's stderr other than a step mark, as it came. a record before 2.4
    /// has none, which is why it's additive: no reading rests on them.
    Stderr(StderrLine),
    /// the last line, and only the last.
    End(End),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub schema_version: CoresVersion,
    /// the recorded command and its arguments.
    pub command: Vec<String>,
    pub child_pid: u32,
    /// the recorder's own pid, whose sampled CPU is a row of its own.
    pub recorder_pid: u32,
    /// the user the recorder and the command ran as.
    pub uid: u32,
    /// how many CPUs /proc/stat listed as the record started.
    pub cpus: u32,
    /// the clock tick every CPU time in the record counts in.
    pub ticks_per_second: NonZeroU64,
    /// on the monotonic clock, as every time in the record is, in nanoseconds.
    pub started_at_ns: u64,
    /// where each CPU's run time comes from, or why it isn't recorded.
    pub run_time: RunTimeSource,
    /// where the job's exact CPU comes from, or why it isn't recorded.
    pub job_cgroup: JobCgroupSource,
    /// where the Nix daemon's connections' CPU comes from, or why it isn't recorded.
    pub daemon: DaemonSource,
    /// whether the kernel kept each task's wait on block I/O as the record started, from
    /// /proc/sys/kernel/task_delayacct: the one count that would split a step's stall between
    /// the processes in its cgroup, such as a build and its owner. the record doesn't read the
    /// count itself; a reading says it wasn't split. null where the file can't be read, and in a
    /// record before 2.8, which is why it's additive.
    #[serde(default)]
    pub delay_accounting: Option<bool>,
}

/// where a record's per-CPU run time comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "source", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RunTimeSource {
    /// /proc/schedstat, at the version named, gives every sample's CPUs their run time.
    Schedstat { version: u32 },
    /// /proc/schedstat couldn't be read in a version this knows, for the reason given, so the
    /// samples carry no run time and a reading takes /proc/stat's busy ticks instead.
    Unavailable { why: Text },
}

/// where a record's exact total for the job comes from: the cgroup v2 the command started in.
/// a job runs in a cgroup of its own, such as the scope a run queue or `systemd-run --scope`
/// gives it, and the cgroup's cpu.stat counts every task in it, however short-lived, so the
/// sampled rows inside it miss only what its remainder holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "source", rename_all = "kebab-case", deny_unknown_fields)]
pub enum JobCgroupSource {
    /// the cgroup at `path` under the cgroup v2 mount, whose cpu.stat every sample reads.
    CpuStat { path: Text },
    /// the command's cgroup or its cpu.stat couldn't be read, for the reason given, so the
    /// samples carry no total for the job.
    Unavailable { why: Text },
}

/// where a record's Nix daemon connections come from: the slice their units run in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "source", rename_all = "kebab-case", deny_unknown_fields)]
pub enum DaemonSource {
    /// the slice at `slice` under the cgroup v2 mount, every unit of which each sample reads.
    Units { slice: Text },
    /// there's no daemon slice to read, for the reason given, so the samples carry no units.
    Unavailable { why: Text },
}

/// one sample. a process is listed when it's first seen and again whenever its CPU time, storage
/// I/O, parent, user or name changed since it was last listed, and a daemon unit when it's first
/// seen and again whenever its CPU changed, so an idle machine's thousands of sleeping processes
/// cost a record nothing after the first sample.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub at_ns: u64,
    pub cpus: Vec<CpuBusy>,
    /// the job's cgroup's `usage_usec`; null when the header's job cgroup is unavailable. a
    /// record at 2.0 leaves it and the step cgroups out, which is why they're additive.
    #[serde(default)]
    pub cgroup_usec: Option<u64>,
    pub processes: Vec<Process>,
    /// the processes listed before that have exited since the sample before this one.
    pub gone: Vec<ProcessKey>,
    /// the daemon's connection units, each with its cgroup's `usage_usec`.
    pub units: Vec<UnitUsage>,
    /// the units listed before that have closed since the sample before this one.
    pub units_gone: Vec<Text>,
    /// the job's step cgroups, listed as the units are; always empty without a job cgroup.
    #[serde(default)]
    pub steps: Vec<StepUsage>,
    /// the step cgroups listed before that have been removed since the sample before this one.
    #[serde(default)]
    pub steps_gone: Vec<Text>,
    /// the kernel's memory compaction counters since boot, each /proc/vmstat lists, so a build
    /// can be set beside the compaction in its time. null in a record before 2.2, which is why
    /// it's additive.
    #[serde(default)]
    pub compaction: Option<BTreeMap<Compaction, u64>>,
    /// the machine's stall on storage I/O since boot, from /proc/pressure/io, so a run's writes
    /// can be set beside how long the machine's tasks waited on them. null where the kernel
    /// keeps no pressure, and in a record before 2.5, which is why it's additive.
    #[serde(default)]
    pub io_pressure: Option<crate::record::Stall>,
    /// the machine's memory, so a build's pages can be followed through its time. null where
    /// /proc/meminfo lacks a line it reads, and in a record before 2.7, which is why it's
    /// additive. boxed, so a record line stays the size of its other kinds.
    #[serde(default)]
    pub memory: Option<Box<MachineMemory>>,
    /// the pages the machine has swapped in and out since boot, /proc/vmstat's `pswpin` and
    /// `pswpout`. null where vmstat lacks either, and in a record before 2.8, which is why it's
    /// additive.
    #[serde(default)]
    pub swap: Option<Swapped>,
    /// each block device's sectors written since boot, 512 bytes each, the seventh field of its
    /// `/sys/block/<device>/stat`, so what processes passed down can be set beside what reached
    /// each device. null where /sys/block can't be read, and in a record before 2.9, which is why
    /// it's additive.
    #[serde(default)]
    pub devices: Option<Vec<DeviceWrites>>,
}

/// a block device's sectors written since boot, 512 bytes each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeviceWrites {
    /// its name under /sys/block, such as `nvme0n1` or `dm-0`.
    pub name: Text,
    pub sectors: u64,
}

/// pages swapped in and out since a count began.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Swapped {
    pub pages_in: u64,
    pub pages_out: u64,
}

impl Swapped {
    /// what grew from `earlier` to this reading, none of it below zero.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            pages_in: self.pages_in.saturating_sub(earlier.pages_in),
            pages_out: self.pages_out.saturating_sub(earlier.pages_out),
        }
    }
}

/// the machine's memory as one sample reads it, in bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MachineMemory {
    /// /proc/meminfo's `MemAvailable`, what the engine's reserve reads.
    pub available: u64,
    /// /proc/meminfo's `Shmem`: every memory filesystem's pages and shared memory's, a memfd's
    /// among them.
    pub shmem: u64,
    /// /proc/meminfo's `AnonPages`, the processes' own memory.
    pub anon: u64,
    /// what's used on the memory filesystem the memory root is on, where the root's pages are
    /// and a memfd's, such as a near-reserve row's load, aren't. null where it can't be read.
    #[serde(default)]
    pub filesystem_used: Option<u64>,
    /// the machine's stall on memory since boot, from /proc/pressure/memory; null where the
    /// kernel keeps none.
    #[serde(default)]
    pub pressure: Option<crate::record::Stall>,
    /// /proc/meminfo's `Dirty`, `Writeback` and `Cached`: pages waiting to be written, pages
    /// being written, and the page cache. each is null where meminfo lacks its line, and in a
    /// record before 2.8, which is why they're additive.
    #[serde(default)]
    pub dirty: Option<u64>,
    #[serde(default)]
    pub writeback: Option<u64>,
    #[serde(default)]
    pub cached: Option<u64>,
}

/// what one process did for its storage and its calls from its start, from /proc/<pid>/io.
/// `read_bytes`, `write_bytes` and `cancelled_write_bytes` are what it had the block layer do,
/// the last what it truncated away before writeback. a write is charged to the task that dirtied
/// the page, whichever thread writes it back: `task_io_account_write` charges `current` (Linux
/// v7.3, include/linux/task_io_accounting_ops.h), and mm/page-writeback.c calls it beside the
/// page's dirtied counters (read on the kernel's default branch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessIo {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub cancelled_write_bytes: u64,
    /// `rchar` and `wchar`: the bytes it passed through read and write calls, to files, pipes,
    /// sockets and terminals alike, counted on any filesystem. an upper bound beside the block
    /// bytes that says nothing of where the bytes went. null where the line lacks them, and in a
    /// record before 2.8, which is why they're additive.
    #[serde(default)]
    pub read_call_bytes: Option<u64>,
    #[serde(default)]
    pub write_call_bytes: Option<u64>,
}

/// none of anything: the counts of a process that hasn't started.
impl Default for ProcessIo {
    fn default() -> Self {
        Self {
            read_bytes: 0,
            write_bytes: 0,
            cancelled_write_bytes: 0,
            read_call_bytes: Some(0),
            write_call_bytes: Some(0),
        }
    }
}

impl ProcessIo {
    /// what grew from `earlier` to this reading, none of it below zero; a call count either
    /// reading lacks is none.
    pub fn since(self, earlier: Self) -> Self {
        let calls = |now: Option<u64>, then: Option<u64>| Some(now?.saturating_sub(then?));
        Self {
            read_bytes: self.read_bytes.saturating_sub(earlier.read_bytes),
            write_bytes: self.write_bytes.saturating_sub(earlier.write_bytes),
            cancelled_write_bytes: self
                .cancelled_write_bytes
                .saturating_sub(earlier.cancelled_write_bytes),
            read_call_bytes: calls(self.read_call_bytes, earlier.read_call_bytes),
            write_call_bytes: calls(self.write_call_bytes, earlier.write_call_bytes),
        }
    }

    /// `other` added in; a call count either lacks is none, so a sum never passes for whole.
    pub fn add(&mut self, other: Self) {
        let calls = |sum: Option<u64>, more: Option<u64>| Some(sum? + more?);
        self.read_bytes += other.read_bytes;
        self.write_bytes += other.write_bytes;
        self.cancelled_write_bytes += other.cancelled_write_bytes;
        self.read_call_bytes = calls(self.read_call_bytes, other.read_call_bytes);
        self.write_call_bytes = calls(self.write_call_bytes, other.write_call_bytes);
    }

    /// whether it did nothing: no block bytes, and no call bytes or none read.
    pub fn is_nothing(self) -> bool {
        let none = |calls: Option<u64>| calls.is_none_or(|bytes| bytes == 0);
        self.read_bytes == 0
            && self.write_bytes == 0
            && self.cancelled_write_bytes == 0
            && none(self.read_call_bytes)
            && none(self.write_call_bytes)
    }
}

shikumi_contract::closed_set! {
    /// a memory compaction counter of /proc/vmstat, by its name there (mm/vmstat.c's
    /// `vmstat_text` at linux-7.3): direct compaction by tasks that allocate, kcompactd's own,
    /// and the page migrations both make.
    Compaction {
        CompactStall = "compact_stall": "times a task allocating stalled to compact memory itself",
        CompactFail = "compact_fail": "direct compactions that didn't free the pages asked for",
        CompactSuccess = "compact_success": "direct compactions that did",
        CompactMigrateScanned = "compact_migrate_scanned": "pages compaction scanned to move",
        CompactFreeScanned = "compact_free_scanned": "pages compaction scanned for free targets",
        CompactIsolated = "compact_isolated": "pages compaction isolated",
        CompactDaemonWake = "compact_daemon_wake": "times kcompactd woke",
        CompactDaemonMigrateScanned = "compact_daemon_migrate_scanned": "pages kcompactd scanned to move",
        CompactDaemonFreeScanned = "compact_daemon_free_scanned": "pages kcompactd scanned for free targets",
        PgmigrateSuccess = "pgmigrate_success": "pages migrated",
        PgmigrateFail = "pgmigrate_fail": "pages whose migration failed",
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepUsage {
    /// the step cgroup's directory name under the job's cgroup.
    pub dir: Text,
    pub usage_usec: u64,
    /// the stall of the cgroup's own tasks on storage I/O since it was made, from its
    /// io.pressure, which cgroup v2 keeps whether or not the io controller is enabled there.
    /// null where the cgroup has no io.pressure, and in a record before 2.8, which is why it's
    /// additive.
    #[serde(default)]
    pub io_pressure: Option<crate::record::Stall>,
    /// the cgroup's swap and page-cache counts from its memory.stat; null where it has none, and
    /// in a record before 2.8, which is why it's additive.
    #[serde(default)]
    pub memory: Option<CgroupMemory>,
}

/// a cgroup's memory.stat counts a reading sets beside its stall, in pages for the swap and
/// refault counts and in bytes for the page cache. each is null where memory.stat lacks its
/// key, so a count a kernel doesn't keep reads as not read, never as none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CgroupMemory {
    /// `pswpin` and `pswpout`, the cgroup's pages swapped in and out.
    #[serde(default)]
    pub pswpin: Option<u64>,
    #[serde(default)]
    pub pswpout: Option<u64>,
    /// `file_dirty` and `file_writeback`, its page cache waiting to be written and being
    /// written.
    #[serde(default)]
    pub file_dirty: Option<u64>,
    #[serde(default)]
    pub file_writeback: Option<u64>,
    /// `workingset_refault_anon`, its anonymous pages read back from swap after reclaim took
    /// them.
    #[serde(default)]
    pub workingset_refault_anon: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnitUsage {
    /// the unit's name, its cgroup's directory under the daemon's slice.
    pub unit: Text,
    pub usage_usec: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CpuBusy {
    pub cpu: u32,
    /// user, nice, system, irq and softirq ticks since boot.
    pub busy_ticks: u64,
    /// the nanoseconds tasks have run on this CPU since boot, from /proc/schedstat; null when the
    /// header's run time is unavailable.
    #[serde(default)]
    pub run_ns: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Process {
    pub pid: u32,
    /// when the process started, in ticks since boot, which tells a reused pid's processes apart.
    pub start_ticks: u64,
    pub ppid: u32,
    /// the owner of `/proc/<pid>`, the process's effective user.
    pub uid: u32,
    pub comm: Comm,
    pub user_ticks: u64,
    pub system_ticks: u64,
    /// the user and system ticks of every child it has waited for, and of what they waited for,
    /// proc(5)'s `cutime` and `cstime`: how a child that starts and ends between two samples is
    /// counted. null in a record before 2.6, which is why it's additive.
    #[serde(default)]
    pub reaped_ticks: Option<u64>,
    /// the cgroup the process was in when it was listed.
    pub cgroup: Placement,
    /// its storage I/O so far; null where /proc/<pid>/io can't be read, as another user's can't,
    /// and in a record before 2.5, which is why it's additive.
    #[serde(default)]
    pub io: Option<ProcessIo>,
}

shikumi_contract::closed_set! {
    /// which of a record's cgroups a process is in, read from /proc/<pid>/cgroup each time the
    /// process is listed, since a process can be moved, as `systemd-run --scope` moves the one it
    /// starts.
    Placement {
        Job = "job": "the job's cgroup or one under it other than a step's, whose CPU its cpu.stat counts",
        JobStep = "job-step": "a job step's cgroup under the job's, or one under that, whose CPU the step's row counts",
        Daemon = "daemon": "a Nix daemon connection's unit or one under it",
        Elsewhere = "elsewhere": "neither, or a cgroup the record doesn't read",
    }
}

impl Process {
    pub fn key(&self) -> ProcessKey {
        ProcessKey {
            pid: self.pid,
            start_ticks: self.start_ticks,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessKey {
    pub pid: u32,
    pub start_ticks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStart {
    /// when the recorder received the line: Lix's internal-json lines carry no time.
    pub at_ns: u64,
    pub id: u64,
    pub derivation: Text,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStop {
    pub at_ns: u64,
    pub id: u64,
}

/// what [`StepMark::PREFIX`] begins on a line of stderr: a job step starting or ending, written by
/// any process in the recorded command's tree, by [`super::Marked`] in Shikumi's own. steps are
/// named intervals that may nest and overlap; an end closes the latest start of the same name
/// still open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepMark {
    pub edge: Edge,
    pub name: Text,
    /// the cgroup of its own a counted step runs in; null for a mark that counts nothing.
    #[serde(default)]
    pub cgroup: Option<StepCgroup>,
    /// what the kernel had yet to write as a flush step started, read just before its flush;
    /// null on every other mark, and in a record before 2.3, which is why it's additive.
    #[serde(default)]
    pub writeback: Option<Writeback>,
}

/// the dirty and under-writeback page cache /proc/meminfo's `Dirty` and `Writeback` lines gave
/// as a flush started, which is what the flush waits on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Writeback {
    Read {
        dirty_bytes: u64,
        writeback_bytes: u64,
    },
    /// /proc/meminfo or its two lines couldn't be read, for the reason given.
    Unread { why: Text },
}

/// what a counted step's mark says of its cgroup. a step's start says where it runs, or why it
/// runs uncounted; its end carries the cgroup's final read, taken once the cgroup was emptied and
/// before it was removed, or why there's none. the directory name ties the two together and to
/// the samples' reads, since a step's name may repeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "kebab-case", deny_unknown_fields)]
pub enum StepCgroup {
    /// the step runs in the job cgroup's child `dir`.
    Made { dir: Text },
    /// `dir`'s `usage_usec` once nothing was left in it.
    Read { dir: Text, usage_usec: u64 },
    /// no row holds the step's CPU, for the reason given: on a start the step ran where its
    /// process was, and on an end, `dir` names the cgroup it ran in.
    Uncounted {
        #[serde(default)]
        dir: Option<Text>,
        reason: Uncounted,
    },
}

/// why a step's CPU isn't on a row of its own: the host fact, or the step's own failure, that
/// kept it from a cgroup of its own or from its final read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "why", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Uncounted {
    /// the recorder has no job cgroup to make the step's cgroup in.
    NoJobCgroup,
    /// the job's cgroup is the root, which every process on the machine shares.
    JobIsRoot,
    /// the step's process is in the cgroup `at`, not the job's cgroup itself: inside another
    /// step's, or somewhere the command moved it.
    OutsideJob { at: Text },
    /// the cgroup filesystem is mounted read-only.
    ReadOnly { error: Text },
    /// this user may not make a cgroup in the job's.
    PermissionDenied { error: Text },
    /// making the step's cgroup failed otherwise.
    MakeFailed { error: Text },
    /// the step's cgroup was made, and moving the step's process into it was refused.
    MoveRefused { error: Text },
    /// at the step's end, the processes in its cgroup couldn't all be moved out, so no read of it
    /// is final.
    NotEmptied { error: Text },
    /// at the step's end, its cgroup's cpu.stat couldn't be read.
    ReadFailed { error: Text },
}

impl std::fmt::Display for Uncounted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoJobCgroup => write!(f, "the record has no job cgroup to make it a cgroup in"),
            Self::JobIsRoot => write!(
                f,
                "the job's cgroup is the root, which every process on the machine shares"
            ),
            Self::OutsideJob { at } => write!(
                f,
                "its process is in {at}, not the job's cgroup itself, so a cgroup of its own \
                 there would take it out of whatever holds it"
            ),
            Self::ReadOnly { error } => write!(f, "the cgroup filesystem is read-only: {error}"),
            Self::PermissionDenied { error } => {
                write!(f, "this user may not make a cgroup in the job's: {error}")
            }
            Self::MakeFailed { error } => write!(f, "making its cgroup failed: {error}"),
            Self::MoveRefused { error } => {
                write!(f, "moving its process into its cgroup was refused: {error}")
            }
            Self::NotEmptied { error } => write!(
                f,
                "its cgroup couldn't be emptied at its end, so no read of it is final: {error}"
            ),
            Self::ReadFailed { error } => write!(
                f,
                "its cgroup's cpu.stat couldn't be read at its end: {error}"
            ),
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "kebab-case")]
pub enum Edge {
    Start,
    End,
}

impl StepMark {
    /// what begins a step line. Nix's internal-json lines begin `@nix `, so neither can be read
    /// as the other.
    pub const PREFIX: &str = "@shikumi-step ";

    /// the mark as the one line a writer prints on stderr, ending in a newline.
    pub fn line(&self) -> String {
        let mut line = Self::PREFIX.to_owned();
        line.push_str(&serde_json::to_string(self).expect("a step mark always serializes"));
        line.push('\n');
        line
    }

    /// the mark `line` is, if it's a step line.
    pub fn parse(line: &[u8]) -> Option<Self> {
        let json = line.strip_prefix(Self::PREFIX.as_bytes())?;
        serde_json::from_slice(json.trim_ascii_end()).ok()
    }
}

/// the step line `shikumi-bench cores mark` prints for a job script, which writes its marks
/// through this rather than spelling the line out itself.
pub fn mark_line(edge: Edge, name: String) -> Result<String, String> {
    let name = Text::new(name).map_err(|e| format!("a step's name {e}"))?;
    Ok(StepMark {
        edge,
        name,
        cgroup: None,
        writeback: None,
    }
    .line())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepLine {
    /// when the recorder received the line.
    pub at_ns: u64,
    pub mark: StepMark,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StderrLine {
    /// when the recorder received the line.
    pub at_ns: u64,
    /// the line without its newline. a byte that isn't UTF-8 is replaced with U+FFFD; Nix's
    /// internal-json is UTF-8 throughout, so its lines come through byte for byte.
    pub text: String,
}

impl StderrLine {
    pub fn of(line: &[u8], at_ns: u64) -> Self {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        Self {
            at_ns,
            text: String::from_utf8_lossy(line).into_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct End {
    pub at_ns: u64,
    pub exit: Exit,
    /// the recorder's own CPU over the run, every thread of it, from `RUSAGE_SELF`. what the
    /// process used before the run is left out: `cargo run` execs the recorder in its own
    /// process, whose resolving and fingerprinting would otherwise be charged to it.
    pub recorder_cpu: CpuTime,
}

/// how the command ended: an exit code, or the signal that ended it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Exit {
    #[serde(deserialize_with = "Option::deserialize")]
    pub code: Option<i32>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub signal: Option<i32>,
}

impl Exit {
    /// the code to exit with in the command's place, 128 and the signal for one a signal ended,
    /// as a shell reports it.
    pub fn code(&self) -> i32 {
        self.code
            .or(self.signal.map(|signal| 128 + signal))
            .unwrap_or(1)
    }
}

impl From<ExitStatus> for Exit {
    fn from(status: ExitStatus) -> Self {
        Self {
            code: status.code(),
            signal: status.signal(),
        }
    }
}

const COMM_CAPACITY: usize = 64;

/// a process's name as its /proc/<pid>/stat gives it, held inline so that sampling a process
/// allocates nothing. a name longer than 64 bytes is cut there, and a byte outside printable
/// ASCII is kept as `?`, so a name always reads back as it was written.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Comm {
    bytes: [u8; COMM_CAPACITY],
    len: u8,
}

impl Comm {
    pub fn new(raw: &[u8]) -> Self {
        let mut bytes = [0; COMM_CAPACITY];
        let len = raw.len().min(COMM_CAPACITY);
        for (to, &from) in bytes.iter_mut().zip(&raw[..len]) {
            *to = if printable(from) { from } else { b'?' };
        }
        Self {
            bytes,
            len: u8::try_from(len).expect("the capacity fits a byte"),
        }
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)])
            .expect("a name holds printable ASCII alone")
    }
}

fn printable(byte: u8) -> bool {
    (b' '..=b'~').contains(&byte)
}

impl std::fmt::Debug for Comm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.as_str())
    }
}

impl Serialize for Comm {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Comm {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() > COMM_CAPACITY || !text.bytes().all(printable) {
            return Err(serde::de::Error::custom(format!(
                "a process name is at most {COMM_CAPACITY} bytes of printable ASCII, not {text:?}"
            )));
        }
        Ok(Self::new(text.as_bytes()))
    }
}

impl JsonSchema for Comm {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Comm".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "string",
            "maxLength": COMM_CAPACITY,
            "pattern": "^[ -~]*$"
        })
    }
}

pub fn cores_schema() -> Schema {
    schemars::schema_for!(Line)
}

/// a record read back, each kind of line in the order it was written.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub header: Header,
    pub samples: Vec<Sample>,
    pub starts: Vec<BuildStart>,
    pub stops: Vec<BuildStop>,
    pub steps: Vec<StepLine>,
    /// the command's stderr, each line with when it came, in the order it came.
    pub stderr: Vec<StderrLine>,
    pub end: End,
}

impl Record {
    /// the record `lines` make, checked: one header, first; one end, last; and samples in the
    /// order they were taken. activity lines are written as they arrive, between samples that may
    /// have been timed earlier, so only the samples' own order is held.
    pub fn from_lines(lines: impl IntoIterator<Item = Line>) -> Result<Self, String> {
        let mut lines = lines.into_iter();
        let Some(Line::Header(header)) = lines.next() else {
            return Err("a record starts with its header line".to_owned());
        };
        if !NS_PER_SECOND.is_multiple_of(header.ticks_per_second.get()) {
            return Err(format!(
                "a tick rate of {} a second doesn't divide a second into whole nanoseconds, \
                 which a reading sums every CPU time in",
                header.ticks_per_second
            ));
        }
        let job_cgroup = matches!(header.job_cgroup, JobCgroupSource::CpuStat { .. });
        let daemon = matches!(header.daemon, DaemonSource::Units { .. });
        let (mut samples, mut starts, mut stops) = (Vec::<Sample>::new(), Vec::new(), Vec::new());
        let mut steps = Vec::new();
        let mut stderr = Vec::new();
        let mut end = None;
        for line in lines {
            if end.is_some() {
                return Err("a record's end line is its last".to_owned());
            }
            match line {
                Line::Header(_) => return Err("a record has one header line".to_owned()),
                Line::Sample(sample) => {
                    if let Some(last) = samples.last()
                        && last.at_ns > sample.at_ns
                    {
                        return Err(format!(
                            "the sample at {} ns comes after one at {} ns",
                            sample.at_ns, last.at_ns
                        ));
                    }
                    if sample.cgroup_usec.is_some() != job_cgroup {
                        return Err(format!(
                            "the sample at {} ns {} the job's cgroup's usage, and the header says \
                             the job's cgroup {} recorded",
                            sample.at_ns,
                            if job_cgroup { "lacks" } else { "carries" },
                            if job_cgroup { "is" } else { "isn't" }
                        ));
                    }
                    if !job_cgroup && !(sample.steps.is_empty() && sample.steps_gone.is_empty()) {
                        return Err(format!(
                            "the sample at {} ns lists step cgroups, and the header says the \
                             job's cgroup isn't recorded",
                            sample.at_ns
                        ));
                    }
                    if !daemon && !(sample.units.is_empty() && sample.units_gone.is_empty()) {
                        return Err(format!(
                            "the sample at {} ns lists daemon units, and the header says the \
                             daemon isn't recorded",
                            sample.at_ns
                        ));
                    }
                    samples.push(sample);
                }
                Line::BuildStart(start) => starts.push(start),
                Line::BuildStop(stop) => stops.push(stop),
                Line::Step(step) => {
                    // a step can only have been counted in a cgroup under the job's.
                    if !job_cgroup
                        && matches!(
                            step.mark.cgroup,
                            Some(StepCgroup::Made { .. } | StepCgroup::Read { .. })
                        )
                    {
                        return Err(format!(
                            "the step mark at {} ns names a step cgroup, and the header says the \
                             job's cgroup isn't recorded",
                            step.at_ns
                        ));
                    }
                    steps.push(step);
                }
                Line::Stderr(line) => stderr.push(line),
                Line::End(line) => end = Some(line),
            }
        }
        let end = end.ok_or("a record ends with its end line")?;
        Ok(Self {
            header,
            samples,
            starts,
            stops,
            steps,
            stderr,
            end,
        })
    }
}

/// reads a record's text, its lines parsed across every core and kept in order.
pub fn read(text: &str) -> Result<Record, String> {
    let lines: Vec<&str> = text.lines().collect();
    let lines = lines
        .par_iter()
        .enumerate()
        .map(|(at, line)| {
            serde_json::from_str::<Line>(line).map_err(|e| format!("line {}: {e}", at + 1))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Record::from_lines(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    // what `cores mark` prints for a job script reads back as the step it names, and a blank
    // name is refused rather than printed.
    #[test]
    fn a_mark_line_for_a_job_script_parses_as_its_step() {
        let line = mark_line(Edge::End, "round 2 flush".to_owned()).unwrap();
        assert_eq!(
            StepMark::parse(line.as_bytes()),
            Some(StepMark {
                edge: Edge::End,
                name: Text::new("round 2 flush").unwrap(),
                cgroup: None,
                writeback: None,
            })
        );
        assert!(mark_line(Edge::Start, "  ".to_owned()).is_err());
    }

    // a flush's start mark carries its writeback on its line and reads back with it, and a mark
    // written before marks carried one reads as carrying none.
    #[test]
    fn a_flush_mark_s_writeback_reads_back_from_its_line() {
        let mark = StepMark {
            edge: Edge::Start,
            name: Text::new("round 2 flush").unwrap(),
            cgroup: None,
            writeback: Some(Writeback::Read {
                dirty_bytes: 67_108_864,
                writeback_bytes: 4096,
            }),
        };
        let line = mark.line();
        assert!(line.contains(r#""dirty_bytes":67108864"#), "{line}");
        assert_eq!(StepMark::parse(line.as_bytes()), Some(mark));
        let older = StepMark::parse(b"@shikumi-step {\"edge\":\"start\",\"name\":\"f\"}\n");
        assert_eq!(older.map(|mark| mark.writeback), Some(None));
    }

    // a record at 2.0, which has no step cgroups, at 2.1, which has no compaction counters, at
    // 2.2, whose flush marks carry no writeback, at 2.3, which keeps no stderr, at 2.4, whose
    // processes and samples carry no I/O, at 2.5, whose processes carry no reaped ticks, at 2.6,
    // whose samples carry no machine memory, at 2.7, whose samples carry no swap and whose step
    // cgroups carry no stall, at 2.8, whose samples carry no block devices, or at 2.9 reads, and
    // one at 1.x, whose processes carry reaped ticks and no cgroup, or at a later minor is
    // refused, naming the version.
    #[test]
    fn only_records_at_2_0_to_2_9_read() {
        let lines = [
            Line::Header(header()),
            Line::End(End {
                at_ns: 9,
                exit: Exit {
                    code: Some(0),
                    signal: None,
                },
                recorder_cpu: CpuTime::default(),
            }),
        ];
        let at = |major: u32, minor: u32| {
            let mut header = serde_json::to_value(&lines[0]).unwrap();
            header["schema_version"] = serde_json::json!({ "major": major, "minor": minor });
            read(&format!("{header}\n{}", text(&lines[1..])))
        };
        assert!(at(2, 0).unwrap().steps.is_empty());
        assert!(at(2, 1).unwrap().steps.is_empty());
        assert!(at(2, 2).unwrap().steps.is_empty());
        assert!(at(2, 3).unwrap().steps.is_empty());
        assert!(at(2, 4).unwrap().stderr.is_empty());
        assert!(at(2, 5).unwrap().samples.is_empty());
        assert!(at(2, 6).unwrap().samples.is_empty());
        assert!(at(2, 7).unwrap().samples.is_empty());
        assert!(at(2, 8).unwrap().samples.is_empty());
        assert!(at(2, 9).unwrap().samples.is_empty());
        // a 2.8 sample has no block devices, and reads as none.
        let mut header = serde_json::to_value(&lines[0]).unwrap();
        header["schema_version"] = serde_json::json!({ "major": 2, "minor": 8 });
        let sample = r#"{"kind":"sample","at_ns":1,"cpus":[],"processes":[],"gone":[],"units":[],"units_gone":[]}"#;
        let read_back = read(&format!("{header}\n{sample}\n{}", text(&lines[1..]))).unwrap();
        assert_eq!(read_back.samples[0].devices, None);
        // a 2.7 sample has no swap, and its step cgroups no stall, and each reads as none.
        let mut header = serde_json::to_value(&lines[0]).unwrap();
        header["schema_version"] = serde_json::json!({ "major": 2, "minor": 7 });
        header["job_cgroup"] = serde_json::json!({ "source": "cpu-stat", "path": "/job" });
        header.as_object_mut().unwrap().remove("delay_accounting");
        let sample = r#"{"kind":"sample","at_ns":1,"cpus":[],"cgroup_usec":5,"processes":[],"gone":[],"units":[],"units_gone":[],"steps":[{"dir":"shikumi-step-1-1-a","usage_usec":5}]}"#;
        let read_back = read(&format!("{header}\n{sample}\n{}", text(&lines[1..]))).unwrap();
        assert_eq!(read_back.samples[0].swap, None);
        assert_eq!(read_back.samples[0].steps[0].io_pressure, None);
        assert_eq!(read_back.header.delay_accounting, None);
        // a 2.6 sample has no machine memory, and reads as none.
        let mut header = serde_json::to_value(&lines[0]).unwrap();
        header["schema_version"] = serde_json::json!({ "major": 2, "minor": 6 });
        let sample = r#"{"kind":"sample","at_ns":1,"cpus":[],"processes":[],"gone":[],"units":[],"units_gone":[]}"#;
        let read_back = read(&format!("{header}\n{sample}\n{}", text(&lines[1..]))).unwrap();
        assert_eq!(read_back.samples[0].memory, None);
        // a 2.0 sample has neither step cgroups nor, without a job cgroup, its usage.
        let mut header = serde_json::to_value(&lines[0]).unwrap();
        header["schema_version"] = serde_json::json!({ "major": 2, "minor": 0 });
        let sample = r#"{"kind":"sample","at_ns":1,"cpus":[],"processes":[],"gone":[],"units":[],"units_gone":[]}"#;
        assert!(read(&format!("{header}\n{sample}\n{}", text(&lines[1..]))).is_ok());
        for minor in 0..=3 {
            assert!(
                at(1, minor).is_err_and(|e| e.contains(&format!("1.{minor}"))),
                "1.{minor} is refused"
            );
        }
        assert!(at(2, 10).is_err_and(|e| e.contains("2.10")));
        assert!(at(3, 0).is_err());
    }

    fn text(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|line| serde_json::to_string(line).unwrap() + "\n")
            .collect()
    }

    // a record reads back as it was written; an unknown field anywhere in a line, or another
    // version, is refused.
    #[test]
    fn a_record_round_trips_and_refuses_unknown_fields_and_versions() {
        let lines = vec![
            Line::Header(header()),
            Line::Sample(Sample {
                at_ns: 5,
                cpus: vec![CpuBusy {
                    cpu: 0,
                    busy_ticks: 9,
                    run_ns: Some(90 * MS),
                }],
                processes: vec![Process {
                    comm: Comm::new(b"a (b) c"),
                    ..process(COMMAND, 1, ME, 3)
                }],
                gone: vec![ProcessKey {
                    pid: 4,
                    start_ticks: 2,
                }],
                compaction: Some(BTreeMap::from([(Compaction::CompactStall, 3)])),
                ..Sample::default()
            }),
            start(1, 3, "zzzz-z"),
            stop(2, 3),
            Line::End(End {
                at_ns: 9,
                exit: Exit {
                    code: None,
                    signal: Some(9),
                },
                recorder_cpu: CpuTime::default(),
            }),
        ];
        let written = text(&lines);
        assert_eq!(read(&written), Record::from_lines(lines.clone()));
        assert!(read(&written).is_ok());

        let mut header = serde_json::to_value(&lines[0]).unwrap();
        header["extra"] = 1.into();
        let refused = read(&format!("{header}\n{}", text(&lines[1..])));
        assert!(
            refused.is_err_and(|e| e.contains("extra")),
            "an unknown field is refused"
        );

        let mut sample = serde_json::to_value(&lines[1]).unwrap();
        sample["processes"][0]["threads"] = 2.into();
        let refused = read(&format!(
            "{}{sample}\n{}",
            text(&lines[..1]),
            text(&lines[2..])
        ));
        assert!(
            refused.is_err_and(|e| e.contains("threads")),
            "a nested unknown field is refused"
        );

        let mut header = serde_json::to_value(&lines[0]).unwrap();
        header["schema_version"]["major"] = 3.into();
        assert!(
            read(&format!("{header}\n{}", text(&lines[1..]))).is_err(),
            "another version is refused"
        );

        let mut missing = serde_json::to_value(&lines[4]).unwrap();
        missing["exit"].as_object_mut().unwrap().remove("code");
        assert!(
            read(&format!("{}{missing}\n", text(&lines[..4]))).is_err(),
            "a null is written, not left out"
        );
    }

    // every kind of line carries each property its variant of the published schema requires, so
    // the schema never refuses a line the recorder writes; the empty and absent cases included.
    #[test]
    fn every_line_carries_each_property_its_schema_requires() {
        let schema = serde_json::to_value(cores_schema()).unwrap();
        let variants = schema["oneOf"].as_array().unwrap();
        let lines = [
            Line::Header(header()),
            Line::Sample(Sample::default()),
            start(1, 2, "zzzz-z"),
            stop(1, 2),
            mark(1, Edge::Start, "plain"),
            counted(1, Edge::End, "counted", final_read("shikumi-step-1-0-a", 1)),
            end_at(1),
        ];
        for line in &lines {
            let written = serde_json::to_value(line).unwrap();
            let kind = written["kind"].as_str().unwrap();
            let variant = variants
                .iter()
                .find(|variant| variant["properties"]["kind"]["const"] == kind)
                .unwrap_or_else(|| panic!("the schema has a {kind} variant"));
            for required in variant["required"].as_array().unwrap() {
                let required = required.as_str().unwrap();
                assert!(
                    written.get(required).is_some(),
                    "a {kind} line leaves out {required}, which its schema requires: {written}"
                );
            }
        }
    }
}
