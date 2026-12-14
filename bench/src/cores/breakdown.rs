//! a record read into rows: the exact totals beside the sampled rows inside them, each total's
//! rows ending in a remainder of its own, the job's steps beside those, and the table they render
//! as. a reading sums in nanoseconds: /proc's ticks are a whole number of nanoseconds each, which
//! reading a record holds, and cpu.stat counts microseconds, so every sum is exact and only
//! rendering rounds.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::num::NonZeroU64;

use shikumi_contract::Text;

use super::*;
use crate::record::CpuTime;

/// how long after a build activity starts its build user's first process may appear for the
/// build to claim that user.
const CLAIM_WINDOW_NS: u64 = 1_000_000_000;

/// how long before a build activity's start line its user's first process may appear for the
/// build to claim it: the line reaches the recorder through a pipe, while the sampler may already
/// have seen the build's first process, up to a sample's stretch before.
const CLAIM_LEAD_NS: u64 = 2 * INTERVAL.as_nanos() as u64;

/// how many parents a process's ancestry is followed through: a pid reused while the old
/// process's children still name it could close a loop.
const PARENT_DEPTH: usize = 1024;

pub const UNATTRIBUTED: &str = "unattributed: build processes no build activity claims";
pub const OTHER: &str = "other processes on the machine, sampled";
pub const REMAINDER: &str = "remainder: machine CPU none of the lines above accounts for";

/// a step's or a line's CPU over the run, in nanoseconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub ns: u64,
    /// the start of the first stretch between two samples it had CPU in, on the monotonic clock.
    pub from_ns: Option<u64>,
    /// the end of the last.
    pub to_ns: u64,
}

impl Usage {
    fn charge(&mut self, ns: u64, from_ns: u64, to_ns: u64) {
        if ns == 0 {
            return;
        }
        self.ns += ns;
        self.from_ns.get_or_insert(from_ns);
        self.to_ns = to_ns;
    }

    pub fn wall_ns(&self) -> u64 {
        self.from_ns.map_or(0, |from| self.to_ns - from)
    }

    /// the cores it kept busy on average over its wall.
    pub fn cores(&self) -> Option<f64> {
        cores(self.ns as f64, self.wall_ns())
    }
}

pub(super) fn cores(cpu_ns: f64, wall_ns: u64) -> Option<f64> {
    (wall_ns > 0).then(|| cpu_ns / wall_ns as f64)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub usage: Usage,
}

/// one bucket of the run's time: the machine's busy nanoseconds and each step's that had any, by
/// step index, in index order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bucket {
    pub machine: u64,
    pub steps: Vec<(usize, u64)>,
}

/// a record broken down, every CPU time in nanoseconds. the machine's busy time is the job's
/// cgroup's exact total, the daemon connections' exact totals, the command's processes moved out
/// of its cgroup, the other processes, and `remainder`; each exact total holds sampled rows and a
/// remainder of its own. where the record has no total for the job, the command's tree, the
/// recorder and the other processes in its cgroup stand in its place, and where it has no daemon
/// units, the builds' rows and `unattributed` stand in theirs.
#[derive(Debug, Clone, PartialEq)]
pub struct Breakdown {
    /// from the first sample to the last.
    pub wall_ns: u64,
    /// the machine's busy time from `machine_source`.
    pub machine: u64,
    pub machine_source: MachineSource,
    /// the machine's busy time from /proc/stat's busy fields, which the kernel counts by sampling
    /// each CPU at its timer tick: beside `machine` for comparison, and `machine` itself where the
    /// record has no run time.
    pub tick_sampled: u64,
    /// the command's process tree first, its processes in the job's cgroup alone where the record
    /// has one, then each build that claimed its user, in the order the builds started.
    pub steps: Vec<Step>,
    /// the command's tree's row by program, most CPU first, adding up to it.
    pub programs: Vec<Program>,
    /// each stretch between two samples, with the command's CPU and the machine's busy time in
    /// it, which [`Breakdown::spans`] charges a trace's windows from.
    stretches: Vec<Stretch>,
    /// the recorder's own process, sampled.
    pub recorder: Usage,
    pub job: Exact<JobTotal>,
    /// processes in the job's cgroup outside the command's tree and the recorder, sampled.
    pub cgroup_other: Usage,
    pub daemon: Exact<DaemonTotal>,
    pub unattributed: Usage,
    /// processes of the command's tree listed outside the job's cgroup, sampled.
    pub moved_out: Usage,
    /// processes in neither the job's cgroup nor a daemon unit, and not running as a build user,
    /// sampled.
    pub other: Usage,
    /// `machine` less everything beside it: what a process no sample saw used outside the job's
    /// cgroup and the daemon's units, what one used before its first sample or after its last,
    /// and, with schedstat's run time, the interrupts that land while a task runs, which its run
    /// time counts and the task's own time doesn't. interrupts that land while a CPU is idle
    /// aren't in schedstat's run time, so they're in no line at all. from /proc/stat's busy
    /// instead, it can go negative, since the kernel's tick sampling can miss runs that the
    /// processes' own times count.
    pub remainder: i128,
    /// build activities that claimed no user: none appeared after them, or several did.
    pub unclaimed_builds: usize,
    pub bucket_ns: NonZeroU64,
    pub buckets: Vec<Bucket>,
    pub recorder_cpu: CpuTime,
    /// from the command's start to the end line.
    pub run_wall_ns: u64,
    /// the job's own steps, by start, outside the rows above: they nest and overlap.
    pub job_steps: Vec<JobStep>,
    /// the job's steps that ran in cgroups of their own under the job's, rows inside its total,
    /// in the order they started.
    pub cgroup_steps: Vec<CgroupStep>,
    /// the steps whose CPU no row of their own holds, each with why.
    pub uncounted_steps: Vec<UncountedStep>,
    /// the counted steps that ended before the first sample, whose CPU is outside every total.
    pub early_steps: Vec<String>,
}

/// a job step that ran in a cgroup of its own under the job's, whose CPU its row holds exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CgroupStep {
    /// its mark's name, or its cgroup's directory name if no mark named it.
    pub name: String,
    pub dir: String,
    /// its row's index among every row's, which its buckets go by.
    pub row: usize,
    /// its cgroup's CPU from its usage at the first sample, or from zero if it was made later, to
    /// its final read, over the wall from its start mark to its end mark.
    pub usage: Usage,
    /// false for a step whose final read never came, whose CPU ends at its last sampled read.
    pub read_at_end: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncountedStep {
    pub name: String,
    pub reason: Uncounted,
}

/// an exact total a record read, or why it has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exact<T> {
    Read(T),
    NotRecorded(String),
}

/// the job's cgroup's exact CPU over the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTotal {
    pub path: String,
    pub ns: u64,
    /// `ns` less the step cgroups' rows, and the command's tree's row, the recorder's and the
    /// cgroup's other processes', which count only processes listed outside the step cgroups:
    /// what processes too short-lived for a sample, and processes before their first sample, used
    /// in the cgroup outside every step's. the cgroup is read around every read inside it, so
    /// only a process's ticks being truncated where its run time isn't, under a tick each, or a
    /// process whose CPU since its last listing is charged where it was listed after moving into
    /// or out of a step's cgroup, can take it below zero.
    pub remainder: i128,
}

/// the Nix daemon's connection units' exact CPU over the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonTotal {
    /// the units whose client was a process of the command's tree at a sample the unit was live
    /// in, and their CPU: from a unit's first read if it was live at the first sample, from zero
    /// if it opened later, to its last read.
    pub job_units: usize,
    pub job_ns: u64,
    /// every other unit, those whose names don't parse among them, and their CPU, counted alike.
    pub other_units: usize,
    pub other_ns: u64,
    /// `job_ns` less the builds' rows and `unattributed`: the daemon's own work for the job,
    /// less the build processes of other connections the build users can't tell apart, so it's
    /// signed.
    pub remainder: i128,
    /// the job's units that closed between two reads, and the wall from each one's last read to
    /// the sample that found it gone, summed: what they used in that wall is in no line.
    pub closed_unread: usize,
    pub unread_wall_ns: u64,
    /// the units whose names don't parse, each with why.
    pub unparsed: Vec<String>,
}

/// one job step of a record: a start mark paired with its end, and what ran inside it. a stretch
/// between two samples that the step covers part of is counted for that part, so its CPU is an
/// estimate where it isn't whole stretches, unlike the exact rows.
#[derive(Debug, Clone, PartialEq)]
pub struct JobStep {
    pub name: String,
    pub from_ns: u64,
    pub to_ns: u64,
    /// false for a step whose end never came, which ends at the record's end.
    pub ended: bool,
    /// how many steps enclose it.
    pub depth: usize,
    /// the recorded command's process tree's CPU inside it, in nanoseconds.
    pub command_ns: f64,
    /// the machine's busy time inside it, in nanoseconds.
    pub machine_ns: f64,
    /// what a flush step's start mark said the kernel had yet to write; none for any other step.
    pub writeback: Option<Writeback>,
    /// the step cgroup its start mark says it runs in; none for a step that runs uncounted, or
    /// that marks no cgroup.
    pub cgroup: Option<Text>,
}

/// where a breakdown's machine busy time comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineSource {
    /// each CPU's run time from /proc/schedstat, which counts the runs the processes count, but
    /// only as each task leaves its CPU, so a bucket can be lumpy while totals hold.
    RunTime,
    /// /proc/stat's tick-sampled busy, since the record has no run time, for the reason given.
    TickSampled(String),
}

impl MachineSource {
    fn of(header: &Header) -> Self {
        match &header.run_time {
            RunTimeSource::Schedstat { .. } => Self::RunTime,
            RunTimeSource::Unavailable { why } => Self::TickSampled(why.to_string()),
        }
    }
}

impl JobStep {
    pub fn wall_ns(&self) -> u64 {
        self.to_ns - self.from_ns
    }
}

/// one stretch between two samples: when it was and the nanoseconds it held, for the job steps.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stretch {
    from: u64,
    to: u64,
    command: u64,
    machine: u64,
}

/// one build activity, its stop paired with its start by id, and the user and live span it
/// claimed.
struct Build<'a> {
    start: u64,
    stop: u64,
    derivation: &'a Text,
    claim: Option<(u32, Span)>,
}

/// a stretch a user had live processes in, from the sample that first saw one to the sample that
/// saw its last gone, or the record's end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    from: u64,
    to: u64,
}

#[derive(Debug, Clone, Copy)]
struct Claim {
    start: u64,
    stop: u64,
    step: usize,
}

/// one program's CPU in the command's tree, in its own processes and in the children they reaped
/// that no sample listed, which the reaped ticks are all that counts of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub name: String,
    pub own_ns: u64,
    pub reaped_ns: u64,
}

#[derive(Clone, Copy)]
struct Tracked {
    ticks: u64,
    /// what it had reaped from its children at its last sample; none in a record before 2.6.
    reaped: Option<u64>,
    ppid: u32,
}

