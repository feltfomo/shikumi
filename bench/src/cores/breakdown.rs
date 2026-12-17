//! a record read into rows, and the table they render as. the rows are the exact totals beside
//! the sampled rows inside them, each total's rows ending in a remainder of its own, and the job's
//! steps beside those.
//!
//! a reading sums in nanoseconds. /proc's ticks are a whole number of nanoseconds each, which
//! reading a record holds, and cpu.stat counts microseconds. so every sum is exact and only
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
/// build to claim it. the line reaches the recorder through a pipe, while the sampler may already
/// have seen the build's first process, up to a sample's stretch before.
const CLAIM_LEAD_NS: u64 = 2 * INTERVAL.as_nanos() as u64;

/// how many parents a process's ancestry is followed through. a pid reused while the old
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

/// one bucket of the run's time. `steps` holds each step's busy nanoseconds that had any, by step
/// index, in index order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Bucket {
    pub machine: u64,
    pub steps: Vec<(usize, u64)>,
}

/// a record broken down, every CPU time in nanoseconds. the machine's busy time is the job's
/// cgroup's exact total, the daemon connections' exact totals, the command's processes moved out
/// of its cgroup, the other processes, and `remainder`. each exact total holds sampled rows and a
/// remainder of its own. where the record has no total for the job, the command's tree, the
/// recorder and the other processes in its cgroup stand in its place. where it has no daemon
/// units, the builds' rows and `unattributed` stand in theirs.
#[derive(Debug, Clone, PartialEq)]
pub struct Breakdown {
    /// from the first sample to the last.
    pub wall_ns: u64,
    /// the machine's busy time from `machine_source`.
    pub machine: u64,
    pub machine_source: MachineSource,
    /// the machine's busy time from /proc/stat's busy fields, which the kernel counts by sampling
    /// each CPU at its timer tick. it's beside `machine` for comparison, and `machine` itself
    /// where the record has no run time.
    pub tick_sampled: u64,
    /// the command's process tree first, its processes in the job's cgroup alone where the record
    /// has one, then each build that claimed its user, in the order the builds started.
    pub steps: Vec<Step>,
    /// the command's tree's row by program, most CPU first, adding up to it.
    pub programs: Vec<Program>,
    /// each stretch between two samples, with the command's CPU and the machine's busy time in
    /// it, which [`Breakdown::spans`] charges a trace's windows from.
    stretches: Vec<Stretch>,
    /// the command's tree's programs, which each stretch's `programs` index.
    program_names: Vec<String>,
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
    /// the machine's interrupt time, one sum over every CPU of its irq and softirq ticks' growth
    /// from /proc/stat, which the kernel samples at its timer tick. none in a record from before
    /// samples said.
    pub interrupts: Option<u64>,
    /// `machine` less everything beside it, `interrupts` included. it holds:
    ///
    /// - what a process no sample saw used outside the job's cgroup and the daemon's units;
    /// - what one used before its first sample or after its last;
    /// - the error of the interrupts' tick sampling.
    ///
    /// schedstat's run time counts an interrupt only where it lands while a task runs. so the
    /// tick-sampled interrupts can pass it, and the remainder can go negative by them. it can as
    /// well from /proc/stat's busy, whose tick sampling can miss runs the processes' own times
    /// count.
    pub remainder: i128,
    /// build activities that claimed no user, since none appeared after them or several did.
    pub unclaimed_builds: usize,
    pub bucket_ns: NonZeroU64,
    pub buckets: Vec<Bucket>,
    pub recorder_cpu: CpuTime,
    /// from the command's start to the end line.
    pub run_wall_ns: u64,
    /// the job's own steps, by start, outside the rows above, since they nest and overlap.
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
    /// cgroup's other processes', which count only processes listed outside the step cgroups.
    /// it's what processes too short-lived for a sample, and processes before their first
    /// sample, used in the cgroup outside every step's.
    pub remainder: i128,
}

/// the daemon's own work for the job during one innermost job step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonDuring {
    pub step: String,
    pub wall_ns: u64,
    /// signed, as the remainder is, since a stretch's sampled builds can pass its exact reads.
    pub ns: i128,
}

/// the Nix daemon's connection units' exact CPU over the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonTotal {
    /// how many units had a process of the command's tree as their client at a sample the unit
    /// was live in.
    pub job_units: usize,
    /// those units' CPU. a unit counts from its first read if it was live at the first sample,
    /// from zero if it opened later, to its last read.
    pub job_ns: u64,
    /// how many other units there were, those whose names don't parse among them.
    pub other_units: usize,
    /// the other units' CPU, counted as `job_ns` is.
    pub other_ns: u64,
    /// the daemon's own work for the job during each innermost job step, in the order they
    /// started. it's the units' CPU in each stretch between two samples less what build users'
    /// processes used there. a stretch is spread evenly over its time and shared evenly among the
    /// steps over it.
    pub during_steps: Vec<DaemonDuring>,
    /// the same outside every job step.
    pub outside_steps: i128,
    /// `job_ns` less the builds' rows, `unattributed` and the two lines above, so it's signed. it
    /// holds what a unit used that its reads don't place in a stretch, and the build processes of
    /// other connections the build users can't tell apart.
    pub remainder: i128,
    /// how many of the job's units closed between two reads.
    pub closed_unread: usize,
    /// the wall from each such unit's last read to the sample that found it gone, summed. what
    /// they used in that wall is in no line.
    pub unread_wall_ns: u64,
    /// the units whose names don't parse, each with why.
    pub unparsed: Vec<String>,
}

/// one job step of a record, a start mark paired with its end, and what ran inside it. a stretch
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
    /// what a flush step's start mark said the kernel had yet to write. none for any other step.
    pub writeback: Option<Writeback>,
    /// the step cgroup its start mark says it runs in. none for a step that runs uncounted, or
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

/// one stretch between two samples, with the nanoseconds it held, for the job steps.
#[derive(Debug, Clone, PartialEq)]
struct Stretch {
    from: u64,
    to: u64,
    command: u64,
    machine: u64,
    /// what build users' processes used in it, sampled, the builds' rows and `unattributed`.
    built: u64,
    /// `command` by program.
    programs: Vec<StretchProgram>,
}

/// one program's part of a stretch's `command`.
#[derive(Debug, Clone, PartialEq)]
struct StretchProgram {
    /// its index in [`Breakdown::program_names`].
    program: u32,
    /// its own processes' nanoseconds.
    own_ns: u64,
    /// what it reaped from children no sample listed.
    reaped_ns: u64,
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
    /// what it had reaped from its children at its last sample. none in a record before 2.6.
    reaped: Option<u64>,
    ppid: u32,
}