/// a daemon connection unit as a reading follows it.
struct Unit {
    /// the usage it counts from: its first read if it was live at the first sample, else zero.
    from_usec: u64,
    last_usec: u64,
    live: bool,
    job: bool,
    client: Result<u32, String>,
}

enum Owner {
    Step(usize),
    Unattributed,
    Recorder,
    CgroupOther,
    MovedOut,
    Other,
    /// a process in a daemon unit not running as a build user, which the unit's total holds.
    Daemon,
    /// a process in a step's cgroup, which the step's row holds.
    InStep,
}

/// breaks `record` down by step, with cores busy over time in buckets `bucket_ns` wide. a
/// process's CPU over a stretch between two samples is the growth of its user and system
/// ticks between them, charged at the later one. a process first seen mid-run counts from its
/// first sample: what it used before that is in an exact total or a remainder, not its row.
pub fn breakdown(record: &Record, bucket_ns: NonZeroU64) -> Breakdown {
    let header = &record.header;
    let excluded = |uid: u32| uid == header.uid || uid == 0;
    let mut builds = builds(record);
    let build_uids = claim(&mut builds, &spans(record, excluded));
    let mut steps = vec![Step {
        name: header.command.join(" "),
        usage: Usage::default(),
    }];
    let mut claims: HashMap<u32, Vec<Claim>> = HashMap::new();
    for build in &builds {
        if let Some((uid, span)) = build.claim {
            claims.entry(uid).or_default().push(Claim {
                start: span.from,
                stop: span.to,
                step: steps.len(),
            });
            steps.push(Step {
                name: build.derivation.to_string(),
                usage: Usage::default(),
            });
        }
    }
    let cgroup_recorded = matches!(header.job_cgroup, JobCgroupSource::CpuStat { .. });
    let t0 = record.samples.first().map_or(0, |sample| sample.at_ns);
    let source = MachineSource::of(header);
    let tick_ns = NS_PER_SECOND / header.ticks_per_second.get();
    let mut buckets = Buckets::new(t0, bucket_ns, steps.len());
    let mut recorder = Usage::default();
    let mut cgroup_other = Usage::default();
    let mut unattributed = Usage::default();
    let mut moved_out = Usage::default();
    let mut other = Usage::default();
    let (mut machine, mut tick_sampled) = (0u64, 0u64);
    let mut state: HashMap<ProcessKey, Tracked> = HashMap::new();
    let mut by_pid: HashMap<u32, ProcessKey> = HashMap::new();
    let mut units: HashMap<&str, Unit> = HashMap::new();
    // the live units no process of the command's tree has been found to have opened yet.
    let mut waiting: Vec<&str> = Vec::new();
    let (mut closed_unread, mut unread_wall_ns) = (0usize, 0u64);
    let mut deltas = Vec::new();
    let mut reaped_deltas = Vec::new();
    let mut gone_children: HashMap<u32, u64> = HashMap::new();
    let mut gone_parents: Vec<(u32, u32)> = Vec::new();
    let mut programs: HashMap<&str, (u64, u64)> = HashMap::new();
    let mut stretches = Vec::with_capacity(record.samples.len());
    let mut followed = Followed::of(record, steps.len());
    buckets.widen(followed.rows());
    let mut previous: Option<&Sample> = None;
    for sample in &record.samples {
        // what each parent's sampled children that went since the last sample were last seen
        // using, which its reaped ticks hold too, so only the rest is charged to it below.
        gone_children.clear();
        gone_parents.clear();
        for gone in &sample.gone {
            if let Some(was) = state.remove(gone) {
                *gone_children.entry(was.ppid).or_default() += was.ticks + was.reaped.unwrap_or(0);
                gone_parents.push((gone.pid, was.ppid));
            }
            if by_pid.get(&gone.pid) == Some(gone) {
                by_pid.remove(&gone.pid);
            }
        }
        // a gone process's own parent reaped its whole final total, which holds what it reaped
        // from its gone children after its last sample, so their listed ticks carry up to that
        // parent's subtraction too, however deep the gone chain.
        let mut moved = true;
        while moved {
            moved = false;
            for &(pid, ppid) in &gone_parents {
                if let Some(carried) = gone_children.remove(&pid) {
                    *gone_children.entry(ppid).or_default() += carried;
                    moved = true;
                }
            }
        }
        deltas.clear();
        reaped_deltas.clear();
        for process in &sample.processes {
            let ticks = process.user_ticks + process.system_ticks;
            let was = state.get(&process.key()).copied();
            // a child that started and ended between two samples was never listed: its CPU
            // reaches the record only as the growth of its parent's reaped ticks.
            // a process the first sample didn't list started during the run, since every sample
            // lists every process, so all it has used is the run's; the first sample's are where
            // the run began.
            let born = was.is_none() && previous.is_some();
            let reaped_before = match was {
                Some(was) => was.reaped,
                None if born => Some(0),
                None => None,
            };
            let reaped = match (reaped_before, process.reaped_ticks) {
                (Some(before), Some(now)) => now
                    .saturating_sub(before)
                    .saturating_sub(gone_children.get(&process.pid).copied().unwrap_or(0)),
                _ => 0,
            } * tick_ns;
            let own = match was {
                Some(was) => ticks.saturating_sub(was.ticks) * tick_ns,
                None if born => ticks * tick_ns,
                None => 0,
            };
            deltas.push(own + reaped);
            reaped_deltas.push(reaped);
            state.insert(
                process.key(),
                Tracked {
                    ticks,
                    reaped: process.reaped_ticks,
                    ppid: process.ppid,
                },
            );
            by_pid.insert(process.pid, process.key());
        }
        for gone in &sample.units_gone {
            if let Some(unit) = units.get_mut(gone.as_str())
                && unit.live
            {
                unit.live = false;
                if unit.job {
                    closed_unread += 1;
                    unread_wall_ns += previous.map_or(0, |before| sample.at_ns - before.at_ns);
                }
            }
        }
        for read in &sample.units {
            let name = read.unit.as_str();
            match units.entry(name) {
                Entry::Occupied(mut entry) => {
                    let unit = entry.get_mut();
                    if !unit.live && !unit.job {
                        waiting.push(name);
                    }
                    unit.last_usec = read.usage_usec;
                    unit.live = true;
                }
                Entry::Vacant(entry) => {
                    entry.insert(Unit {
                        from_usec: if previous.is_none() {
                            read.usage_usec
                        } else {
                            0
                        },
                        last_usec: read.usage_usec,
                        live: true,
                        job: false,
                        client: unit_client_pid(name),
                    });
                    waiting.push(name);
                }
            }
        }
        waiting.retain(|name| {
            let unit = units.get_mut(name).expect("a waiting unit is followed");
            if !unit.live {
                return false;
            }
            unit.job = unit
                .client
                .as_ref()
                .is_ok_and(|&pid| in_tree(pid, header.child_pid, &by_pid, &state));
            !unit.job
        });
        followed.sample(sample, previous.is_none(), &mut buckets);
        let Some(before) = previous.replace(sample) else {
            continue;
        };
        let (from, to) = (before.at_ns, sample.at_ns);
        let ticked = busy_between(&before.cpus, &sample.cpus) * tick_ns;
        let spent = match source {
            MachineSource::RunTime => run_between(&before.cpus, &sample.cpus),
            MachineSource::TickSampled(_) => ticked,
        };
        machine += spent;
        tick_sampled += ticked;
        buckets.machine(to, spent);
        let command_before = steps[0].usage.ns;
        for ((process, &ns), &reaped) in sample.processes.iter().zip(&deltas).zip(&reaped_deltas) {
            if ns == 0 {
                continue;
            }
            let tree = || in_tree(process.pid, header.child_pid, &by_pid, &state);
            let owner = if build_uids.contains(&process.uid) {
                claims
                    .get(&process.uid)
                    .and_then(|claims| claimed(claims, from, to))
                    .map_or(Owner::Unattributed, Owner::Step)
            } else if process.cgroup == Placement::Daemon {
                Owner::Daemon
            } else if process.cgroup == Placement::JobStep {
                Owner::InStep
            } else if process.cgroup == Placement::Job || !cgroup_recorded {
                if tree() {
                    Owner::Step(0)
                } else if process.pid == header.recorder_pid {
                    Owner::Recorder
                } else if cgroup_recorded {
                    Owner::CgroupOther
                } else {
                    Owner::Other
                }
            } else if tree() {
                Owner::MovedOut
            } else {
                Owner::Other
            };
            match owner {
                Owner::Step(step) => {
                    steps[step].usage.charge(ns, from, to);
                    buckets.step(to, step, ns);
                    if step == 0 {
                        let program = programs.entry(process.comm.as_str()).or_insert((0, 0));
                        program.0 += ns - reaped;
                        program.1 += reaped;
                    }
                }
                Owner::Unattributed => unattributed.charge(ns, from, to),
                Owner::Recorder => recorder.charge(ns, from, to),
                Owner::CgroupOther => cgroup_other.charge(ns, from, to),
                Owner::MovedOut => moved_out.charge(ns, from, to),
                Owner::Other => other.charge(ns, from, to),
                Owner::Daemon | Owner::InStep => {}
            }
        }
        stretches.push(Stretch {
            from,
            to,
            command: steps[0].usage.ns - command_before,
            machine: spent,
        });
    }
    let (cgroup_steps, early_steps) =
        followed.finish(previous.map(|last| last.at_ns), &mut buckets);
    let in_cgroup = steps[0].usage.ns
        + recorder.ns
        + cgroup_other.ns
        + cgroup_steps.iter().map(|step| step.usage.ns).sum::<u64>();
    let job = match &header.job_cgroup {
        JobCgroupSource::CpuStat { path } => {
            let usec = |sample: Option<&Sample>| sample.and_then(|s| s.cgroup_usec).unwrap_or(0);
            let ns =
                usec(record.samples.last()).saturating_sub(usec(record.samples.first())) * 1000;
            Exact::Read(JobTotal {
                path: path.to_string(),
                ns,
                remainder: i128::from(ns) - i128::from(in_cgroup),
            })
        }
        JobCgroupSource::Unavailable { why } => Exact::NotRecorded(why.to_string()),
    };
    let built = steps[1..].iter().map(|step| step.usage.ns).sum::<u64>() + unattributed.ns;
    let daemon = match &header.daemon {
        DaemonSource::Units { .. } => {
            let mut total = DaemonTotal {
                job_units: 0,
                job_ns: 0,
                other_units: 0,
                other_ns: 0,
                remainder: 0,
                closed_unread,
                unread_wall_ns,
                unparsed: Vec::new(),
            };
            let mut named: Vec<(&&str, &Unit)> = units.iter().collect();
            named.sort_unstable_by_key(|(name, _)| **name);
            for (_, unit) in named {
                let ns = unit.last_usec.saturating_sub(unit.from_usec) * 1000;
                if unit.job {
                    total.job_units += 1;
                    total.job_ns += ns;
                } else {
                    total.other_units += 1;
                    total.other_ns += ns;
                }
                if let Err(why) = &unit.client {
                    total.unparsed.push(why.clone());
                }
            }
            total.remainder = i128::from(total.job_ns) - i128::from(built);
            Exact::Read(total)
        }
        DaemonSource::Unavailable { why } => Exact::NotRecorded(why.to_string()),
    };
    let job_side = match &job {
        Exact::Read(total) => total.ns,
        Exact::NotRecorded(_) => in_cgroup,
    };
    let daemon_side = match &daemon {
        Exact::Read(total) => total.job_ns + total.other_ns,
        Exact::NotRecorded(_) => built,
    };
    let beside = i128::from(job_side) + i128::from(daemon_side) + i128::from(moved_out.ns);
    let mut programs: Vec<Program> = programs
        .into_iter()
        .map(|(name, (own_ns, reaped_ns))| Program {
            name: name.to_owned(),
            own_ns,
            reaped_ns,
        })
        .collect();
    programs.sort_by(|a, b| {
        (b.own_ns + b.reaped_ns)
            .cmp(&(a.own_ns + a.reaped_ns))
            .then_with(|| a.name.cmp(&b.name))
    });
    Breakdown {
        wall_ns: previous.map_or(0, |last| last.at_ns - t0),
        machine,
        machine_source: source,
        tick_sampled,
        steps,
        programs,
        recorder,
        job,
        cgroup_other,
        daemon,
        unattributed,
        moved_out,
        other,
        remainder: i128::from(machine) - beside - i128::from(other.ns),
        unclaimed_builds: builds.iter().filter(|build| build.claim.is_none()).count(),
        bucket_ns,
        buckets: buckets.finish(),
        recorder_cpu: record.end.recorder_cpu,
        run_wall_ns: record.end.at_ns.saturating_sub(header.started_at_ns),
        job_steps: job_steps(record, &stretches),
        stretches,
        cgroup_steps,
        uncounted_steps: followed.uncounted,
        early_steps,
    }
}

/// the record's step cgroups as a reading follows them: what their marks say, and their reads
/// sample by sample, each read's growth going to the bucket of the sample it came in and a final
/// read's growth past the last sampled one to the bucket of the first sample after it.
struct Followed<'a> {
    steps: Vec<Follow<'a>>,
    by_dir: HashMap<&'a str, usize>,
    /// the steps with a final read, by when it came, and how many of them are settled.
    reads: Vec<usize>,
    settled: usize,
    uncounted: Vec<UncountedStep>,
    rows: usize,
}

#[derive(Debug, Default)]
struct Follow<'a> {
    name: Option<&'a str>,
    dir: &'a str,
    made_ns: Option<u64>,
    /// when its final read came, and the read.
    read: Option<(u64, u64)>,
    /// its end said it's uncounted, so no row holds it.
    failed: bool,
    /// it ended before the first sample, outside every total.
    early: bool,
    from_usec: u64,
    seen_usec: u64,
    first_ns: Option<u64>,
    last_ns: u64,
    row: usize,
    /// its final read's growth is in the buckets, and no later read is.
    settled: bool,
}

impl<'a> Followed<'a> {
    /// every step cgroup `record`'s marks or samples name, its rows numbered from `first_row`.
    fn of(record: &'a Record, first_row: usize) -> Self {
        let mut followed = Self {
            steps: Vec::new(),
            by_dir: HashMap::new(),
            reads: Vec::new(),
            settled: 0,
            uncounted: Vec::new(),
            rows: 0,
        };
        let mut marks: Vec<&StepLine> = record.steps.iter().collect();
        // a stable sort, so marks received in the same nanosecond keep the order they came in.
        marks.sort_by_key(|line| line.at_ns);
        for line in marks {
            let name = line.mark.name.as_str();
            match &line.mark.cgroup {
                None => {}
                Some(StepCgroup::Made { dir }) => {
                    let step = followed.follow(dir.as_str());
                    step.name = Some(name);
                    step.made_ns = Some(line.at_ns);
                }
                Some(StepCgroup::Read { dir, usage_usec }) => {
                    let step = followed.follow(dir.as_str());
                    step.name.get_or_insert(name);
                    step.read = Some((line.at_ns, *usage_usec));
                }
                Some(StepCgroup::Uncounted { dir, reason }) => {
                    if let Some(dir) = dir {
                        followed.follow(dir.as_str()).failed = true;
                    }
                    followed.uncounted.push(UncountedStep {
                        name: name.to_owned(),
                        reason: reason.clone(),
                    });
                }
            }
        }
        for sample in &record.samples {
            for read in &sample.steps {
                followed.follow(read.dir.as_str());
            }
        }
        let mut row = first_row;
        for step in followed.steps.iter_mut().filter(|step| !step.failed) {
            step.row = row;
            row += 1;
        }
        followed.rows = row - first_row;
        followed.reads = (0..followed.steps.len())
            .filter(|&at| !followed.steps[at].failed && followed.steps[at].read.is_some())
            .collect();
        followed
            .reads
            .sort_by_key(|&at| followed.steps[at].read.map(|(at_ns, _)| at_ns));
        followed
    }

    fn follow(&mut self, dir: &'a str) -> &mut Follow<'a> {
        let at = *self.by_dir.entry(dir).or_insert_with(|| {
            self.steps.push(Follow {
                dir,
                ..Follow::default()
            });
            self.steps.len() - 1
        });
        &mut self.steps[at]
    }

    /// how many rows the steps take.
    fn rows(&self) -> usize {
        self.rows
    }

    /// takes in one sample's reads. the first sample's are where each step's row counts from.
    fn sample(&mut self, sample: &Sample, first: bool, buckets: &mut Buckets) {
        for read in &sample.steps {
            let Some(&at) = self.by_dir.get(read.dir.as_str()) else {
                continue;
            };
            let step = &mut self.steps[at];
            step.first_ns.get_or_insert(sample.at_ns);
            step.last_ns = sample.at_ns;
            if step.settled {
                continue;
            }
            if first {
                step.from_usec = read.usage_usec;
            } else if !step.failed {
                buckets.step(
                    sample.at_ns,
                    step.row,
                    read.usage_usec.saturating_sub(step.seen_usec) * 1000,
                );
            }
            step.seen_usec = step.seen_usec.max(read.usage_usec);
        }
        while let Some(&at) = self.reads.get(self.settled) {
            let step = &mut self.steps[at];
            let (read_ns, usage_usec) = step.read.expect("a step with a final read is in reads");
            if read_ns > sample.at_ns {
                break;
            }
            if first && step.first_ns.is_none() {
                step.early = true;
            } else {
                buckets.step(
                    sample.at_ns,
                    step.row,
                    usage_usec.saturating_sub(step.seen_usec) * 1000,
                );
            }
            step.settled = true;
            self.settled += 1;
        }
    }

    /// the steps' rows, every final read past the last sample settled at it, and the names of
    /// the steps that ended before the first sample.
    fn finish(
        &mut self,
        last_ns: Option<u64>,
        buckets: &mut Buckets,
    ) -> (Vec<CgroupStep>, Vec<String>) {
        if let Some(last_ns) = last_ns {
            for &at in &self.reads[self.settled..] {
                let step = &mut self.steps[at];
                let (_, usage_usec) = step.read.expect("a step with a final read is in reads");
                buckets.step(
                    last_ns,
                    step.row,
                    usage_usec.saturating_sub(step.seen_usec) * 1000,
                );
                step.settled = true;
            }
            self.settled = self.reads.len();
        }
        let mut rows = Vec::new();
        let mut early = Vec::new();
        for step in &self.steps {
            let name = step.name.unwrap_or(step.dir).to_owned();
            if step.failed {
                continue;
            }
            if step.early {
                early.push(name);
                continue;
            }
            let (to_ns, usec) = step.read.unwrap_or((step.last_ns, step.seen_usec));
            let from_ns = step.made_ns.or(step.first_ns).unwrap_or(to_ns);
            rows.push(CgroupStep {
                name,
                dir: step.dir.to_owned(),
                row: step.row,
                usage: Usage {
                    ns: usec.saturating_sub(step.from_usec) * 1000,
                    from_ns: Some(from_ns.min(to_ns)),
                    to_ns,
                },
                read_at_end: step.read.is_some(),
            });
        }
        (rows, early)
    }
}

/// the record's step marks paired into steps, each with the ticks of the stretches inside it.
fn job_steps(record: &Record, stretches: &[Stretch]) -> Vec<JobStep> {
    let mut steps = paired(record);
    charge(&mut steps, stretches);
    steps
}

/// gives each of `steps` the share of every stretch its window covers, a stretch's CPU spread
/// evenly over its time, since a sample says no more of when inside it the CPU was spent.
fn charge(steps: &mut [JobStep], stretches: &[Stretch]) {
    for step in steps {
        let first = stretches.partition_point(|stretch| stretch.to <= step.from_ns);
        for stretch in stretches[first..]
            .iter()
            .take_while(|stretch| stretch.from < step.to_ns)
        {
            let covered = stretch.to.min(step.to_ns) - stretch.from.max(step.from_ns);
            let share = covered as f64 / (stretch.to - stretch.from).max(1) as f64;
            step.command_ns += stretch.command as f64 * share;
            step.machine_ns += stretch.machine as f64 * share;
        }
    }
}

/// a trace's build-wide spans, each a window named by its step on the machine's monotonic clock,
/// in the order they started. a unit's spans are left out: they overlap, and the unit's process is
/// the command's own.
pub fn windows(lines: &[shikumi_trace::Line]) -> Vec<(String, u64, u64)> {
    let mut origin = 0;
    let mut windows = Vec::new();
    for line in lines {
        match line {
            shikumi_trace::Line::Header(header) => origin = header.started_at_monotonic_ns,
            shikumi_trace::Line::Span(span) if span.unit().is_none() => windows.push((
                span.step().as_str().to_owned(),
                origin + span.start_ns(),
                origin + span.end_ns(),
            )),
            _ => {}
        }
    }
    windows.sort_by_key(|&(_, from, _)| from);
    windows
}

/// the trace's windows against the command's CPU, as [`Breakdown::spans`] reads them.
pub fn render_spans(breakdown: &Breakdown, windows: &[(String, u64, u64)]) -> String {
    let (steps, uncovered) = breakdown.spans(windows);
    let mut text = String::from(
        "\nthe trace's build-wide spans, each with the command's CPU inside it:\n    wall s        CPU s   cores  span\n",
    );
    for step in &steps {
        let wall = step.to_ns - step.from_ns;
        writeln!(
            text,
            "{:>10} {:>12} {:>7}  {}",
            seconds(i128::from(wall)),
            seconds(step.command_ns as i128),
            cores_text(cores(step.command_ns, wall)),
            step.name
        )
        .unwrap();
    }
    writeln!(
        text,
        "{:>10} {:>12} {:>7}  remainder: the command's CPU no span covers",
        "",
        seconds(uncovered as i128),
        ""
    )
    .unwrap();
    text
}

impl Breakdown {
    /// the build-wide spans of a trace the recorded command wrote, each a window of `name` from
    /// `from_ns` to `to_ns` on the machine's monotonic clock, with the command's CPU and the
    /// machine's busy time inside it, and the command's CPU no window covers. the windows don't
    /// overlap, as a registry's steps run one after another.
    pub fn spans(&self, windows: &[(String, u64, u64)]) -> (Vec<JobStep>, f64) {
        let mut steps: Vec<JobStep> = windows
            .iter()
            .map(|(name, from_ns, to_ns)| JobStep {
                name: name.clone(),
                from_ns: *from_ns,
                to_ns: *to_ns,
                ended: true,
                depth: 0,
                command_ns: 0.0,
                machine_ns: 0.0,
                writeback: None,
                cgroup: None,
            })
            .collect();
        charge(&mut steps, &self.stretches);
        let covered: f64 = steps.iter().map(|step| step.command_ns).sum();
        let command: u64 = self.stretches.iter().map(|stretch| stretch.command).sum();
        (steps, command as f64 - covered)
    }
}

/// the record's step marks paired into steps by start, each step's depth set, before any ticks
/// are counted inside them.
pub(super) fn paired(record: &Record) -> Vec<JobStep> {
    let mut marks: Vec<&StepLine> = record.steps.iter().collect();
    // a stable sort, so marks received in the same nanosecond keep the order they came in.
    marks.sort_by_key(|line| line.at_ns);
    let mut open: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut steps: Vec<JobStep> = Vec::new();
    for line in marks {
        let name = line.mark.name.as_str();
        match line.mark.edge {
            Edge::Start => {
                open.entry(name).or_default().push(steps.len());
                steps.push(JobStep {
                    name: name.to_owned(),
                    from_ns: line.at_ns,
                    to_ns: record.end.at_ns.max(line.at_ns),
                    ended: false,
                    depth: 0,
                    command_ns: 0.0,
                    machine_ns: 0.0,
                    writeback: line.mark.writeback.clone(),
                    cgroup: match &line.mark.cgroup {
                        Some(StepCgroup::Made { dir }) => Some(dir.clone()),
                        _ => None,
                    },
                });
            }
            // an end with no start open is a mark from before the record began, and says nothing.
            Edge::End => {
                if let Some(index) = open.get_mut(name).and_then(Vec::pop) {
                    steps[index].to_ns = line.at_ns;
                    steps[index].ended = true;
                }
            }
        }
    }
    // a longer step that starts with a shorter one encloses it, so it comes first.
    steps.sort_by_key(|step| (step.from_ns, std::cmp::Reverse(step.to_ns)));
    let mut enclosing: Vec<u64> = Vec::new();
    for step in &mut steps {
        while enclosing.last().is_some_and(|&to| to <= step.from_ns) {
            enclosing.pop();
        }
        step.depth = enclosing.len();
        enclosing.push(step.to_ns);
    }
    steps
}

/// the record's build activities in the order they started, each stopped at the first stop of
/// its id at or after its start, or at the record's end if none came.
fn builds(record: &Record) -> Vec<Build<'_>> {
    let mut stops: HashMap<u64, Vec<u64>> = HashMap::new();
    for stop in &record.stops {
        stops.entry(stop.id).or_default().push(stop.at_ns);
    }
    for times in stops.values_mut() {
        times.sort_unstable();
    }
    let mut starts: Vec<&BuildStart> = record.starts.iter().collect();
    starts.sort_by_key(|start| (start.at_ns, start.id));
    starts
        .into_iter()
        .map(|start| {
            let stop = stops.get(&start.id).and_then(|times| {
                times
                    .get(times.partition_point(|&at| at < start.at_ns))
                    .copied()
            });
            Build {
                start: start.at_ns,
                stop: stop.unwrap_or(record.end.at_ns),
                derivation: &start.derivation,
                claim: None,
            }
        })
        .collect()
}