/// a daemon connection unit as a reading follows it.
struct Unit {
    /// the usage it counts from: its first read if it was live at the first sample, else zero.
    from_usec: u64,
    last_usec: u64,
    /// each read, as (the sample's time, its usage), in time order.
    reads: Vec<(u64, u64)>,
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
/// first sample. what it used before that is in an exact total or a remainder, not its row.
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
    let mut interrupts: Option<u64> = None;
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
    let mut program_index: HashMap<&str, u32> = HashMap::new();
    let mut program_names: Vec<String> = Vec::new();
    let mut stretches = Vec::with_capacity(record.samples.len());
    let mut followed = Followed::of(record, steps.len());
    buckets.widen(followed.rows());
    let mut previous: Option<&Sample> = None;
    for sample in &record.samples {
        // what each parent's sampled children that went were last seen using, which its reaped
        // ticks hold too, so only the rest of their growth is charged to it below. a child can be
        // gone from a sample whose read of its parent came before the reap, so what the parent's
        // growth hasn't yet taken carries to the samples after, until it has.
        gone_children.retain(|_, held| *held > 0);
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
            // a child that started and ended between two samples was never listed. its CPU
            // reaches the record only as the growth of its parent's reaped ticks.
            // a process the first sample didn't list started during the run, since the first
            // sample lists every process. so all it has used is the run's. the first sample's
            // processes are where the run began.
            let born = was.is_none() && previous.is_some();
            let reaped_before = match was {
                Some(was) => was.reaped,
                None if born => Some(0),
                None => None,
            };
            let reaped = match (reaped_before, process.reaped_ticks) {
                (Some(before), Some(now)) => {
                    let grown = now.saturating_sub(before);
                    let held = gone_children.get_mut(&process.pid);
                    let taken = held.as_deref().map_or(0, |held| (*held).min(grown));
                    if let Some(held) = held {
                        *held -= taken;
                    }
                    grown - taken
                }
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
                    unit.reads.push((sample.at_ns, read.usage_usec));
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
                        reads: vec![(sample.at_ns, read.usage_usec)],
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
        if sample.cpus.iter().any(|cpu| cpu.interrupt_ticks.is_some()) {
            *interrupts.get_or_insert(0) +=
                gained(&before.cpus, &sample.cpus, |cpu| cpu.interrupt_ticks) * tick_ns;
        }
        let spent = match source {
            MachineSource::RunTime => run_between(&before.cpus, &sample.cpus),
            MachineSource::TickSampled(_) => ticked,
        };
        machine += spent;
        tick_sampled += ticked;
        buckets.machine(to, spent);
        let command_before = steps[0].usage.ns;
        let mut built = 0;
        let mut by_program: Vec<StretchProgram> = Vec::new();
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
            if matches!(owner, Owner::Step(1..) | Owner::Unattributed) {
                built += ns;
            }
            match owner {
                Owner::Step(step) => {
                    steps[step].usage.charge(ns, from, to);
                    buckets.step(to, step, ns);
                    if step == 0 {
                        let name = process.comm.as_str();
                        let index = *program_index.entry(name).or_insert_with(|| {
                            program_names.push(name.to_owned());
                            u32::try_from(program_names.len() - 1)
                                .expect("fewer programs than u32 holds")
                        });
                        match by_program.iter_mut().find(|part| part.program == index) {
                            Some(part) => {
                                part.own_ns += ns - reaped;
                                part.reaped_ns += reaped;
                            }
                            None => by_program.push(StretchProgram {
                                program: index,
                                own_ns: ns - reaped,
                                reaped_ns: reaped,
                            }),
                        }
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
            built,
            programs: by_program,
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
                during_steps: Vec::new(),
                outside_steps: 0,
                remainder: 0,
                closed_unread,
                unread_wall_ns,
                unparsed: Vec::new(),
            };
            let mut named: Vec<(&&str, &Unit)> = units.iter().collect();
            named.sort_unstable_by_key(|(name, _)| **name);
            // the job's units' CPU in each stretch, each read's growth since the one before spread
            // over the stretches between them, and a unit opened during the run's first read over
            // the stretch it ends.
            let mut own = vec![0f64; stretches.len()];
            for (_, unit) in named {
                let ns = unit.last_usec.saturating_sub(unit.from_usec) * 1000;
                if unit.job {
                    total.job_units += 1;
                    total.job_ns += ns;
                    let opened = unit.from_usec == 0;
                    let mut before: Option<(u64, u64)> = None;
                    for &(at, usec) in &unit.reads {
                        let (was_at, was) = match before {
                            Some(read) => read,
                            None if opened => {
                                let ends = stretches.iter().find(|stretch| stretch.to == at);
                                (ends.map_or(at, |stretch| stretch.from), 0)
                            }
                            None => {
                                before = Some((at, usec));
                                continue;
                            }
                        };
                        spread(&mut own, &stretches, (was_at, at), usec.saturating_sub(was));
                        before = Some((at, usec));
                    }
                } else {
                    total.other_units += 1;
                    total.other_ns += ns;
                }
                if let Err(why) = &unit.client {
                    total.unparsed.push(why.clone());
                }
            }
            for (own, stretch) in own.iter_mut().zip(&stretches) {
                *own -= stretch.built as f64;
            }
            let (during, outside) = during_steps(&paired(record), &stretches, &own);
            total.during_steps = during
                .into_iter()
                .map(|(step, wall_ns, ns)| DaemonDuring {
                    step,
                    wall_ns,
                    ns: ns.round() as i128,
                })
                .collect();
            total.outside_steps = outside.round() as i128;
            let placed = total
                .during_steps
                .iter()
                .map(|during| during.ns)
                .sum::<i128>()
                + total.outside_steps;
            total.remainder = i128::from(total.job_ns) - i128::from(built) - placed;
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
    // each program's whole run, from what every stretch charged it.
    let mut programs: Vec<Program> = program_names
        .iter()
        .map(|name| Program {
            name: name.clone(),
            own_ns: 0,
            reaped_ns: 0,
        })
        .collect();
    for part in stretches.iter().flat_map(|stretch| &stretch.programs) {
        let program = &mut programs[part.program as usize];
        program.own_ns += part.own_ns;
        program.reaped_ns += part.reaped_ns;
    }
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
        remainder: i128::from(machine)
            - beside
            - i128::from(other.ns)
            - i128::from(interrupts.unwrap_or(0)),
        interrupts,
        unclaimed_builds: builds.iter().filter(|build| build.claim.is_none()).count(),
        bucket_ns,
        buckets: buckets.finish(),
        recorder_cpu: record.end.recorder_cpu,
        run_wall_ns: record.end.at_ns.saturating_sub(header.started_at_ns),
        job_steps: job_steps(record, &stretches),
        stretches,
        program_names,
        cgroup_steps,
        uncounted_steps: followed.uncounted,
        early_steps,
    }
}

/// the record's step cgroups as a reading follows them, from what their marks say and their reads
/// sample by sample. each read's growth goes to the bucket of the sample it came in. a final
/// read's growth past the last sampled one goes to the bucket of the first sample after it.
struct Followed<'a> {
    steps: Vec<Follow<'a>>,
    by_dir: HashMap<&'a str, usize>,
    /// the steps with a final read, by when it came.
    reads: Vec<usize>,
    /// how many of `reads` are settled.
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

/// adds `usec` of CPU used from `from` to `to` to `own`, by stretch, spread evenly over that time.
/// a growth with no time between its reads goes to the stretch that ends there.
fn spread(own: &mut [f64], stretches: &[Stretch], (from, to): (u64, u64), usec: u64) {
    let ns = (usec * 1000) as f64;
    if to <= from {
        let at = stretches.partition_point(|stretch| stretch.to < to);
        if stretches.get(at).is_some_and(|stretch| stretch.to == to) {
            own[at] += ns;
        }
        return;
    }
    let first = stretches.partition_point(|stretch| stretch.to <= from);
    for (at, stretch) in stretches
        .iter()
        .enumerate()
        .skip(first)
        .take_while(|(_, stretch)| stretch.from < to)
    {
        let covered = stretch.to.min(to) - stretch.from.max(from);
        own[at] += ns * covered as f64 / (to - from) as f64;
    }
}

/// `own`, a value per stretch, by the innermost job steps of `steps`. it gives each step's share
/// as (its name, its wall, the value), in the order the steps started, and what no step was open
/// over. a stretch is spread evenly over its time, and an instant two steps share is shared
/// evenly between them.
fn during_steps(
    steps: &[JobStep],
    stretches: &[Stretch],
    own: &[f64],
) -> (Vec<(String, u64, f64)>, f64) {
    // the innermost steps alone, so no instant counts for a step and for one inside it.
    let counted: Vec<&JobStep> = steps
        .iter()
        .filter(|step| {
            !steps.iter().any(|inner| {
                inner.depth > step.depth
                    && inner.from_ns >= step.from_ns
                    && inner.to_ns <= step.to_ns
            })
        })
        .collect();
    let mut during: Vec<(String, u64, f64)> = counted
        .iter()
        .map(|step| (step.name.clone(), step.wall_ns(), 0.0))
        .collect();
    // the time the steps' edges cut, each piece with the steps open over all of it, in order. it's
    // worked out once, so each stretch only walks the pieces it overlaps.
    let mut points: Vec<u64> = counted
        .iter()
        .flat_map(|step| [step.from_ns, step.to_ns])
        .collect();
    points.sort_unstable();
    points.dedup();
    let pieces: Vec<(u64, u64, Vec<usize>)> = points
        .windows(2)
        .map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let over = counted
                .iter()
                .enumerate()
                .filter(|(_, step)| step.from_ns <= a && b <= step.to_ns)
                .map(|(at, _)| at)
                .collect();
            (a, b, over)
        })
        .collect();
    let mut outside = 0.0;
    for (stretch, &value) in stretches.iter().zip(own) {
        let length = stretch.to - stretch.from;
        if length == 0 {
            outside += value;
            continue;
        }
        let mut stepped = 0;
        let first = pieces.partition_point(|&(_, b, _)| b <= stretch.from);
        for (a, b, over) in pieces[first..]
            .iter()
            .take_while(|&&(a, _, _)| a < stretch.to)
            .filter(|(_, _, over)| !over.is_empty())
        {
            let covered = (*b).min(stretch.to) - (*a).max(stretch.from);
            stepped += covered;
            let share = value * covered as f64 / length as f64;
            for &at in over {
                during[at].2 += share / over.len() as f64;
            }
        }
        // the rest of the stretch, before, between or after the steps, is no step's.
        outside += value * (length - stepped) as f64 / length as f64;
    }
    (during, outside)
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
        for (stretch, share) in covering(stretches, step.from_ns, step.to_ns) {
            step.command_ns += stretch.command as f64 * share;
            step.machine_ns += stretch.machine as f64 * share;
        }
    }
}