/// for each user `excluded` passes over, the spans it had live processes in. Nix gives a build a
/// build user of its own for as long as it runs and ends the user's processes with it, so a build
/// user's span is one build's run, give or take a sample at each end.
fn spans(record: &Record, excluded: impl Fn(u32) -> bool) -> BTreeMap<u32, Vec<Span>> {
    let mut live: HashMap<ProcessKey, u32> = HashMap::new();
    let mut count: HashMap<u32, usize> = HashMap::new();
    let mut open: HashMap<u32, u64> = HashMap::new();
    let mut spans: BTreeMap<u32, Vec<Span>> = BTreeMap::new();
    let mut close = |uid: u32, to: u64, open: &mut HashMap<u32, u64>| {
        if let Some(from) = open.remove(&uid) {
            spans.entry(uid).or_default().push(Span { from, to });
        }
    };
    for sample in &record.samples {
        // an exit is applied before an arrival, so a user whose last process ended in the same
        // stretch as a new one started closes one span and opens the next.
        for gone in &sample.gone {
            if let Some(uid) = live.remove(gone) {
                let now = count.entry(uid).or_default();
                *now -= 1;
                if *now == 0 {
                    close(uid, sample.at_ns, &mut open);
                }
            }
        }
        for process in &sample.processes {
            let previous = live.insert(process.key(), process.uid);
            if previous == Some(process.uid) {
                continue;
            }
            if let Some(uid) = previous {
                let now = count.entry(uid).or_default();
                *now -= 1;
                if *now == 0 {
                    close(uid, sample.at_ns, &mut open);
                }
            }
            let now = count.entry(process.uid).or_default();
            *now += 1;
            if *now == 1 && !excluded(process.uid) {
                open.insert(process.uid, sample.at_ns);
            }
        }
    }
    let users: Vec<u32> = open.keys().copied().collect();
    for uid in users {
        close(uid, record.end.at_ns, &mut open);
    }
    spans
}

/// how far a build user's span may end from its build's stop for the build to claim it: the stop
/// line reaches the recorder through a pipe, and the sampler sees the last process gone up to a
/// sample after it exits.
const CLAIM_END_NS: u64 = 2 * INTERVAL.as_nanos() as u64;