/// a trace's build-wide spans, each a window named by its step on the machine's monotonic clock,
/// in the order they started. a unit's spans are left out, since they overlap and the unit's
/// process is the command's own.
pub fn windows(lines: &[shikumi_trace::Line]) -> Vec<(shikumi_trace::Step, u64, u64)> {
    let mut origin = 0;
    let mut windows = Vec::new();
    for line in lines {
        match line {
            shikumi_trace::Line::Header(header) => origin = header.started_at_monotonic_ns,
            shikumi_trace::Line::Span(span) if span.unit().is_none() => windows.push((
                span.step(),
                origin + span.start_ns(),
                origin + span.end_ns(),
            )),
            _ => {}
        }
    }
    windows.sort_by_key(|&(_, from, _)| from);
    windows
}

/// each keyed-stage span's work by kind, by the span's start on the machine's monotonic clock, as
/// [`windows`] places it.
pub fn stagings(lines: &[shikumi_trace::Line]) -> Vec<(u64, shikumi_trace::Staging)> {
    let mut origin = 0;
    let mut stagings = Vec::new();
    for line in lines {
        match line {
            shikumi_trace::Line::Header(header) => origin = header.started_at_monotonic_ns,
            shikumi_trace::Line::Span(span) => {
                if let Some(staging) = span.staging() {
                    stagings.push((origin + span.start_ns(), staging));
                }
            }
            _ => {}
        }
    }
    stagings
}

impl Parts {
    /// these parts, each keyed-stage span's with its work by kind from `stagings`.
    pub fn with_stagings(mut self, stagings: &[(u64, shikumi_trace::Staging)]) -> Self {
        for part in &mut self.parts {
            if part.span == Some(shikumi_trace::Step::KeyedStage) {
                part.staging = stagings
                    .iter()
                    .find(|(from_ns, _)| *from_ns == part.from_ns)
                    .map(|&(_, staging)| staging);
            }
        }
        self
    }
}

/// a stage's work by kind under its row, each its workers' time over every file, then their
/// whole time, which the kinds add up to.
fn staging_rows(text: &mut String, staging: &shikumi_trace::Staging) {
    let mut whole = 0;
    for (name, kind) in shikumi_trace::Staging::KINDS {
        let ns = kind(staging);
        whole += ns;
        cpu_row(text, ns as f64, &format!("its workers {name}"));
    }
    cpu_row(
        text,
        whole as f64,
        &format!(
            "its {} workers' whole time, threads times the wall, over {} files and {} directory \
             calls",
            staging.threads, staging.files, staging.directory_calls
        ),
    );
}

/// one stretch of a trace's spans' extent: a span, or a stretch between spans that none covers.
#[derive(Debug, Clone, PartialEq)]
pub struct Part {
    /// the span's step, or none for a stretch no span covers.
    pub span: Option<shikumi_trace::Step>,
    pub from_ns: u64,
    pub to_ns: u64,
    /// the command's tree's CPU inside it by program, most first. a stretch between two samples
    /// is spread evenly over its time, since a sample says no more of when inside it the CPU was
    /// spent.
    pub programs: Vec<ProgramCpu>,
    /// it holds no whole stretch between two samples, so its CPU is only its stretches' in
    /// proportion to its time, not a measure of its own.
    pub spread: bool,
    /// a keyed-stage span's work by kind, as its trace recorded it.
    pub staging: Option<shikumi_trace::Staging>,
}