/// gives each build the one user span that starts from [`CLAIM_LEAD_NS`] before its start to
/// [`CLAIM_WINDOW_NS`] after it and ends within [`CLAIM_END_NS`] of its stop. builds start in
/// bursts and Nix reuses a few build users, so a span is matched at both ends: builds that start
/// together end apart. a build with no such span, or several, claims none, and so does every build
/// that could claim a span another could too. returns every user with a span that starts near any
/// build's start, whose processes no claim covers are unattributed rather than other processes.
fn claim(builds: &mut [Build<'_>], spans: &BTreeMap<u32, Vec<Span>>) -> BTreeSet<u32> {
    let mut build_uids = BTreeSet::new();
    let mut wanted: HashMap<(u32, u64), usize> = HashMap::new();
    let mut candidates = Vec::new();
    for build in builds.iter_mut() {
        let opens = build.start.saturating_sub(CLAIM_LEAD_NS);
        let starts = opens..=build.start.saturating_add(CLAIM_WINDOW_NS);
        candidates.clear();
        for (&uid, spans) in spans {
            let first = spans.partition_point(|span| span.from < opens);
            for span in spans[first..]
                .iter()
                .take_while(|span| starts.contains(&span.from))
            {
                build_uids.insert(uid);
                if span.to.abs_diff(build.stop) <= CLAIM_END_NS {
                    candidates.push((uid, *span));
                }
            }
        }
        build.claim = match candidates.as_slice() {
            [one] => Some(*one),
            _ => None,
        };
        if let Some((uid, span)) = build.claim {
            *wanted.entry((uid, span.from)).or_default() += 1;
        }
    }
    for build in builds.iter_mut() {
        if build
            .claim
            .is_some_and(|(uid, span)| wanted.get(&(uid, span.from)).copied().unwrap_or(0) > 1)
        {
            build.claim = None;
        }
    }
    build_uids
}

/// the step of the claim in `claims`, in start order, whose run overlaps the stretch from
/// `from` to `to`: the latest-starting one, should two.
fn claimed(claims: &[Claim], from: u64, to: u64) -> Option<usize> {
    let at = claims.partition_point(|claim| claim.start <= to);
    let claim = claims.get(at.checked_sub(1)?)?;
    (claim.stop > from).then_some(claim.step)
}

fn in_tree(
    pid: u32,
    root: u32,
    by_pid: &HashMap<u32, ProcessKey>,
    state: &HashMap<ProcessKey, Tracked>,
) -> bool {
    let mut at = pid;
    for _ in 0..PARENT_DEPTH {
        if at == root {
            return true;
        }
        let Some(tracked) = by_pid.get(&at).and_then(|key| state.get(key)) else {
            return false;
        };
        at = tracked.ppid;
    }
    false
}

/// the busy ticks every CPU listed in both samples gained between them.
fn busy_between(before: &[CpuBusy], after: &[CpuBusy]) -> u64 {
    gained(before, after, |cpu| Some(cpu.busy_ticks))
}

/// the run time every CPU with one in both samples gained between them.
fn run_between(before: &[CpuBusy], after: &[CpuBusy]) -> u64 {
    gained(before, after, |cpu| cpu.run_ns)
}

fn gained(before: &[CpuBusy], after: &[CpuBusy], count: impl Fn(&CpuBusy) -> Option<u64>) -> u64 {
    after
        .iter()
        .filter_map(|now| {
            let then = before
                .binary_search_by_key(&now.cpu, |cpu| cpu.cpu)
                .ok()
                .map(|at| &before[at])?;
            Some(count(now)?.saturating_sub(count(then)?))
        })
        .sum()
}

/// buckets filled in time order: a stretch goes to the bucket its end falls in, and each bucket
/// is finished before the next starts, so only the current one is held per step.
struct Buckets {
    t0: u64,
    width: NonZeroU64,
    done: Vec<Bucket>,
    machine: u64,
    current: Vec<u64>,
    touched: Vec<usize>,
    charged: bool,
}

impl Buckets {
    fn new(t0: u64, width: NonZeroU64, steps: usize) -> Self {
        Self {
            t0,
            width,
            done: Vec::new(),
            machine: 0,
            current: vec![0; steps],
            touched: Vec::new(),
            charged: false,
        }
    }

    fn advance(&mut self, to_ns: u64) {
        let index = (to_ns - self.t0) / self.width.get();
        while (self.done.len() as u64) < index {
            self.flush();
        }
        self.charged = true;
    }

    fn machine(&mut self, to_ns: u64, ns: u64) {
        self.advance(to_ns);
        self.machine += ns;
    }

    /// `rows` more steps, numbered after those it has.
    fn widen(&mut self, rows: usize) {
        self.current.resize(self.current.len() + rows, 0);
    }

    fn step(&mut self, to_ns: u64, step: usize, ns: u64) {
        if ns == 0 {
            return;
        }
        self.advance(to_ns);
        if self.current[step] == 0 {
            self.touched.push(step);
        }
        self.current[step] += ns;
    }

    fn flush(&mut self) {
        self.touched.sort_unstable();
        let steps = self
            .touched
            .drain(..)
            .map(|step| (step, std::mem::take(&mut self.current[step])))
            .collect();
        self.done.push(Bucket {
            machine: std::mem::take(&mut self.machine),
            steps,
        });
    }

    fn finish(mut self) -> Vec<Bucket> {
        if self.charged {
            self.flush();
        }
        self.done
    }
}

/// `ns` as seconds to the millisecond, rounded half away from zero. the rows' sum is exact in
/// nanoseconds; this rounding is the text's alone.
pub(super) fn seconds(ns: i128) -> String {
    let sign = if ns < 0 { "-" } else { "" };
    let ms = (ns.abs() + 500_000) / 1_000_000;
    format!("{sign}{}.{:03}", ms / 1000, ms % 1000)
}

fn wall(ns: u64) -> String {
    format!("{:.2}", ns as f64 / 1e9)
}

pub(super) fn cores_text(cores: Option<f64>) -> String {
    cores.map_or_else(|| "-".to_owned(), |cores| format!("{cores:.2}"))
}

/// the machine line's name, which says where its time comes from.
fn machine_name(source: &MachineSource) -> String {
    match source {
        MachineSource::RunTime => "machine: each CPU's run time, from /proc/schedstat".to_owned(),
        MachineSource::TickSampled(why) => format!(
            "machine: the kernel's tick-sampled busy, from /proc/stat, since the record has no \
             run time: {why}"
        ),
    }
}

/// the breakdown's table of rows, written a row at a time.
struct Table {
    text: String,
    /// the breakdown's wall, which an exact total's row spans.
    wall_ns: u64,
}

impl Table {
    fn row(
        &mut self,
        label: &str,
        wall_text: &str,
        ns: i128,
        cores: &str,
        depth: usize,
        name: &str,
    ) {
        writeln!(
            self.text,
            "{label:>5} {wall_text:>10} {:>12} {cores:>7}  {}{name}",
            seconds(ns),
            "  ".repeat(depth)
        )
        .unwrap();
    }

    fn usage(&mut self, label: &str, usage: &Usage, depth: usize, name: &str) {
        self.row(
            label,
            &wall(usage.wall_ns()),
            i128::from(usage.ns),
            &cores_text(usage.cores()),
            depth,
            name,
        );
    }

    fn total(&mut self, ns: u64, name: &str) {
        self.row(
            "",
            &wall(self.wall_ns),
            i128::from(ns),
            &cores_text(cores(ns as f64, self.wall_ns)),
            0,
            name,
        );
    }

    fn remainder(&mut self, ns: i128, depth: usize, name: &str) {
        self.row("", "", ns, "", depth, name);
    }
}

/// the breakdown as text: the table of rows, cores busy over time, the recorder's own cost, and
/// the flushes beside what each had to write.
/// a row's name is indented under the exact total it's part of, and every total's rows end in its
/// own remainder.
pub fn render(breakdown: &Breakdown) -> String {
    let mut table = Table {
        text: String::new(),
        wall_ns: breakdown.wall_ns,
    };
    let mut notes = String::new();
    let inner = match &breakdown.job {
        Exact::Read(total) => {
            table.total(
                total.ns,
                &format!("the job's cgroup, {}: exact, from its cpu.stat", total.path),
            );
            1
        }
        Exact::NotRecorded(why) => {
            writeln!(
                notes,
                "the job's cgroup isn't recorded, so the rows it would hold stand in its place: \
                 {why}"
            )
            .unwrap();
            0
        }
    };
    let command = &breakdown.steps[0];
    let tree = if breakdown.cgroup_steps.is_empty() {
        "the command's process tree, sampled"
    } else {
        "the command's process tree outside its steps' cgroups, sampled"
    };
    table.usage(
        "#1",
        &command.usage,
        inner,
        &format!("{}: {tree}", command.name),
    );
    for program in &breakdown.programs {
        table.remainder(
            i128::from(program.own_ns),
            inner + 1,
            &format!("{}: its own processes", program.name),
        );
        if program.reaped_ns > 0 {
            table.remainder(
                i128::from(program.reaped_ns),
                inner + 1,
                &format!(
                    "{}'s children no sample listed, from its reaped ticks",
                    program.name
                ),
            );
        }
    }
    table.usage("", &breakdown.recorder, inner, "the recorder, sampled");
    if let Exact::Read(total) = &breakdown.job {
        table.usage(
            "",
            &breakdown.cgroup_other,
            1,
            "other processes in the job's cgroup, sampled",
        );
        for step in &breakdown.cgroup_steps {
            let read = if step.read_at_end {
                "exact, from its final read"
            } else {
                "from its last sampled read, since its final read never came"
            };
            table.usage(
                &format!("#{}", step.row + 1),
                &step.usage,
                1,
                &format!("{}: its own cgroup {}, {read}", step.name, step.dir),
            );
        }
        table.remainder(
            total.remainder,
            1,
            "remainder: the cgroup's CPU no step's cgroup or sampled process accounts for",
        );
    }
    for step in &breakdown.uncounted_steps {
        writeln!(
            notes,
            "the step {} has no row of its own, so its CPU is in what holds the cgroup it ran in: \
             {}",
            step.name, step.reason
        )
        .unwrap();
    }
    if !breakdown.early_steps.is_empty() {
        writeln!(
            notes,
            "{} counted steps ended before the first sample, so their CPU is outside every total: \
             {}",
            breakdown.early_steps.len(),
            breakdown.early_steps.join(", ")
        )
        .unwrap();
    }
    let inner = match &breakdown.daemon {
        Exact::Read(total) => {
            table.total(
                total.job_ns,
                &format!(
                    "the daemon's connections from the command's tree, {} units: exact, from each \
                     one's cpu.stat",
                    total.job_units
                ),
            );
            1
        }
        Exact::NotRecorded(why) => {
            writeln!(
                notes,
                "the Nix daemon's connections aren't recorded, so the builds' rows stand in their \
                 place: {why}"
            )
            .unwrap();
            0
        }
    };
    for (index, step) in breakdown.steps.iter().enumerate().skip(1) {
        table.usage(&format!("#{}", index + 1), &step.usage, inner, &step.name);
    }
    table.usage("", &breakdown.unattributed, inner, UNATTRIBUTED);
    if let Exact::Read(total) = &breakdown.daemon {
        table.remainder(
            total.remainder,
            1,
            "remainder: the connections' CPU no sampled build accounts for, the daemon's own \
             work less other connections' builds the build users can't tell apart, so signed",
        );
        table.total(
            total.other_ns,
            &format!(
                "the daemon's other connections, {} units: exact, from each one's cpu.stat",
                total.other_units
            ),
        );
        if total.closed_unread > 0 {
            writeln!(
                notes,
                "{} of the command's connection units closed between two reads; what each used \
                 from its last read to its close is in no line, over {} s of wall summed",
                total.closed_unread,
                wall(total.unread_wall_ns)
            )
            .unwrap();
        }
        for why in &total.unparsed {
            writeln!(
                notes,
                "a unit's name doesn't give its client, so it's with the other connections: {why}"
            )
            .unwrap();
        }
    }
    if matches!(breakdown.job, Exact::Read(_)) {
        table.usage(
            "",
            &breakdown.moved_out,
            0,
            "the command's processes outside its cgroup, sampled",
        );
    }
    table.usage("", &breakdown.other, 0, OTHER);
    table.remainder(breakdown.remainder, 0, REMAINDER);
    table.total(breakdown.machine, &machine_name(&breakdown.machine_source));
    if breakdown.machine_source == MachineSource::RunTime {
        table.total(
            breakdown.tick_sampled,
            "beside it, not in the sum: the kernel's tick-sampled busy, from /proc/stat",
        );
    }
    let mut text = format!(
        "{:>5} {:>10} {:>12} {:>7}  step\n{}",
        "", "wall s", "CPU s", "cores", table.text
    );
    if !notes.is_empty() {
        write!(text, "\n{notes}").unwrap();
    }
    if breakdown.unclaimed_builds > 0 {
        writeln!(
            text,
            "\n{} build activities claimed no build user, so their processes are unattributed",
            breakdown.unclaimed_builds
        )
        .unwrap();
    }
    if !breakdown.job_steps.is_empty() {
        writeln!(
            text,
            "\njob steps, from the marks on the command's stderr: they nest and overlap, so they \
             aren't part of the sum above, and a sample stretch a step covers part of counts for \
             that part; the two cores columns are the command's and the machine's cores busy\n\
             {:>10} {:>11} {:>11} {:>9} {:>9}  step",
            "wall s", "command s", "machine s", "cores", "cores"
        )
        .unwrap();
        for step in &breakdown.job_steps {
            let wall_ns = step.wall_ns();
            writeln!(
                text,
                "{:>10} {:>11.2} {:>11.2} {:>9} {:>9}  {}{}{}",
                wall(wall_ns),
                step.command_ns / 1e9,
                step.machine_ns / 1e9,
                cores_text(cores(step.command_ns, wall_ns)),
                cores_text(cores(step.machine_ns, wall_ns)),
                "  ".repeat(step.depth),
                step.name,
                if step.ended { "" } else { " (never ended)" }
            )
            .unwrap();
        }
    }
    let width = breakdown.bucket_ns.get();
    writeln!(
        text,
        "\ncores busy over time, by {} ms bucket from the first sample: the machine's, then each \
         step's by its row number",
        width / 1_000_000
    )
    .unwrap();
    for (index, bucket) in breakdown.buckets.iter().enumerate() {
        let busy = |ns: u64| cores_text(cores(ns as f64, width));
        write!(
            text,
            "{:>9} s  machine {}",
            wall(index as u64 * width),
            busy(bucket.machine)
        )
        .unwrap();
        for &(step, ns) in &bucket.steps {
            write!(text, "  #{} {}", step + 1, busy(ns)).unwrap();
        }
        text.push('\n');
    }
    if breakdown.machine_source == MachineSource::RunTime {
        text.push_str(
            "schedstat counts a task's run as it leaves its CPU, so a bucket's machine figure can \
             be lumpy while the totals hold\n",
        );
    }
    let recorder = breakdown.recorder_cpu.user_ns + breakdown.recorder_cpu.system_ns;
    writeln!(
        text,
        "\nrecorder: {:.3} CPU s over the run's {} s, {} cores; what it was sampled using is the \
         recorder's row",
        recorder as f64 / 1e9,
        wall(breakdown.run_wall_ns),
        cores_text(cores(recorder as f64, breakdown.run_wall_ns)),
    )
    .unwrap();
    text.push_str(&render_flushes(&flushes(&breakdown.job_steps)));
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    // a job's steps nest, overlap and repeat a name: each comes back with its wall, its depth,
    // and the command's and the machine's ticks inside it, a stretch it covers half of counted
    // half; a step whose end never came ends with the record.
    #[test]
    fn nested_job_steps_come_back_with_their_wall_and_cpu() {
        let mut plan = Plan::new(21);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 4);
        plan.process(process(500, 1, ME, 0), 0, None, 0, |_| 1);
        for line in [
            mark(0, Edge::Start, "job"),
            mark(200, Edge::Start, "flush"),
            mark(300, Edge::End, "flush"),
            mark(500, Edge::Start, "round 0"),
            mark(700, Edge::Start, "row"),
            mark(1050, Edge::End, "row"),
            mark(1500, Edge::End, "round 0"),
            mark(1600, Edge::Start, "flush"),
            mark(1700, Edge::End, "flush"),
            mark(1800, Edge::Start, "tail"),
            mark(2000, Edge::End, "job"),
        ] {
            plan.line(line);
        }
        let breakdown = breakdown(&plan.record(), SECOND);
        let got: Vec<(&str, u64, u64, bool, usize, f64, f64)> = breakdown
            .job_steps
            .iter()
            .map(|step| {
                (
                    step.name.as_str(),
                    step.from_ns / MS,
                    step.to_ns / MS,
                    step.ended,
                    step.depth,
                    step.command_ns / TICK_NS as f64,
                    step.machine_ns / TICK_NS as f64,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("job", 0, 2000, true, 0, 80.0, 100.0),
                ("flush", 200, 300, true, 1, 4.0, 5.0),
                ("round 0", 500, 1500, true, 1, 40.0, 50.0),
                ("row", 700, 1050, true, 2, 14.0, 17.5),
                ("flush", 1600, 1700, true, 1, 4.0, 5.0),
                ("tail", 1800, 2100, false, 1, 8.0, 10.0),
            ]
        );
        assert_eq!(breakdown.job_steps[3].wall_ns(), 350 * MS);
        let text = render(&breakdown);
        assert!(text.contains("job steps"), "{text}");
        assert!(text.contains("tail (never ended)"), "{text}");
    }

    // two builds on two build users, the command's own tree two deep, a process of the
    // recording user outside that tree, and unsampled CPU: each comes back as planted, and the
    // rows add up to the machine's busy ticks with the unsampled CPU as the remainder.
    #[test]
    fn planted_steps_come_back_and_add_up_to_the_machine() {
        let mut plan = Plan::new(21);
        plan.process(process(1, 0, 0, 0), 0, None, 0, |_| 0);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 1);
        plan.process(process(101, COMMAND, ME, 0), 5, None, 0, |at| {
            if (6..=10).contains(&at) { 2 } else { 0 }
        });
        plan.process(process(500, 1, ME, 0), 0, None, 0, |at| u64::from(at == 10));
        // build a on 30001: seen at 300 ms with 5 ticks spent since the sample before, which are
        // its own, then 10 a stretch to 1100 ms, gone at 1200 ms as its stop arrives.
        plan.process(process(200, 1, 30001, 0), 3, Some(12), 5, |at| {
            if at <= 11 { 10 } else { 0 }
        });
        // build b on 30002, starting after a's window closed: 20 a stretch from 1400 to 1800 ms.
        plan.process(process(300, 1, 30002, 0), 14, Some(19), 0, |at| {
            if at <= 18 { 20 } else { 0 }
        });
        for at in 1..21 {
            plan.unsampled[at] += 1;
        }
        plan.line(start(150, 7, "aaaa-a"));
        plan.line(stop(1200, 7));
        plan.line(start(1300, 8, "bbbb-b"));
        plan.line(stop(1900, 8));
        let record = plan.record();
        let breakdown = breakdown(&record, SECOND);

        let names: Vec<&str> = breakdown.steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "nix flake check",
                "/nix/store/aaaa-a.drv",
                "/nix/store/bbbb-b.drv"
            ]
        );
        let usage = |step: usize| breakdown.steps[step].usage;
        assert_eq!(
            usage(0),
            Usage {
                ns: 30 * TICK_NS,
                from_ns: Some(0),
                to_ns: 2000 * MS
            }
        );
        assert_eq!(
            usage(1),
            Usage {
                ns: 85 * TICK_NS,
                from_ns: Some(200 * MS),
                to_ns: 1100 * MS
            }
        );
        assert_eq!(
            usage(2),
            Usage {
                ns: 80 * TICK_NS,
                from_ns: Some(1400 * MS),
                to_ns: 1800 * MS
            }
        );
        assert!((usage(0).cores().unwrap() - 0.15).abs() < 1e-12);
        assert!((usage(1).cores().unwrap() - 85.0 / 90.0).abs() < 1e-12);
        assert_eq!(usage(2).cores(), Some(2.0));
        assert_eq!(breakdown.unattributed.ns / TICK_NS, 0);
        assert_eq!(breakdown.other.ns / TICK_NS, 1);
        assert_eq!(breakdown.unclaimed_builds, 0);
        assert_eq!(
            breakdown.remainder,
            i128::from(20 * TICK_NS),
            "the unsampled ticks are the remainder"
        );
        assert_eq!(breakdown.machine, (30 + 85 + 80 + 1 + 20) * TICK_NS);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        assert_eq!(breakdown.wall_ns, 2000 * MS);

        // the buckets hold the same ticks as the rows, split at each second.
        assert_eq!(breakdown.buckets.len(), 3);
        for step in 0..3 {
            let bucketed: u64 = breakdown
                .buckets
                .iter()
                .flat_map(|bucket| &bucket.steps)
                .filter(|(at, _)| *at == step)
                .map(|(_, ticks)| ticks)
                .sum();
            assert_eq!(bucketed, usage(step).ns, "step {step}'s buckets");
        }
        let machine: u64 = breakdown.buckets.iter().map(|bucket| bucket.machine).sum();
        assert_eq!(machine, breakdown.machine);
        // the command's 9 ticks and its grandchild's 8 before the first second, and a's 65.
        assert_eq!(
            breakdown.buckets[0].steps,
            [(0, 17 * TICK_NS), (1, 65 * TICK_NS)]
        );

        let text = render(&breakdown);
        assert!(
            text.contains("#2       0.90        0.850    0.94  /nix/store/aaaa-a.drv"),
            "{text}"
        );
        assert!(text.contains(UNATTRIBUTED) && text.contains(OTHER) && text.contains(REMAINDER));
        assert!(
            text.contains("       0.200"),
            "the remainder renders exactly:\n{text}"
        );
        assert_eq!(render(&breakdown), text, "rendering is deterministic");
    }

    // two builds start within a second of each other and two new build users appear in both
    // their windows: neither build claims one, and both users' CPU is unattributed.
    #[test]
    fn two_new_users_in_one_window_are_a_tie() {
        let mut plan = Plan::new(12);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 0);
        plan.process(process(200, 1, 30001, 0), 4, Some(9), 0, |at| {
            if at <= 8 { 10 } else { 0 }
        });
        plan.process(process(300, 1, 30002, 0), 5, Some(10), 0, |at| {
            if at <= 9 { 10 } else { 0 }
        });
        plan.line(start(100, 1, "xxxx-x"));
        plan.line(start(300, 2, "yyyy-y"));
        plan.line(stop(900, 1));
        plan.line(stop(1000, 2));
        let breakdown = breakdown(&plan.record(), SECOND);
        assert_eq!(breakdown.steps.len(), 1, "neither build is a step");
        assert_eq!(breakdown.steps[0].usage.ns / TICK_NS, 0);
        assert_eq!(breakdown.unattributed.ns / TICK_NS, 80);
        assert_eq!(breakdown.unclaimed_builds, 2);
        assert_eq!(breakdown.other.ns / TICK_NS, 0);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
    }

    // three builds that start within 10 ms of each other on three new users, as a gate's clippy,
    // nextest and binaries do, each claim the user whose last process went with its own stop.
    #[test]
    fn builds_starting_together_claim_the_users_that_end_with_them() {
        let mut plan = Plan::new(22);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 0);
        plan.process(process(201, 1, 30001, 0), 3, Some(10), 0, |_| 10);
        plan.process(process(202, 1, 30011, 0), 3, Some(15), 0, |_| 10);
        plan.process(process(203, 1, 30012, 0), 3, Some(20), 0, |_| 10);
        plan.line(start(300, 1, "aaaa-clippy"));
        plan.line(start(305, 2, "bbbb-nextest"));
        plan.line(start(310, 3, "cccc-binaries"));
        plan.line(stop(990, 1));
        plan.line(stop(1490, 2));
        plan.line(stop(1990, 3));
        let breakdown = breakdown(&plan.record(), SECOND);
        assert_eq!(breakdown.unclaimed_builds, 0, "{breakdown:?}");
        assert_eq!(breakdown.unattributed.ns / TICK_NS, 0);
        let by_name: BTreeMap<&str, u64> = breakdown
            .steps
            .iter()
            .map(|step| (step.name.as_str(), step.usage.ns / TICK_NS))
            .collect();
        assert_eq!(by_name.get("/nix/store/aaaa-clippy.drv"), Some(&60));
        assert_eq!(by_name.get("/nix/store/bbbb-nextest.drv"), Some(&110));
        assert_eq!(by_name.get("/nix/store/cccc-binaries.drv"), Some(&160));
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
    }

    // a burst of short builds on two build users reused one after another: each build claims the
    // span that starts with it and ends with its stop, so none is lost to a tie.
    #[test]
    fn a_burst_of_builds_reusing_two_users_claims_each_span() {
        let mut plan = Plan::new(30);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 0);
        plan.process(process(211, 1, 30010, 0), 10, Some(12), 0, |_| 5);
        plan.process(process(212, 1, 30011, 0), 10, Some(16), 0, |_| 5);
        plan.process(process(213, 1, 30010, 0), 20, Some(22), 0, |_| 5);
        plan.process(process(214, 1, 30011, 0), 20, Some(26), 0, |_| 5);
        plan.line(start(1000, 1, "aaaa-lint-pipes"));
        plan.line(start(1010, 2, "bbbb-links"));
        plan.line(start(1990, 3, "cccc-lint-spawns"));
        plan.line(start(2000, 4, "dddd-docs-history"));
        plan.line(stop(1150, 1));
        plan.line(stop(1580, 2));
        plan.line(stop(2140, 3));
        plan.line(stop(2580, 4));
        let breakdown = breakdown(&plan.record(), SECOND);
        assert_eq!(breakdown.unclaimed_builds, 0, "{breakdown:?}");
        assert_eq!(breakdown.unattributed.ns / TICK_NS, 0);
        let ticks: Vec<u64> = breakdown.steps[1..]
            .iter()
            .map(|step| step.usage.ns / TICK_NS)
            .collect();
        assert_eq!(ticks, [5, 25, 5, 25]);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
    }

    // a build user's first process sampled 50 ms before the build's start line reached the
    // recorder still belongs to that build, not to the unattributed line.
    #[test]
    fn a_build_user_seen_just_before_its_start_line_is_claimed() {
        let mut plan = Plan::new(10);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 0);
        plan.process(process(200, 1, 30001, 0), 3, Some(8), 0, |_| 10);
        plan.line(start(350, 1, "xxxx-x"));
        plan.line(stop(800, 1));
        let breakdown = breakdown(&plan.record(), SECOND);
        assert_eq!(breakdown.unattributed.ns / TICK_NS, 0, "{breakdown:?}");
        assert_eq!(breakdown.unclaimed_builds, 0);
        let built: u64 = breakdown
            .steps
            .iter()
            .map(|step| step.usage.ns / TICK_NS)
            .sum();
        assert_eq!(built, 40);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
    }

    // a trace's windows get the command's CPU of the stretches they cover, a stretch they cover
    // part of in proportion, and what no window covers comes back as its own remainder: 2 ticks a
    // stretch, a window over two whole stretches and one over half of one.
    #[test]
    fn a_trace_s_windows_get_the_command_s_cpu_inside_them() {
        let mut plan = Plan::new(11);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 2);
        let breakdown = breakdown(&plan.record(), SECOND);
        let windows = [
            ("keyed-stage".to_owned(), 100 * MS, 300 * MS),
            ("keyed-register".to_owned(), 500 * MS, 550 * MS),
        ];
        let (steps, uncovered) = breakdown.spans(&windows);
        let ticks: Vec<u64> = steps
            .iter()
            .map(|step| (step.command_ns / TICK_NS as f64).round() as u64)
            .collect();
        assert_eq!(ticks, [4, 1]);
        assert_eq!((uncovered / TICK_NS as f64).round() as u64, 20 - 4 - 1);
        let text = render_spans(&breakdown, &windows);
        assert!(
            text.contains("keyed-stage") && text.contains("no span covers"),
            "{text}"
        );
    }

    // a listed child its parent reaps after the parent's last sample, both gone at once: the
    // grandparent's reaped ticks grow by the parent's whole total, the child's included, so the
    // child's listed ticks are taken off it beside the parent's, and counted once.
    #[test]
    fn a_child_reaped_after_its_parent_s_last_sample_is_counted_once() {
        let mut plan = Plan::new(11);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 1);
        plan.process(process(150, COMMAND, ME, 0), 1, Some(6), 0, |_| 2);
        plan.process(process(160, 150, ME, 0), 1, Some(6), 0, |_| 2);
        let mut record = plan.record();
        for sample in &mut record.samples[6..] {
            for process in &mut sample.processes {
                if process.pid == COMMAND {
                    process.reaped_ticks = Some(8 + 8);
                }
            }
        }
        let breakdown = breakdown(&record, SECOND);
        assert_eq!(breakdown.steps[0].usage.ns / TICK_NS, 10 + 8 + 8);
    }

    // a process of the command's tree first seen mid-run with 50 ticks already spent: every
    // sample lists every process, so it started after the sample before, and the 50 are the
    // command's, in the stretch that ends at its first sample, as everything it spends after.
    #[test]
    fn a_process_first_seen_mid_run_counts_from_the_sample_before() {
        let mut plan = Plan::new(11);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 0);
        plan.process(process(150, COMMAND, ME, 0), 5, None, 50, |at| {
            if at >= 6 { 3 } else { 0 }
        });
        let breakdown = breakdown(&plan.record(), SECOND);
        assert_eq!(breakdown.steps[0].usage.ns / TICK_NS, 65);
        assert_eq!(breakdown.steps[0].usage.from_ns, Some(400 * MS));
        assert_eq!(breakdown.remainder, 0);
        assert_eq!(breakdown.machine, 65 * TICK_NS);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
    }

    // the cause a real record showed: a task moving between CPUs in short runs ran for longer
    // than the CPUs' tick-sampled busy counted, so the busy fields fell short of what the
    // processes reported and the remainder went negative. the run time from /proc/schedstat
    // counts every run, so the machine is the processes' 100 ticks and the 10 planted unsampled,
    // the 40 the busy fields missed included, and the remainder is the 10 unsampled alone.
    #[test]
    fn run_time_covers_what_the_tick_sampled_busy_misses() {
        let mut plan = Plan::new(11).with_run_time();
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 10);
        for at in 1..11 {
            plan.missed[at] = 4;
            plan.unsampled[at] = 1;
        }
        let breakdown = breakdown(&plan.record(), SECOND);
        assert_eq!(breakdown.remainder, i128::from(10 * TICK_NS));
        assert_eq!(breakdown.machine, 110 * TICK_NS);
        assert_eq!(breakdown.machine_source, MachineSource::RunTime);
        assert_eq!(
            breakdown.tick_sampled,
            70 * TICK_NS,
            "the busy fields' 70 stay beside it"
        );
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        let text = render(&breakdown);
        assert!(
            text.contains("machine: each CPU's run time, from /proc/schedstat"),
            "{text}"
        );
        assert!(
            text.contains("the kernel's tick-sampled busy, from /proc/stat"),
            "{text}"
        );
        assert!(
            text.contains("can be lumpy while the totals hold"),
            "{text}"
        );
    }

    // a record from a machine without /proc/schedstat at the version this reads takes the busy
    // fields, and its machine line names why.
    #[test]
    fn a_record_without_run_time_falls_back_to_the_busy_fields_and_says_so() {
        let mut plan = Plan::new(6);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 3);
        let mut record = plan.record();
        let before = breakdown(&record, SECOND);
        assert!(matches!(
            &before.machine_source,
            MachineSource::TickSampled(why) if why.contains("can't be read: planted")
        ));
        assert_eq!(before.machine, 15 * TICK_NS);
        assert_eq!(before.machine, before.tick_sampled);
        assert!(render(&before).contains("since the record has no run time"));
        record.header.run_time = RunTimeSource::Unavailable {
            why: Text::new("/proc/schedstat is at version 16, and this reads version 17").unwrap(),
        };
        let text = render(&breakdown(&record, SECOND));
        assert!(text.contains("at version 16"), "{text}");
        assert!(!text.contains("lumpy"), "{text}");
    }

    // a unit opened by a process of the command's tree counts for the job, from its first read
    // when it was live at the first sample and from zero when it opened later; one opened by a
    // process outside the tree is the daemon's other connections'.
    #[test]
    fn a_unit_opened_by_the_command_s_tree_counts_for_the_job_and_another_does_not() {
        let (early, late, stranger) = (
            "nix-daemon@1-2-150_3-1000.service",
            "nix-daemon@4-5-160_6-1000.service",
            "nix-daemon@7-8-777_9-1000.service",
        );
        let sample = |at_ms: u64, processes: Vec<Process>, units: Vec<UnitUsage>| {
            Line::Sample(Sample {
                at_ns: at_ms * MS,
                cpus: busy(0),
                processes,
                units,
                ..Sample::default()
            })
        };
        let lines = vec![
            Line::Header(with_daemon(header())),
            sample(
                0,
                vec![
                    process(COMMAND, 1, ME, 0),
                    process(150, COMMAND, ME, 0),
                    process(777, 1, ME, 0),
                ],
                vec![unit(early, 1000), unit(stranger, 500)],
            ),
            sample(
                100,
                Vec::new(),
                vec![unit(early, 3000), unit(stranger, 2500)],
            ),
            sample(
                200,
                vec![process(160, COMMAND, ME, 0)],
                vec![unit(late, 400)],
            ),
            sample(300, Vec::new(), vec![unit(late, 900), unit(early, 4000)]),
            end_at(300),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(daemon) = &breakdown.daemon else {
            panic!("the daemon is recorded: {breakdown:?}");
        };
        assert_eq!(
            (daemon.job_units, daemon.job_ns),
            (2, (3000 + 900) * 1000),
            "{daemon:?}"
        );
        assert_eq!((daemon.other_units, daemon.other_ns), (1, 2000 * 1000));
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        let text = render(&breakdown);
        assert!(
            text.contains("the daemon's connections from the command's tree, 2 units"),
            "{text}"
        );
    }

    // a unit of the job's that closes between two reads keeps its last read, and the reading
    // names the gap: one unit, from its last read at 100 ms to the sample at 200 ms.
    #[test]
    fn a_unit_that_closes_between_reads_keeps_its_last_read_and_names_the_gap() {
        let name = "nix-daemon@1-2-150_3-1000.service";
        let lines = vec![
            Line::Header(with_daemon(header())),
            Line::Sample(Sample {
                cpus: busy(0),
                processes: vec![process(COMMAND, 1, ME, 0), process(150, COMMAND, ME, 0)],
                units: vec![unit(name, 1000)],
                ..Sample::default()
            }),
            Line::Sample(Sample {
                at_ns: 100 * MS,
                cpus: busy(0),
                units: vec![unit(name, 2000)],
                ..Sample::default()
            }),
            Line::Sample(Sample {
                at_ns: 200 * MS,
                cpus: busy(0),
                units_gone: vec![Text::new(name).unwrap()],
                ..Sample::default()
            }),
            end_at(200),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(daemon) = &breakdown.daemon else {
            panic!("the daemon is recorded: {breakdown:?}");
        };
        assert_eq!(daemon.job_ns, 1000 * 1000, "{daemon:?}");
        assert_eq!((daemon.closed_unread, daemon.unread_wall_ns), (1, 100 * MS));
        let text = render(&breakdown);
        assert!(
            text.contains(
                "1 of the command's connection units closed between two reads; what each used \
                 from its last read to its close is in no line, over 0.10 s of wall summed"
            ),
            "{text}"
        );
    }

    // a process of the command's tree moved out of the job's cgroup spends 50 ticks outside it:
    // they're on the moved-out line, not the command's, and the cgroup's remainder is the 5 ticks
    // planted in it that no process accounts for, not below zero.
    #[test]
    fn a_process_moved_out_of_the_job_s_cgroup_leaves_its_remainder_above_zero() {
        let mut header = header();
        header.job_cgroup = JobCgroupSource::CpuStat {
            path: Text::new("/app.slice/job.scope").unwrap(),
        };
        let at = |placement: Placement, pid: u32, ppid: u32, ticks: u64| Process {
            cgroup: placement,
            ..process(pid, ppid, ME, ticks)
        };
        let tick_usec = TICK_NS / 1000;
        let lines = vec![
            Line::Header(header),
            Line::Sample(Sample {
                cpus: busy(0),
                cgroup_usec: Some(0),
                processes: vec![
                    at(Placement::Job, COMMAND, 1, 0),
                    at(Placement::Job, 150, COMMAND, 0),
                ],
                ..Sample::default()
            }),
            // 10 ticks of the command's, 5 of its child's and 2 no sample sees, in the cgroup.
            Line::Sample(Sample {
                at_ns: 100 * MS,
                cpus: busy(17),
                cgroup_usec: Some(17 * tick_usec),
                processes: vec![
                    at(Placement::Job, COMMAND, 1, 10),
                    at(Placement::Job, 150, COMMAND, 5),
                ],
                ..Sample::default()
            }),
            // the child, moved out, spends 50 ticks; the command 10 more and 3 unseen in it.
            Line::Sample(Sample {
                at_ns: 200 * MS,
                cpus: busy(80),
                cgroup_usec: Some(30 * tick_usec),
                processes: vec![
                    at(Placement::Job, COMMAND, 1, 20),
                    at(Placement::Elsewhere, 150, COMMAND, 55),
                ],
                ..Sample::default()
            }),
            end_at(200),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(job) = &breakdown.job else {
            panic!("the job's cgroup is recorded: {breakdown:?}");
        };
        assert_eq!(breakdown.steps[0].usage.ns, 25 * TICK_NS, "{breakdown:?}");
        assert_eq!(breakdown.moved_out.ns, 50 * TICK_NS);
        assert_eq!(job.ns, 30 * TICK_NS);
        assert_eq!(job.remainder, i128::from(5 * TICK_NS));
        assert_eq!(breakdown.remainder, 0);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        let text = render(&breakdown);
        assert!(
            text.contains("the job's cgroup, /app.slice/job.scope: exact, from its cpu.stat"),
            "{text}"
        );
        assert!(
            text.contains("0.050            remainder: the cgroup's CPU"),
            "{text}"
        );
    }

    // a job's exact total holds the rows listed in it but for a tick each process there can lose
    // to its own rounding: rows 1 tick past the total are held, 3 past it aren't, and the
    // remainder says by how much.
    #[test]
    fn a_job_s_total_holds_its_rows_up_to_a_tick_a_process_and_no_further() {
        let tick_usec = TICK_NS / 1000;
        for (job_ticks, holds) in [(10, true), (8, false)] {
            let mut header = header();
            header.job_cgroup = JobCgroupSource::CpuStat {
                path: Text::new("/app.slice/job.scope").unwrap(),
            };
            let at = |pid: u32, ppid: u32, ticks: u64| Process {
                cgroup: Placement::Job,
                ..process(pid, ppid, ME, ticks)
            };
            // the command and its child list 11 ticks between the two samples.
            let lines = vec![
                Line::Header(header),
                Line::Sample(Sample {
                    cpus: busy(0),
                    cgroup_usec: Some(0),
                    processes: vec![at(COMMAND, 1, 0), at(150, COMMAND, 0)],
                    ..Sample::default()
                }),
                Line::Sample(Sample {
                    at_ns: 100 * MS,
                    cpus: busy(11),
                    cgroup_usec: Some(job_ticks * tick_usec),
                    processes: vec![at(COMMAND, 1, 6), at(150, COMMAND, 5)],
                    ..Sample::default()
                }),
                end_at(100),
            ];
            let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
            let Exact::Read(job) = &breakdown.job else {
                panic!("the job's cgroup is recorded: {breakdown:?}");
            };
            assert_eq!(
                job.remainder,
                (i128::from(job_ticks) - 11) * i128::from(TICK_NS)
            );
            // two processes listed in the job: the bound is two ticks below its total.
            assert_eq!(job.remainder >= -2 * i128::from(TICK_NS), holds, "{job:?}");
        }
    }

    // a step's process spends 8 ticks after the last sample that saw it and is gone before the
    // next: the step's cgroup's final read holds all 20 of its ticks, its row says so exactly, and
    // nothing is left in the cgroup's remainder.
    #[test]
    fn a_step_whose_processes_outlive_its_last_sample_keeps_all_its_usage_from_its_final_read() {
        let dir = "shikumi-step-7-0-build";
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![placed(Placement::Job, COMMAND, 1, 0)],
                ..job_sample(0, 0)
            }),
            counted(50, Edge::Start, "build", made(dir)),
            Line::Sample(Sample {
                steps: vec![read_at(dir, 5)],
                processes: vec![placed(Placement::JobStep, 150, COMMAND, 5)],
                ..job_sample(100, 5)
            }),
            Line::Sample(Sample {
                steps: vec![read_at(dir, 12)],
                processes: vec![placed(Placement::JobStep, 150, COMMAND, 12)],
                ..job_sample(200, 12)
            }),
            counted(280, Edge::End, "build", final_read(dir, 20)),
            Line::Sample(Sample {
                processes: vec![placed(Placement::Job, COMMAND, 1, 3)],
                gone: vec![process(150, COMMAND, ME, 0).key()],
                steps_gone: vec![Text::new(dir).unwrap()],
                ..job_sample(300, 23)
            }),
            end_at(300),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(job) = &breakdown.job else {
            panic!("the job's cgroup is recorded: {breakdown:?}");
        };
        let [step] = breakdown.cgroup_steps.as_slice() else {
            panic!("one step cgroup: {breakdown:?}");
        };
        assert_eq!(step.usage.ns, 20 * TICK_NS, "{step:?}");
        assert!(step.read_at_end);
        assert_eq!(
            (step.usage.from_ns, step.usage.to_ns),
            (Some(50 * MS), 280 * MS)
        );
        assert_eq!(breakdown.steps[0].usage.ns, 3 * TICK_NS);
        assert_eq!(job.remainder, 0);
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        assert_eq!(bucketed(&breakdown, step.row), 20 * TICK_NS);
        let text = render(&breakdown);
        assert!(
            text.contains(
                "build: its own cgroup shikumi-step-7-0-build, exact, from its final read"
            ),
            "{text}"
        );
        assert!(
            text.contains("the command's process tree outside its steps' cgroups"),
            "{text}"
        );
    }

    // what a gate's reading showed: a step's cgroup grew 900 ticks while no process sampled in it
    // showed any, every one of them too short-lived for a sample. its row holds the 900 and the
    // job's cgroup's remainder is left at nothing.
    #[test]
    fn a_step_cgroup_s_900_ticks_no_sample_saw_are_its_row_not_the_remainder() {
        let dir = "shikumi-step-7-0-round-1-build-cold-cargo";
        let mut lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![placed(Placement::Job, COMMAND, 1, 0)],
                ..job_sample(0, 0)
            }),
            counted(50, Edge::Start, "round 1 build cold cargo", made(dir)),
        ];
        for at in 1..=10 {
            lines.push(Line::Sample(Sample {
                steps: vec![read_at(dir, 90 * at)],
                processes: if at == 1 {
                    vec![placed(Placement::JobStep, 150, COMMAND, 0)]
                } else {
                    Vec::new()
                },
                ..job_sample(100 * at, 90 * at)
            }));
        }
        lines.push(counted(
            1050,
            Edge::End,
            "round 1 build cold cargo",
            final_read(dir, 900),
        ));
        lines.push(Line::Sample(Sample {
            gone: vec![process(150, COMMAND, ME, 0).key()],
            steps_gone: vec![Text::new(dir).unwrap()],
            ..job_sample(1100, 900)
        }));
        lines.push(end_at(1100));
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(job) = &breakdown.job else {
            panic!("the job's cgroup is recorded: {breakdown:?}");
        };
        let [step] = breakdown.cgroup_steps.as_slice() else {
            panic!("one step cgroup: {breakdown:?}");
        };
        assert_eq!(step.usage.ns, 900 * TICK_NS, "{step:?}");
        assert_eq!(job.ns, 900 * TICK_NS);
        assert_eq!(job.remainder, 0, "{job:?}");
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        assert_eq!(bucketed(&breakdown, step.row), 900 * TICK_NS);
    }

    // a step's cgroup removed mid-run keeps its final read, past its last sampled one, and a
    // later step whose end never came keeps its last sampled read, which the reading names.
    #[test]
    fn a_step_cgroup_gone_mid_run_keeps_its_final_read() {
        let (a, b) = ("shikumi-step-7-0-a", "shikumi-step-7-1-b");
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![placed(Placement::Job, COMMAND, 1, 0)],
                ..job_sample(0, 0)
            }),
            counted(10, Edge::Start, "a", made(a)),
            Line::Sample(Sample {
                steps: vec![read_at(a, 10)],
                ..job_sample(100, 10)
            }),
            counted(150, Edge::End, "a", final_read(a, 15)),
            Line::Sample(Sample {
                steps_gone: vec![Text::new(a).unwrap()],
                ..job_sample(200, 15)
            }),
            counted(210, Edge::Start, "b", made(b)),
            Line::Sample(Sample {
                steps: vec![read_at(b, 4)],
                processes: vec![placed(Placement::Job, COMMAND, 1, 6)],
                ..job_sample(300, 25)
            }),
            Line::Sample(Sample {
                steps: vec![read_at(b, 10)],
                ..job_sample(400, 31)
            }),
            end_at(400),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(job) = &breakdown.job else {
            panic!("the job's cgroup is recorded: {breakdown:?}");
        };
        let got: Vec<(&str, u64, bool)> = breakdown
            .cgroup_steps
            .iter()
            .map(|step| {
                (
                    step.name.as_str(),
                    step.usage.ns / TICK_NS,
                    step.read_at_end,
                )
            })
            .collect();
        assert_eq!(got, [("a", 15, true), ("b", 10, false)], "{breakdown:?}");
        assert_eq!(breakdown.steps[0].usage.ns, 6 * TICK_NS);
        assert_eq!(job.remainder, 0, "{job:?}");
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        for step in &breakdown.cgroup_steps {
            assert_eq!(bucketed(&breakdown, step.row), step.usage.ns, "{step:?}");
        }
        let text = render(&breakdown);
        assert!(
            text.contains(
                "b: its own cgroup shikumi-step-7-1-b, from its last sampled read, since \
                 its final read never came"
            ),
            "{text}"
        );
    }

    // a step refused a cgroup at its start, and one whose cgroup couldn't be emptied at its end,
    // have no row; the reading names each with its reason, and the second's CPU is the cgroup's
    // remainder.
    #[test]
    fn an_uncounted_step_is_named_with_its_reason() {
        let stuck = "shikumi-step-7-0-stuck";
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![placed(Placement::Job, COMMAND, 1, 0)],
                ..job_sample(0, 0)
            }),
            counted(
                10,
                Edge::Start,
                "denied",
                StepCgroup::Uncounted {
                    dir: None,
                    reason: Uncounted::PermissionDenied {
                        error: Text::new("making a cgroup in /x: planted").unwrap(),
                    },
                },
            ),
            mark(20, Edge::End, "denied"),
            counted(30, Edge::Start, "stuck", made(stuck)),
            Line::Sample(Sample {
                steps: vec![read_at(stuck, 8)],
                ..job_sample(100, 8)
            }),
            counted(
                150,
                Edge::End,
                "stuck",
                StepCgroup::Uncounted {
                    dir: Some(Text::new(stuck).unwrap()),
                    reason: Uncounted::NotEmptied {
                        error: Text::new("planted survivors").unwrap(),
                    },
                },
            ),
            Line::Sample(job_sample(200, 8)),
            end_at(200),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(job) = &breakdown.job else {
            panic!("the job's cgroup is recorded: {breakdown:?}");
        };
        assert!(breakdown.cgroup_steps.is_empty(), "{breakdown:?}");
        let names: Vec<&str> = breakdown
            .uncounted_steps
            .iter()
            .map(|step| step.name.as_str())
            .collect();
        assert_eq!(names, ["denied", "stuck"]);
        assert_eq!(job.remainder, i128::from(8 * TICK_NS));
        assert_eq!(total(&breakdown), i128::from(breakdown.machine));
        let text = render(&breakdown);
        for said in [
            "the step denied has no row of its own",
            "this user may not make a cgroup in the job's: making a cgroup in /x: planted",
            "the step stuck has no row of its own",
            "couldn't be emptied at its end, so no read of it is final: planted survivors",
        ] {
            assert!(text.contains(said), "{said:?} in:\n{text}");
        }
    }
}