impl Part {
    pub fn command_ns(&self) -> f64 {
        self.programs
            .iter()
            .map(|program| program.own_ns + program.reaped_ns)
            .sum()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProgramCpu {
    pub name: String,
    pub own_ns: f64,
    /// what it reaped from children no sample listed.
    pub reaped_ns: f64,
}

/// a trace's spans read as parts of their extent, from the first span's start to the last
/// span's end.
#[derive(Debug, Clone, PartialEq)]
pub struct Parts {
    /// the spans and the stretches between them that no span covers, in the order they start.
    /// their walls add up to the extent's unless spans overlap, which a trace whose steps run one
    /// after another, as a registry's do, never has.
    pub parts: Vec<Part>,
    /// the extent.
    pub extent: Option<(u64, u64)>,
    /// the command's CPU inside the extent, counted once however spans overlap.
    pub extent_ns: f64,
    /// the command's CPU before the first span or after the last.
    pub outside_ns: f64,
}

/// one step's spans, or every stretch no span covers, summed over several runs' [`Parts`].
#[derive(Debug, Clone, PartialEq)]
pub struct Summed {
    /// the spans' step, or none for the stretches no span covers.
    pub span: Option<shikumi_trace::Step>,
    pub count: usize,
    pub wall_ns: u64,
    /// by program, most first.
    pub programs: Vec<ProgramCpu>,
    /// keyed-stage spans' work by kind, added. none where no span of the step said it.
    pub staging: Option<shikumi_trace::Staging>,
}

/// several runs' parts summed, each step's and the uncovered stretches' in the order they first
/// appear, as a reading of every run together.
#[derive(Debug, Clone, PartialEq)]
pub struct Together {
    pub summed: Vec<Summed>,
    pub runs: usize,
    /// the runs' extents' walls, added.
    pub extent_wall_ns: u64,
    /// the command's CPU inside the runs' extents, added.
    pub extent_ns: f64,
    /// the command's CPU outside every run's extent, added.
    pub outside_ns: f64,
}

impl Together {
    pub fn of(runs: &[Parts]) -> Self {
        let mut summed: Vec<Summed> = Vec::new();
        for part in runs.iter().flat_map(|run| &run.parts) {
            let at = match summed.iter().position(|sum| sum.span == part.span) {
                Some(at) => at,
                None => {
                    summed.push(Summed {
                        span: part.span,
                        count: 0,
                        wall_ns: 0,
                        programs: Vec::new(),
                        staging: None,
                    });
                    summed.len() - 1
                }
            };
            let sum = &mut summed[at];
            sum.count += 1;
            sum.wall_ns += part.to_ns - part.from_ns;
            add_programs(&mut sum.programs, &part.programs);
            if let Some(staging) = part.staging {
                sum.staging = Some(sum.staging.map_or(staging, |had| had + staging));
            }
        }
        for sum in &mut summed {
            sort_programs(&mut sum.programs);
        }
        Self {
            summed,
            runs: runs.len(),
            extent_wall_ns: runs
                .iter()
                .filter_map(|run| run.extent.map(|(from, to)| to - from))
                .sum(),
            extent_ns: runs.iter().map(|run| run.extent_ns).sum(),
            outside_ns: runs.iter().map(|run| run.outside_ns).sum(),
        }
    }
}

/// adds each of `from` to the program of its name in `into`, or puts it there.
fn add_programs(into: &mut Vec<ProgramCpu>, from: &[ProgramCpu]) {
    for program in from {
        match into.iter_mut().find(|had| had.name == program.name) {
            Some(had) => {
                had.own_ns += program.own_ns;
                had.reaped_ns += program.reaped_ns;
            }
            None => into.push(program.clone()),
        }
    }
}

fn sort_programs(programs: &mut [ProgramCpu]) {
    programs.sort_by(|a, b| {
        (b.own_ns + b.reaped_ns)
            .total_cmp(&(a.own_ns + a.reaped_ns))
            .then_with(|| a.name.cmp(&b.name))
    });
}

const UNCOVERED: &str = "no span covers it";

fn part_row(text: &mut String, wall: u64, cpu: f64, name: &str) {
    writeln!(
        text,
        "{:>10} {:>12} {:>7}  {name}",
        seconds(i128::from(wall)),
        seconds(cpu as i128),
        cores_text(cores(cpu, wall)),
    )
    .unwrap();
}

fn cpu_row(text: &mut String, cpu: f64, name: &str) {
    writeln!(
        text,
        "{:>10} {:>12}           {name}",
        "",
        seconds(cpu as i128)
    )
    .unwrap();
}

/// the least CPU of a program a part prints, since less would read as 0.000 s.
const SHOWN_NS: f64 = 500_000.0;

/// a stretch no span covers that's shorter than this is summed with the others like it into one
/// row, since a trace's back-to-back steps leave microseconds between them.
const SHORT_NS: u64 = crate::MS;

/// a part's programs, each under it.
fn program_rows(text: &mut String, programs: &[ProgramCpu]) {
    for program in programs {
        if program.own_ns >= SHOWN_NS {
            cpu_row(
                text,
                program.own_ns,
                &format!("{}: its own processes", program.name),
            );
        }
        if program.reaped_ns >= SHOWN_NS {
            cpu_row(
                text,
                program.reaped_ns,
                &format!(
                    "{}'s children no sample listed, from its reaped ticks",
                    program.name
                ),
            );
        }
    }
}

/// a trace's spans and the stretches between them against the command's CPU by program, as
/// [`Breakdown::parts`] reads them.
pub fn render_spans(parts: &Parts) -> String {
    let mut text = String::from(
        "\nthe trace's spans in the order they ran, with each stretch between them that no span \
         covers, each with the command's CPU by program, a program under 0.5 ms left out; a \
         part marked * holds no whole stretch between two samples, so its CPU is its stretches' \
         in proportion to its time:\n    wall s        CPU s   cores  part\n",
    );
    let mut short: Vec<&Part> = Vec::new();
    for part in &parts.parts {
        let wall = part.to_ns - part.from_ns;
        if part.span.is_none() && wall < SHORT_NS {
            short.push(part);
            continue;
        }
        let name = part.span.map_or(UNCOVERED, shikumi_trace::Step::as_str);
        let name = if part.spread {
            format!("{name} *")
        } else {
            name.to_owned()
        };
        part_row(&mut text, wall, part.command_ns(), &name);
        program_rows(&mut text, &part.programs);
        if let Some(staging) = &part.staging {
            staging_rows(&mut text, staging);
        }
    }
    if !short.is_empty() {
        let mut programs: Vec<ProgramCpu> = Vec::new();
        for part in &short {
            add_programs(&mut programs, &part.programs);
        }
        sort_programs(&mut programs);
        let wall = short.iter().map(|part| part.to_ns - part.from_ns).sum();
        let cpu = short.iter().map(|part| part.command_ns()).sum();
        let unit = if short.len() == 1 {
            "stretch"
        } else {
            "stretches"
        };
        part_row(
            &mut text,
            wall,
            cpu,
            &format!("{} {unit} no span covers, each under 1 ms", short.len()),
        );
        program_rows(&mut text, &programs);
    }
    if let Some((from, to)) = parts.extent {
        part_row(
            &mut text,
            to - from,
            parts.extent_ns,
            "the parts above, from the first span's start to the last span's end",
        );
    }
    cpu_row(
        &mut text,
        parts.outside_ns,
        "remainder: the command's CPU before the first span or after the last",
    );
    text
}

/// several runs' parts summed, as [`Together::of`] reads them.
pub fn render_together(together: &Together) -> String {
    let mut text = format!(
        "\n{} runs' spans summed by step, and every stretch no span covers summed as one, each \
         with the command's CPU by program:\n    wall s        CPU s   cores  part\n",
        together.runs
    );
    for sum in &together.summed {
        let (name, unit) = match &sum.span {
            Some(step) => (step.as_str(), if sum.count == 1 { "span" } else { "spans" }),
            None => (
                UNCOVERED,
                if sum.count == 1 {
                    "stretch"
                } else {
                    "stretches"
                },
            ),
        };
        let cpu: f64 = sum
            .programs
            .iter()
            .map(|program| program.own_ns + program.reaped_ns)
            .sum();
        part_row(
            &mut text,
            sum.wall_ns,
            cpu,
            &format!("{name}, {} {unit}", sum.count),
        );
        program_rows(&mut text, &sum.programs);
        if let Some(staging) = &sum.staging {
            staging_rows(&mut text, staging);
        }
    }
    part_row(
        &mut text,
        together.extent_wall_ns,
        together.extent_ns,
        "the runs' extents, each from its first span's start to its last span's end: the parts \
         above add up to it",
    );
    cpu_row(
        &mut text,
        together.outside_ns,
        "remainder: the command's CPU before each run's first span or after its last",
    );
    text
}

/// each stretch `from_ns` to `to_ns` covers, with the share of its time it covers.
fn covering(
    stretches: &[Stretch],
    from_ns: u64,
    to_ns: u64,
) -> impl Iterator<Item = (&Stretch, f64)> {
    let first = stretches.partition_point(|stretch| stretch.to <= from_ns);
    stretches[first..]
        .iter()
        .take_while(move |stretch| stretch.from < to_ns)
        .map(move |stretch| {
            let covered = stretch.to.min(to_ns) - stretch.from.max(from_ns);
            (
                stretch,
                covered as f64 / (stretch.to - stretch.from).max(1) as f64,
            )
        })
}

impl Breakdown {
    /// a trace's spans, each a window of its step from `from_ns` to `to_ns` on the machine's
    /// monotonic clock, as parts of their extent with the stretches between them, each part with
    /// the command's tree's CPU inside it by program.
    pub fn parts(&self, windows: &[(shikumi_trace::Step, u64, u64)]) -> Parts {
        let by_program = |from_ns: u64, to_ns: u64| {
            let mut sums = vec![(0.0, 0.0); self.program_names.len()];
            for (stretch, share) in covering(&self.stretches, from_ns, to_ns) {
                for part in &stretch.programs {
                    let sum = &mut sums[part.program as usize];
                    sum.0 += part.own_ns as f64 * share;
                    sum.1 += part.reaped_ns as f64 * share;
                }
            }
            let mut programs: Vec<ProgramCpu> = sums
                .into_iter()
                .zip(&self.program_names)
                .filter(|((own, reaped), _)| own + reaped > 0.0)
                .map(|((own_ns, reaped_ns), name)| ProgramCpu {
                    name: name.clone(),
                    own_ns,
                    reaped_ns,
                })
                .collect();
            sort_programs(&mut programs);
            programs
        };
        let command_in = |from_ns: u64, to_ns: u64| -> f64 {
            covering(&self.stretches, from_ns, to_ns)
                .map(|(stretch, share)| stretch.command as f64 * share)
                .sum()
        };
        let spread = |from_ns: u64, to_ns: u64| {
            !covering(&self.stretches, from_ns, to_ns).any(|(_, share)| share >= 1.0)
        };
        let command: u64 = self.stretches.iter().map(|stretch| stretch.command).sum();
        let mut sorted: Vec<&(shikumi_trace::Step, u64, u64)> = windows.iter().collect();
        sorted.sort_by_key(|&&(_, from, _)| from);
        let mut parts = Vec::with_capacity(sorted.len() * 2);
        let (mut extent, mut extent_ns) = (None, 0.0);
        let mut covered_to: Option<u64> = None;
        for &(step, from_ns, to_ns) in sorted {
            match covered_to {
                Some(end) if from_ns > end => parts.push(Part {
                    span: None,
                    from_ns: end,
                    to_ns: from_ns,
                    programs: by_program(end, from_ns),
                    spread: spread(end, from_ns),
                    staging: None,
                }),
                _ => {}
            }
            // the CPU of the extent counts the time this span adds past what earlier ones
            // covered, so overlapping spans count it once.
            let new_from = covered_to.map_or(from_ns, |end| end.max(from_ns));
            if to_ns > new_from {
                extent_ns += command_in(new_from, to_ns);
            }
            parts.push(Part {
                span: Some(step),
                from_ns,
                to_ns,
                programs: by_program(from_ns, to_ns),
                spread: spread(from_ns, to_ns),
                staging: None,
            });
            covered_to = Some(covered_to.map_or(to_ns, |end| end.max(to_ns)));
            extent = Some((
                extent.map_or(from_ns, |(first, _)| first),
                covered_to.unwrap(),
            ));
        }
        let gaps_ns: f64 = parts
            .iter()
            .filter(|part| part.span.is_none())
            .map(|part| command_in(part.from_ns, part.to_ns))
            .sum();
        extent_ns += gaps_ns;
        Parts {
            parts,
            extent,
            extent_ns,
            outside_ns: command as f64 - extent_ns,
        }
    }

    /// windows that don't overlap, such as a build's chain of units, each a window of `name` from
    /// `from_ns` to `to_ns` on the machine's monotonic clock, with the command's CPU and the
    /// machine's busy time inside it, and the command's CPU no window covers.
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
/// build user of its own for as long as it runs, and ends its processes with it. so a build
/// user's span is one build's run, give or take a sample at each end. that's `killSandbox` in
/// CppNix 2.35.3's src/libstore/unix/build/derivation-builder.cc, and
/// `LinuxLocalDerivationGoal::killSandbox` in Lix 2.95.4's lix/libstore/platform/linux.cc.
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

/// how far a build user's span may end from its build's stop for the build to claim it. the stop
/// line reaches the recorder through a pipe, and the sampler sees the last process gone up to a
/// sample after it exits.
const CLAIM_END_NS: u64 = 2 * INTERVAL.as_nanos() as u64;

/// gives each build the one user span that starts from [`CLAIM_LEAD_NS`] before its start to
/// [`CLAIM_WINDOW_NS`] after it and ends within [`CLAIM_END_NS`] of its stop. builds start in
/// bursts and Nix reuses a few build users, so a span is matched at both ends, since builds that
/// start together end apart. a build with no such span, or several, claims none. so does every
/// build that could claim a span another could too. returns every user with a span that starts
/// near any build's start, whose processes no claim covers are unattributed rather than other
/// processes.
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
/// `from` to `to`. should two, it's the latest-starting one.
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

/// buckets filled in time order. a stretch goes to the bucket its end falls in, and each bucket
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
/// nanoseconds, and this rounding is the text's alone.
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

/// the breakdown as text, its table of rows first. a row's name is indented under the exact total
/// it's part of, and every total's rows end in its own remainder.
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
        // a step the daemon did nothing for would only lengthen the table.
        for during in total.during_steps.iter().filter(|during| during.ns != 0) {
            table.row(
                "",
                &wall(during.wall_ns),
                during.ns,
                &cores_text(cores(during.ns as f64, during.wall_ns)),
                1,
                &format!("the daemon's own work during {}", during.step),
            );
        }
        table.remainder(
            total.outside_steps,
            1,
            "the daemon's own work outside every job step",
        );
        table.remainder(
            total.remainder,
            1,
            "remainder: the connections' CPU no sampled build or stretch between reads accounts \
             for, less other connections' builds the build users can't tell apart, so signed",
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
    if let Some(interrupts) = breakdown.interrupts {
        table.total(
            interrupts,
            "interrupts: each CPU's irq and softirq time, tick-sampled from /proc/stat",
        );
    }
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
        width / crate::MS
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

    // a job's steps nest, overlap and repeat a name. each comes back with its wall, its depth,
    // and the command's and the machine's ticks inside it, a stretch it covers half of counted
    // half. a step whose end never came ends with the record.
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
    // recording user outside that tree, and unsampled CPU. each comes back as planted, and the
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
        // build a on 30001 is seen at 300 ms with 5 ticks of its own spent since the sample
        // before, then 10 a stretch to 1100 ms, gone at 1200 ms as its stop arrives.
        plan.process(process(200, 1, 30001, 0), 3, Some(12), 5, |at| {
            if at <= 11 { 10 } else { 0 }
        });
        // build b on 30002 starts after a's window closed, and takes 20 a stretch from 1400 to
        // 1800 ms.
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
    // their windows. neither build claims one, and both users' CPU is unattributed.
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

    // a burst of short builds reuses two build users one after another. each build claims the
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

    // a trace's spans and the stretch between them that no span covers each get the command's
    // CPU of the stretches they cover by program, a stretch covered in part in proportion, and
    // their walls add up to the spans' extent. the command's own program takes 2 ticks a stretch
    // and a child of another name 1 from 100 ms. the two spans have a gap of 200 ms between them.
    #[test]
    fn a_trace_s_spans_and_the_gaps_between_them_add_up_by_program() {
        let mut plan = Plan::new(11);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 2);
        let child = Process {
            comm: Comm::new(b"nix-store"),
            ..process(150, COMMAND, ME, 0)
        };
        plan.process(child, 1, None, 0, |_| 1);
        let breakdown = breakdown(&plan.record(), SECOND);
        let windows = [
            (shikumi_trace::Step::KeyedStage, 100 * MS, 300 * MS),
            (shikumi_trace::Step::KeyedRegister, 500 * MS, 550 * MS),
        ];
        let text = render_spans(&breakdown.parts(&windows));
        let rows: Vec<(Vec<&str>, String)> = text
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("wall s"))
            .skip(1)
            .map(|line| {
                let tokens: Vec<&str> = line.split_whitespace().collect();
                let numbers = tokens
                    .iter()
                    .take_while(|token| token.parse::<f64>().is_ok() || **token == "-")
                    .count();
                (tokens[..numbers].to_vec(), tokens[numbers..].join(" "))
            })
            .collect();
        let own = |program: &str| format!("{program}: its own processes");
        let expected: Vec<(Vec<&str>, String)> = vec![
            (vec!["0.200", "0.060", "0.30"], "keyed-stage".to_owned()),
            (vec!["0.040"], own("planted")),
            (vec!["0.020"], own("nix-store")),
            (
                vec!["0.200", "0.060", "0.30"],
                "no span covers it".to_owned(),
            ),
            (vec!["0.040"], own("planted")),
            (vec!["0.020"], own("nix-store")),
            (
                vec!["0.050", "0.015", "0.30"],
                "keyed-register *".to_owned(),
            ),
            (vec!["0.010"], own("planted")),
            (vec!["0.005"], own("nix-store")),
            (
                vec!["0.450", "0.135", "0.30"],
                "the parts above, from the first span's start to the last span's end".to_owned(),
            ),
            (
                vec!["0.155"],
                "remainder: the command's CPU before the first span or after the last".to_owned(),
            ),
        ];
        assert_eq!(rows, expected, "{text}");
    }

    // a stretch under a millisecond between two spans is summed with the others like it into one
    // row rather than printed alone. spans at 100-300 ms and 300.2-400 ms leave one such
    // stretch of 0.2 ms. the second span holds no whole 100 ms stretch, so it's marked.
    #[test]
    fn stretches_under_a_millisecond_no_span_covers_are_summed_into_one_row() {
        let mut plan = Plan::new(11);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 2);
        let breakdown = breakdown(&plan.record(), SECOND);
        let windows = [
            (shikumi_trace::Step::KeyedStage, 100 * MS, 300 * MS),
            (
                shikumi_trace::Step::KeyedPlace,
                300 * MS + 200_000,
                400 * MS,
            ),
        ];
        let text = render_spans(&breakdown.parts(&windows));
        let labels: Vec<String> = text
            .lines()
            .skip_while(|line| !line.trim_start().starts_with("wall s"))
            .skip(1)
            .filter(|line| !line.starts_with("          "))
            .map(|line| {
                line.split_whitespace()
                    .skip(3)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert_eq!(
            labels,
            [
                "keyed-stage",
                "keyed-place *",
                "1 stretch no span covers, each under 1 ms",
                "the parts above, from the first span's start to the last span's end",
            ],
            "{text}"
        );
    }

    // a keyed-stage span's work by kind, attached to its part by the span's start, reads under
    // it with its workers' whole time, threads times the wall. two runs together add it.
    #[test]
    fn a_keyed_stage_s_work_by_kind_reads_under_it_and_adds_up() {
        let staging = shikumi_trace::Staging {
            files: 4,
            threads: 2,
            directory_calls: 3,
            directories_ns: 10 * MS,
            reading_ns: 20 * MS,
            creating_ns: 20 * MS,
            writing_ns: 10 * MS,
            hashing_ns: 5 * MS,
            mode_ns: 5 * MS,
            other_ns: 10 * MS,
            idle_ns: 120 * MS,
        };
        let part = Part {
            span: Some(shikumi_trace::Step::KeyedStage),
            from_ns: 100 * MS,
            to_ns: 200 * MS,
            programs: Vec::new(),
            spread: false,
            staging: None,
        };
        let parts = Parts {
            parts: vec![part],
            extent: Some((100 * MS, 200 * MS)),
            extent_ns: 0.0,
            outside_ns: 0.0,
        }
        .with_stagings(&[(100 * MS, staging)]);
        assert_eq!(parts.parts[0].staging, Some(staging));
        let text = render_spans(&parts);
        for row in [
            "0.010           its workers making directories",
            "0.020           its workers opening and reading sources",
            "0.020           its workers creating copies",
            "0.010           its workers writing and closing copies",
            "0.005           its workers hashing",
            "0.005           its workers setting modes",
            "0.010           its workers on other work on a file",
            "0.120           its workers with no file in hand",
            "0.200           its 2 workers' whole time, threads times the wall, over 4 files and \
             3 directory calls",
        ] {
            assert!(text.contains(row), "{row:?} in {text}");
        }
        let together = Together::of(&[parts.clone(), parts]);
        let summed = together.summed[0].staging.unwrap();
        assert_eq!((summed.files, summed.idle_ns), (8, 240 * MS));
    }

    // two runs' parts summed. each step's spans go into one row with their count, and every
    // stretch no span covers into one. a program only one run had is kept, and the extents and
    // the CPU outside them are added.
    #[test]
    fn runs_parts_sum_by_step_with_the_gaps_as_one() {
        let program = |name: &str, own_ns: f64, reaped_ns: f64| ProgramCpu {
            name: name.to_owned(),
            own_ns,
            reaped_ns,
        };
        let part = |span: Option<&str>, from_ns: u64, to_ns: u64, programs: Vec<ProgramCpu>| Part {
            span: span.map(|name| shikumi_trace::Step::named(name).unwrap()),
            from_ns,
            to_ns,
            programs,
            spread: false,
            staging: None,
        };
        let first = Parts {
            parts: vec![
                part(
                    Some("keyed-stage"),
                    0,
                    100,
                    vec![program("shikumi", 50.0, 0.0)],
                ),
                part(None, 100, 130, vec![program("shikumi", 10.0, 0.0)]),
                part(
                    Some("evaluation"),
                    130,
                    200,
                    vec![program("shikumi", 5.0, 60.0)],
                ),
            ],
            extent: Some((0, 200)),
            extent_ns: 125.0,
            outside_ns: 7.0,
        };
        let second = Parts {
            parts: vec![
                part(
                    Some("keyed-stage"),
                    1000,
                    1200,
                    vec![
                        program("shikumi", 70.0, 0.0),
                        program("nix-store", 20.0, 0.0),
                    ],
                ),
                part(None, 1200, 1210, vec![]),
            ],
            extent: Some((1000, 1210)),
            extent_ns: 90.0,
            outside_ns: 3.0,
        };
        let together = Together::of(&[first, second]);
        let rows: Vec<(Option<&str>, usize, u64, Vec<ProgramCpu>)> = together
            .summed
            .iter()
            .map(|summed| {
                (
                    summed.span.map(shikumi_trace::Step::as_str),
                    summed.count,
                    summed.wall_ns,
                    summed.programs.clone(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    Some("keyed-stage"),
                    2,
                    300,
                    vec![
                        program("shikumi", 120.0, 0.0),
                        program("nix-store", 20.0, 0.0)
                    ]
                ),
                (None, 2, 40, vec![program("shikumi", 10.0, 0.0)]),
                (
                    Some("evaluation"),
                    1,
                    70,
                    vec![program("shikumi", 5.0, 60.0)]
                ),
            ]
        );
        assert_eq!(together.runs, 2);
        assert_eq!(together.extent_wall_ns, 410);
        assert_eq!(together.extent_ns, 215.0);
        assert_eq!(together.outside_ns, 10.0);
        let text = render_together(&together);
        assert!(text.contains("keyed-stage, 2 spans"), "{text}");
        assert!(text.contains("no span covers it, 2 stretches"), "{text}");
    }

    // a listed child its parent reaps after the parent's last sample, both gone at once. the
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

    // a process of the command's tree is first seen mid-run with 50 ticks already spent. a sample
    // lists every process it hasn't seen before, so it started after the sample before. the 50
    // are the command's, in the stretch that ends at its first sample, as everything it spends
    // after.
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

    // a task moving between CPUs in short runs runs for longer than the CPUs' tick-sampled busy
    // counts. so the busy fields fall short of what the processes report, and the remainder
    // would go negative. the run time from /proc/schedstat counts every run. so the machine is the
    // processes' 100 ticks and the 10 planted unsampled, the 40 the busy fields missed included,
    // and the remainder is the 10 unsampled alone.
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
    // when it was live at the first sample and from zero when it opened later. one opened by a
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

    // the job's one connection unit uses 2 ms to 100 ms, 1 ms to 200 ms and 3 ms to 300 ms, with
    // no build process in the daemon, and a build step runs in a cgroup of its own from 100 to
    // 200 ms. the daemon's own work is 1 ms during that step and 5 ms outside every job step,
    // each named, and nothing is left as the connections' remainder.
    #[test]
    fn the_daemon_s_own_work_is_split_by_the_build_steps_it_ran_in() {
        let name = "nix-daemon@1-2-150_3-1000.service";
        let step = "round 0 build cold x";
        let sample = |at_ms: u64, usec: u64| {
            Line::Sample(Sample {
                at_ns: at_ms * MS,
                cpus: busy(0),
                processes: vec![process(COMMAND, 1, ME, 0), process(150, COMMAND, ME, 0)],
                units: vec![unit(name, usec)],
                cgroup_usec: Some(0),
                ..Sample::default()
            })
        };
        let lines = vec![
            Line::Header(with_job(with_daemon(header()))),
            sample(0, 1000),
            sample(100, 3000),
            counted(100, Edge::Start, step, made("step-1")),
            sample(200, 4000),
            counted(200, Edge::End, step, final_read("step-1", 0)),
            sample(300, 7000),
            end_at(300),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        let Exact::Read(daemon) = &breakdown.daemon else {
            panic!("the daemon is recorded: {breakdown:?}");
        };
        assert_eq!(daemon.job_ns, 6 * MS, "{daemon:?}");
        assert_eq!(daemon.remainder, 0, "{daemon:?}");
        let text = render(&breakdown);
        let line = |label: &str| {
            text.lines()
                .find(|line| line.ends_with(label))
                .map(str::to_owned)
        };
        assert!(
            line(&format!("the daemon's own work during {step}"))
                .is_some_and(|l| l.contains("0.001"))
                && line("the daemon's own work outside every job step")
                    .is_some_and(|l| l.contains("0.005")),
            "{text}"
        );
    }

    // the machine's CPUs ran 30 ticks no process line holds, 20 of them interrupts by /proc/stat's
    // irq and softirq. the interrupts are a line of their own, and the remainder only the rest.
    #[test]
    fn the_machine_s_interrupts_are_a_line_of_their_own() {
        let sample = |at_ms: u64, busy: u64, interrupts: u64| -> Line {
            serde_json::from_value(serde_json::json!({
                "kind": "sample", "at_ns": at_ms * MS,
                "cpus": [{"cpu": 0, "busy_ticks": busy, "run_ns": null,
                          "interrupt_ticks": interrupts}],
                "processes": [], "gone": [], "units": [], "units_gone": [], "steps": [],
                "steps_gone": []
            }))
            .unwrap()
        };
        let lines = vec![
            Line::Header(header()),
            sample(0, 0, 0),
            sample(100, 30, 20),
            end_at(100),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        assert_eq!(
            breakdown.remainder,
            i128::from(10 * TICK_NS),
            "{breakdown:?}"
        );
        let text = render(&breakdown);
        assert!(
            text.lines()
                .any(|line| line.contains("0.200") && line.contains("interrupts")),
            "{text}"
        );
    }

    // a child outside the job uses 100 ticks and is gone at the sample at 200 ms, but its parent's
    // reaped ticks only grow by them at the sample after, as when the sampler read the parent
    // before the child was reaped and listed the processes after. the child's ticks count once,
    // and the machine's remainder isn't pushed below zero.
    #[test]
    fn a_child_reaped_a_sample_after_it_went_counts_once() {
        let parent = |reaped: u64| Process {
            reaped_ticks: Some(reaped),
            ..process(500, 1, ME, 0)
        };
        let child = process(501, 500, ME, 100);
        let sample = |at_ms: u64, busy_ticks: u64, processes: Vec<Process>, gone: Vec<Process>| {
            Line::Sample(Sample {
                at_ns: at_ms * MS,
                cpus: busy(busy_ticks),
                processes,
                gone: gone.iter().map(Process::key).collect(),
                ..Sample::default()
            })
        };
        let lines = vec![
            Line::Header(header()),
            sample(
                0,
                0,
                vec![
                    process(COMMAND, 1, ME, 0),
                    parent(0),
                    process(501, 500, ME, 0),
                ],
                Vec::new(),
            ),
            sample(
                100,
                100,
                vec![process(COMMAND, 1, ME, 0), parent(0), child],
                Vec::new(),
            ),
            sample(
                200,
                100,
                vec![process(COMMAND, 1, ME, 0), parent(0)],
                vec![child],
            ),
            sample(
                300,
                100,
                vec![process(COMMAND, 1, ME, 0), parent(100)],
                Vec::new(),
            ),
            end_at(300),
        ];
        let breakdown = breakdown(&Record::from_lines(lines).unwrap(), SECOND);
        assert_eq!(breakdown.other.ns, 100 * TICK_NS, "{breakdown:?}");
        assert_eq!(breakdown.remainder, 0, "{breakdown:?}");
    }
    // a unit of the job's that closes between two reads keeps its last read, and the reading
    // names the gap, from its last read at 100 ms to the sample at 200 ms.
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

    // a process of the command's tree moved out of the job's cgroup spends 50 ticks outside it.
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
            // the child, moved out, spends 50 ticks. the command spends 10 more, and 3 go unseen
            // in the cgroup.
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
    // to its own rounding. rows 1 tick past the total are held, 3 past it aren't, and the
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
            // two processes are listed in the job, so the bound is two ticks below its total.
            assert_eq!(job.remainder >= -2 * i128::from(TICK_NS), holds, "{job:?}");
        }
    }

    // a step's process spends 8 ticks after the last sample that saw it and is gone before the
    // next. the step's cgroup's final read holds all 20 of its ticks, its row says so exactly, and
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

    // a step's cgroup grows 900 ticks while no process sampled in it shows any, every one of them
    // too short-lived for a sample. its row holds the 900, and the job's cgroup's remainder is
    // left at nothing.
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
    // have no row. the reading names each with its reason, and the second's CPU is the cgroup's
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
