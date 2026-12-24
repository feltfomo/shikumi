//! the build trace, whose lines, their times and their readers
//! docs/architecture/contracts.md describes.
//!
//! [`Line`] is the contract's one definition: the schema is generated from it, and a trace is
//! read back, and checked, through it.

pub mod cost;
mod handoff;
mod idle;
mod journal;
mod parted;
mod poll;
mod release;
mod sched;
mod stage;
mod step;
mod timeline;
mod wake;

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, Text, contract_version};

pub use handoff::{Handoff, Inside, Written, handoffs, insides};
pub use idle::{Idle, Waiting, idle};
pub use journal::{
    JOURNAL_SCHEMA_PATH, JournalError, JournalLine, JournalVersion, journal_beside, journal_schema,
    read_journal,
};
pub use release::{
    Activity, Chain, Counted, Critical, HeldLine, HeldStretch, Holding, Late, Lateness, Leg,
    Release, Resource, SCHEDULING_BOUND_NS, SpanId, Tail, Unread, Wait, critical, held,
    held_stretches, holding, is_late, late, past_bound, path, ready_ns,
};
pub use sched::{Moment, Scheduling};
pub use shikumi_contract::{Provenance, SchedClass, Schedstat, Spread};
pub use stage::{Stage, quiet_ns, stage};
pub use step::Step;
pub use timeline::{Cause, Placed, Timed, place, place_runs, place_uncovered, timeline};
pub use wake::{BUSY, Waking, Watched, poll_number, watch_wakes, watch_wakes_then};

contract_version!(
    /// the trace contract's version.
    TraceVersion,
    15,
    11,
    reads_minors_from = 0
);

/// where the trace's schema is tracked, from the repository's root.
pub const SCHEMA_PATH: &str = "crates/trace/schema/trace.schema.json";

/// the monotonic clock every trace reading is taken on, shikumi-parallel's, whose jobs' times a
/// trace takes as they are.
pub use shikumi_parallel::monotonic_ns;

/// milliseconds since the Unix epoch, for when a trace or a record started.
pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

shikumi_closed::closed_set! {
    /// which executor ran a unit. a backend never sees this. the trace does, so a profile can tell
    /// the two apart.
    #[derive(Serialize, Deserialize, JsonSchema)]
    #[serde(rename_all = "kebab-case")]
    pub enum Executor {
        /// Shikumi ran the unit's program in its own sandbox and added the output by content.
        OwnedSandbox,
        /// the daemon built the unit's derivation in its sandbox.
        Derivation,
    }
}

/// what a build did with one unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Outcome {
    /// an executor ran the unit and its output was added.
    Ran { run: Run, provenance: Provenance },
    /// the action index named an output the store still held, so nothing ran.
    Reused,
    /// the unit is a node, which the engine wrote rather than ran.
    Written,
    /// an executor ran the unit and it failed.
    Failed { executor: Executor },
}

/// which executor ran a unit, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "executor", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Run {
    Derivation,
    OwnedSandbox {
        /// whether the unit's program ran as one process with its pair's: a metadata unit released
        /// when its codegen unit's process had written the metadata, or the codegen unit whose
        /// process that was. a pair that ran apart paid a second frontend pass.
        fused: bool,
        /// whether the unit's program started from an incremental session an earlier build left.
        /// a released metadata unit says no: its process is its codegen unit's, which says.
        seeded: bool,
    },
}

impl Run {
    pub fn executor(self) -> Executor {
        match self {
            Self::Derivation => Executor::Derivation,
            Self::OwnedSandbox { .. } => Executor::OwnedSandbox,
        }
    }
}

/// one line of a trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
#[schemars(
    title = "Shikumi build trace line",
    transform = shikumi_contract::require_all_variant_properties
)]
pub enum Line {
    /// the first line, and only the first.
    Header(Header),
    /// one run of one step.
    Span(Span),
    /// what happened to one unit.
    Unit(UnitLine),
    /// what the whole build sent to the store, and what its kept incremental sessions took from
    /// their seeds, at most once, after the units: a session is kept after its unit's line, so no
    /// unit's line can say it.
    Build(BuildLine),
    /// the build failed, and what it added to the store before it stopped: a trace has this or a
    /// build line, never both.
    Failed(FailedLine),
    /// a moment one of the build's workers parked or came back, and what woke it, or its gatherer
    /// took an input, in the order they happened, before the build or failed line.
    Wake(WakeLine),
    /// a stretch something on Shikumi's side waited, with what it waited on and where, in the
    /// order the waits ended, before the wake lines.
    Wait(WaitLine),
    /// a lock file the build held, from its take to its release, in the order they were taken,
    /// after the wait lines.
    Lock(LockLine),
}

shikumi_contract::closed_set! {
    /// what a run's warm directory was seeded from.
    Seed {
        Own = "own": "the worktree's own latest session for the key, worked in where it's kept",
        OwnCopy = "own-copy": "a copy of the worktree's own session, which no run is seeded with: kept so the traces that name it still read",
        Linked = "linked": "another worktree's newest session for the key, linked into this worktree's slot",
        Adopted = "adopted": "the newest session for the key of a worktree that's gone, renamed into this worktree's slot",
        Empty = "empty": "nothing: a first build, a new key, or a seed that didn't check out",
    }
}

impl Line {
    /// the wait the line says, where it's a wait line.
    pub fn wait(&self) -> Option<&WaitLine> {
        match self {
            Self::Wait(wait) => Some(wait),
            _ => None,
        }
    }
}

shikumi_contract::closed_set! {
    /// what a wait line waited on.
    WaitKind {
        Job = "job": "a job a pool ran for one of the build's tasks: handed to the pool, taken up by a pool thread, and ended",
        Lock = "lock": "a lock file's take, from the ask to the hold, whether another holder had it or not",
        Database = "database": "the state database's busy handler retrying a statement another connection held up",
        Sleep = "sleep": "a wait the build makes on purpose: a sleep, or a look at a lock between steps",
        Busy = "busy": "a poll of one of the build's tasks that held its worker past the busy bound, the watched polls inside it taken off, with how long its own work ran on its CPU as its thread's readings bound it",
        Held = "held": "a poll of any task on the build's runtime that held its worker past the late bound unless the worker's readings show it waited long enough for a CPU to bring it under, named by where the task was spawned",
    }
}

/// a wait line: what was waited on and where, and when it was asked, begun and ended, each no
/// earlier than the one before, as reading one checks. only a job's begins after its ask, when a
/// pool thread takes it up. every other wait begins as it's asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawWaitLine", into = "RawWaitLine")]
pub struct WaitLine {
    kind: WaitKind,
    site: Option<WakeSite>,
    task: Option<u64>,
    /// the runtime worker a held poll's line held, by its thread id.
    thread: Option<u32>,
    asked_ns: u64,
    began_ns: u64,
    ended_ns: u64,
    /// what only some lines carry, kept apart so every other line, a finished trace's most, is
    /// that much smaller.
    rare: Option<Box<Rare>>,
}

/// what only some waits carry, kept apart from the rest of a wait, pending or a line: a lock's or a
/// statement's name, what a held poll's worker counted over the poll, how long it waited for a CPU
/// across it and how long more it may have been waiting as the trace ended, and how long a busy
/// poll's own work, or a held poll, ran on its CPU.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rare {
    what: Option<Text>,
    counts: Option<Counts>,
    cpu_wait: Option<CpuWait>,
    on_cpu: Option<OnCpu>,
    unfinished_wait_ns: Option<NonZeroU64>,
    /// the outermost watched task whose poll polled the wait's own task, where that task's future
    /// ran inside another's.
    within: Option<u64>,
}

impl Rare {
    /// none where the wait carries none of it.
    fn boxed(self) -> Option<Box<Self>> {
        (self != Self::default()).then(|| Box::new(self))
    }
}

/// what the kernel counted of one thread over a stretch: page faults, the major ones those that
/// read from disk, and switches off its CPU, voluntary where the thread waited for something and
/// involuntary where the scheduler took the CPU from it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    pub minor_faults: u64,
    pub major_faults: u64,
    pub voluntary_switches: u64,
    pub involuntary_switches: u64,
}

shikumi_contract::closed_set! {
    /// where a held line's counts begin.
    CountedSince {
        Woke = "woke": "the worker's last wake, read where its park hooks read: the counts cover every poll it made since, so a non-zero count may be an earlier poll's, and a zero is exact",
        Poll = "poll": "the held poll's own start, read on every poll where the trace asks for it, as a test or a reading run does: the counts are the poll's alone",
    }
}

/// what the kernel counted of a held poll's worker, and from when.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub since: CountedSince,
    pub usage: Usage,
}

/// a stretch of a thread's time known only as closely as its readings either side tell it: no less
/// than `least_ns` and no more than `most_ns`, which reading one checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawBound", into = "RawBound")]
pub struct Bound {
    least_ns: u64,
    most_ns: u64,
}

/// how long a thread spent runnable and waiting for a CPU across a stretch.
pub type CpuWait = Bound;

/// how long a poll ran on its thread's CPU: a busy poll's own work, the poll less the watched
/// polls inside it, or a held poll whole. the rest of that wall it was off its CPU.
pub type OnCpu = Bound;

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "Bound")]
struct RawBound {
    least_ns: u64,
    most_ns: u64,
}

impl TryFrom<RawBound> for Bound {
    type Error = ContractError;

    fn try_from(raw: RawBound) -> Result<Self, Self::Error> {
        Self::new(raw.least_ns, raw.most_ns).ok_or_else(|| {
            ContractError::new(format!(
                "a bound of at least {} ns and at most {} ns",
                raw.least_ns, raw.most_ns
            ))
        })
    }
}

impl From<Bound> for RawBound {
    fn from(bound: Bound) -> Self {
        Self {
            least_ns: bound.least_ns,
            most_ns: bound.most_ns,
        }
    }
}

impl Bound {
    /// a time of at least `least_ns` and at most `most_ns`, or none where the least passes the
    /// most.
    pub fn new(least_ns: u64, most_ns: u64) -> Option<Self> {
        (least_ns <= most_ns).then_some(Self { least_ns, most_ns })
    }

    pub fn least_ns(self) -> u64 {
        self.least_ns
    }

    pub fn most_ns(self) -> u64 {
        self.most_ns
    }

    /// whether it fits inside a poll from `began_ns` to `ended_ns`.
    fn fits(self, began_ns: u64, ended_ns: u64) -> bool {
        self.most_ns <= ended_ns.saturating_sub(began_ns)
    }

    /// a poll's own work's time on its CPU, from its thread's readings `before` it began and
    /// `after` it ended, each with its clock, its stretch from `from_ns` to `to_ns`, and
    /// `inner_ns` of it spent in the watched polls inside it. a thread is either on its CPU or
    /// off it as the clock runs, so the readings' time off it can't be the poll's own work, and
    /// what they count on it can't be more than the poll's own wall. none where the readings
    /// aren't one thread's, fall, or don't bracket the poll.
    pub(crate) fn on_cpu_across(
        (before_ns, before): (u64, Schedstat),
        (from_ns, to_ns): (u64, u64),
        inner_ns: u64,
        (after_ns, after): (u64, Schedstat),
    ) -> Option<Self> {
        if before.thread != after.thread || before_ns > from_ns || to_ns > after_ns {
            return None;
        }
        let on_ns = after.on_cpu_ns.checked_sub(before.on_cpu_ns)?;
        let off_ns = (after_ns - before_ns).saturating_sub(on_ns);
        let wall_ns = to_ns - from_ns;
        let own_ns = wall_ns.saturating_sub(inner_ns);
        let most_ns = on_ns.min(own_ns);
        let least_ns = wall_ns
            .saturating_sub(off_ns)
            .saturating_sub(inner_ns)
            .min(most_ns);
        Self::new(least_ns, most_ns)
    }
}

impl Usage {
    /// what the thread counted from `earlier`, a reading of its own, to this one.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            minor_faults: self.minor_faults.saturating_sub(earlier.minor_faults),
            major_faults: self.major_faults.saturating_sub(earlier.major_faults),
            voluntary_switches: self
                .voluntary_switches
                .saturating_sub(earlier.voluntary_switches),
            involuntary_switches: self
                .involuntary_switches
                .saturating_sub(earlier.involuntary_switches),
        }
    }
}

/// whether a wait line of `kind` may carry its poll's time on a CPU: a busy line its own work's,
/// a held line the whole poll's.
fn carries_on_cpu(kind: WaitKind) -> bool {
    matches!(kind, WaitKind::Busy | WaitKind::Held)
}

impl WaitLine {
    pub fn new(
        kind: WaitKind,
        site: Option<WakeSite>,
        what: Option<Text>,
        (asked_ns, began_ns, ended_ns): (u64, u64, u64),
    ) -> Result<Self, ContractError> {
        Self::checked(
            (kind, site, None, None),
            Times {
                asked_ns,
                began_ns,
                ended_ns,
            },
            Rare {
                what,
                ..Rare::default()
            }
            .boxed(),
        )
    }

    /// the line of a wait of `kind` from `site`, made for `task` and held on `thread`, between
    /// `times`, carrying `rare`, or the rule they break.
    fn checked(
        (kind, site, task, thread): (WaitKind, Option<WakeSite>, Option<u64>, Option<u32>),
        times: Times,
        rare: Option<Box<Rare>>,
    ) -> Result<Self, ContractError> {
        let Times {
            asked_ns,
            began_ns,
            ended_ns,
        } = times;
        let (counts, cpu_wait, on_cpu) = rare.as_deref().map_or((None, None, None), |rare| {
            (rare.counts, rare.cpu_wait, rare.on_cpu)
        });
        if let Some(on_cpu) = on_cpu {
            if !carries_on_cpu(kind) {
                return Err(ContractError::new(format!(
                    "a {kind} wait carries a time on a CPU, which only a busy or held poll's line \
                     does"
                )));
            }
            if !on_cpu.fits(began_ns, ended_ns) {
                return Err(ContractError::new(format!(
                    "a {kind} poll from {began_ns} ns to {ended_ns} ns ran on its CPU up to {} \
                     ns, past its length",
                    on_cpu.most_ns()
                )));
            }
        }
        if let Some(unfinished_ns) = rare.as_deref().and_then(|rare| rare.unfinished_wait_ns) {
            if kind != WaitKind::Held {
                return Err(ContractError::new(format!(
                    "a {kind} wait carries an unfinished wait for a CPU, which only a held poll's \
                     line does"
                )));
            }
            if unfinished_ns.get() > ended_ns.saturating_sub(began_ns) {
                return Err(ContractError::new(format!(
                    "a held poll from {began_ns} ns to {ended_ns} ns has an unfinished wait of up \
                     to {unfinished_ns} ns, past its length"
                )));
            }
        }
        if counts.is_some() && kind != WaitKind::Held {
            return Err(ContractError::new(format!(
                "a {kind} wait carries a thread's counts, which only a held poll's line does"
            )));
        }
        if let Some(cpu_wait) = cpu_wait {
            if kind != WaitKind::Held {
                return Err(ContractError::new(format!(
                    "a {kind} wait carries a wait for a CPU, which only a held poll's line does"
                )));
            }
            if !cpu_wait.fits(began_ns, ended_ns) {
                return Err(ContractError::new(format!(
                    "a held poll from {began_ns} ns to {ended_ns} ns waited for a CPU up to {} \
                     ns, past its length",
                    cpu_wait.most_ns()
                )));
            }
        }
        if !(asked_ns <= began_ns && began_ns <= ended_ns) {
            return Err(ContractError::new(format!(
                "a {kind} wait was asked at {asked_ns} ns, began at {began_ns} ns and ended at \
                 {ended_ns} ns, out of order"
            )));
        }
        if kind != WaitKind::Job && began_ns != asked_ns {
            return Err(ContractError::new(format!(
                "a {kind} wait began at {began_ns} ns, after its ask at {asked_ns} ns, which only \
                 a job's does"
            )));
        }
        Ok(Self {
            kind,
            site,
            task,
            thread,
            asked_ns,
            began_ns,
            ended_ns,
            rare,
        })
    }

    /// what the line carries of the rare fields, none of them on most lines.
    fn rare(&self) -> Rare {
        self.rare.as_deref().cloned().unwrap_or_default()
    }

    /// the line, with what its worker's thread counted over the poll it held, and from when.
    pub fn with_counts(self, counts: Option<Counts>) -> Self {
        let rare = Rare {
            counts,
            ..self.rare()
        }
        .boxed();
        Self { rare, ..self }
    }

    /// the line, with the outermost watched task whose poll polled its own task.
    pub fn with_within(self, within: Option<u64>) -> Self {
        let rare = Rare {
            within,
            ..self.rare()
        }
        .boxed();
        Self { rare, ..self }
    }

    /// the outermost watched task whose poll polled the wait's task, which waits on it as its
    /// own. none where the task ran on its own, and in a trace written before lines said.
    pub fn within(&self) -> Option<u64> {
        self.rare.as_deref().and_then(|rare| rare.within)
    }

    /// what the held poll's worker counted, and from when. none on every other line, and on a
    /// held line whose kernel doesn't count it.
    pub fn counts(&self) -> Option<Counts> {
        self.rare.as_deref().and_then(|rare| rare.counts)
    }

    /// the line, with how long its worker waited for a CPU across the poll it held, or none
    /// where that would make the line one no reader takes: on a line that isn't held, or past
    /// the poll's own length.
    pub fn with_cpu_wait(self, cpu_wait: Option<CpuWait>) -> Option<Self> {
        let rare = Rare {
            cpu_wait,
            ..self.rare()
        }
        .boxed();
        let times = self.times();
        Self::checked((self.kind, self.site, self.task, self.thread), times, rare).ok()
    }

    /// how long the held poll's worker waited for a CPU across it, as its readings either side
    /// tell. none on every other line, and on a held line whose worker had no reading before it.
    pub fn cpu_wait(&self) -> Option<CpuWait> {
        self.rare.as_deref().and_then(|rare| rare.cpu_wait)
    }

    /// the line, with the most its worker may have been waiting for a CPU as the trace ended, or
    /// none where that would make the line one no reader takes: on a line that isn't held, or past
    /// the poll's own length.
    pub fn with_unfinished_wait(self, unfinished_wait_ns: Option<NonZeroU64>) -> Option<Self> {
        let rare = Rare {
            unfinished_wait_ns,
            ..self.rare()
        }
        .boxed();
        let times = self.times();
        Self::checked((self.kind, self.site, self.task, self.thread), times, rare).ok()
    }

    /// the most the held poll's worker may have been waiting for a CPU as the trace ended, which
    /// no counter holds until the wait is over. none on every other line, on a poll that ended
    /// before its trace, and where the worker was seen not to wait.
    pub fn unfinished_wait_ns(&self) -> Option<NonZeroU64> {
        self.rare
            .as_deref()
            .and_then(|rare| rare.unfinished_wait_ns)
    }

    /// the line, with how long its busy poll's own work ran on its CPU, or none where that would
    /// make the line one no reader takes: on a line neither busy nor held, or past the poll's own
    /// length.
    pub fn with_on_cpu(self, on_cpu: Option<OnCpu>) -> Option<Self> {
        let rare = Rare {
            on_cpu,
            ..self.rare()
        }
        .boxed();
        let times = self.times();
        Self::checked((self.kind, self.site, self.task, self.thread), times, rare).ok()
    }

    /// how long the busy poll's own work, or the held poll, ran on its CPU, as its thread's
    /// readings either side tell. none on every other line, on a poll's line whose thread had no
    /// reading before it, and on a line of a trace written before its kind said.
    pub fn on_cpu(&self) -> Option<OnCpu> {
        self.rare.as_deref().and_then(|rare| rare.on_cpu)
    }

    /// the line, made for the watched task numbered `task`.
    pub fn with_task(self, task: Option<u64>) -> Self {
        Self { task, ..self }
    }

    /// the line, held on the runtime worker whose thread id is `thread`.
    pub fn with_thread(self, thread: Option<u32>) -> Self {
        Self { thread, ..self }
    }

    /// the runtime worker a held line's poll held, by its thread id. none on every other line.
    pub fn thread(&self) -> Option<u32> {
        self.thread
    }

    fn times(&self) -> Times {
        Times {
            asked_ns: self.asked_ns,
            began_ns: self.began_ns,
            ended_ns: self.ended_ns,
        }
    }

    pub fn kind(&self) -> WaitKind {
        self.kind
    }

    /// the watched task the wait was made for, by the number its trace gave it: the task that
    /// started a job or polled the busy poll, the one a sleep, a lock take or a retry was made in.
    /// none where no watched task was running it.
    pub fn task(&self) -> Option<u64> {
        self.task
    }

    /// the code the wait came from, where it's known: a job's start, a sleep's or a task's.
    pub fn site(&self) -> Option<&WakeSite> {
        self.site.as_ref()
    }

    /// what was waited on, where it has a name: a lock file, or a database's statement.
    pub fn what(&self) -> Option<&Text> {
        self.rare.as_deref().and_then(|rare| rare.what.as_ref())
    }

    pub fn asked_ns(&self) -> u64 {
        self.asked_ns
    }

    /// when it began: a job's take by a pool thread, and every other wait's ask.
    pub fn began_ns(&self) -> u64 {
        self.began_ns
    }

    pub fn ended_ns(&self) -> u64 {
        self.ended_ns
    }
}

/// a wait line as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawWaitLine {
    /// what was waited on. it's named apart from the line's own `kind`, which is `wait`.
    on: WaitKind,
    /// the code the wait came from. null where nothing named it.
    #[serde(deserialize_with = "Option::deserialize")]
    site: Option<WakeSite>,
    /// what was waited on, a lock file or a statement. null for a wait with no such name.
    #[serde(deserialize_with = "Option::deserialize")]
    what: Option<Text>,
    /// the watched task the wait was made for, by the number the trace gave it. null where no
    /// watched task ran it.
    #[serde(default)]
    task: Option<u64>,
    /// the runtime worker whose poll a held wait line held, by its thread id. null on every other
    /// line.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    thread: Option<u32>,
    /// when it was asked, in nanoseconds after the trace started.
    asked_ns: u64,
    /// when it began, a job's take by a pool thread or every other wait's ask, as asked_ns is.
    began_ns: u64,
    /// when it ended, as asked_ns is.
    ended_ns: u64,
    /// what the held poll's worker counted, and from when, on a held line whose kernel counts it.
    /// null on every other line.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    counts: Option<Counts>,
    /// how long the held poll's worker waited for a CPU across it, on a held line whose worker
    /// had a reading before the poll. null on every other line.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    cpu_wait: Option<CpuWait>,
    /// how long the busy poll's own work, or the held poll, ran on its CPU, on a busy or held line
    /// whose thread had a reading before the poll. null on every other line, and left out by a
    /// trace from before lines of its kind said, whose lines say nothing of their CPU.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    on_cpu: Option<OnCpu>,
    /// the outermost watched task whose poll polled `task`, where the wait's task is a future
    /// polled inside another's, which waits on it as its own. null where the task ran on its own,
    /// and left out by a trace from before lines said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    within: Option<u64>,
    /// the most a held poll still under way as the trace ended may have been waiting for a CPU
    /// then, which the kernel counts only once such a wait is over. null on every other line, and
    /// left out by a trace from before lines said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    unfinished_wait_ns: Option<NonZeroU64>,
}

impl TryFrom<RawWaitLine> for WaitLine {
    type Error = ContractError;

    fn try_from(raw: RawWaitLine) -> Result<Self, Self::Error> {
        Self::checked(
            (raw.on, raw.site, raw.task, raw.thread),
            Times {
                asked_ns: raw.asked_ns,
                began_ns: raw.began_ns,
                ended_ns: raw.ended_ns,
            },
            Rare {
                what: raw.what,
                counts: raw.counts,
                cpu_wait: raw.cpu_wait,
                on_cpu: raw.on_cpu,
                unfinished_wait_ns: raw.unfinished_wait_ns,
                within: raw.within,
            }
            .boxed(),
        )
    }
}

impl From<WaitLine> for RawWaitLine {
    fn from(line: WaitLine) -> Self {
        let Rare {
            what,
            counts,
            cpu_wait,
            on_cpu,
            unfinished_wait_ns,
            within,
        } = line.rare.map(|rare| *rare).unwrap_or_default();
        Self {
            on: line.kind,
            site: line.site,
            what,
            task: line.task,
            thread: line.thread,
            asked_ns: line.asked_ns,
            began_ns: line.began_ns,
            ended_ns: line.ended_ns,
            counts,
            cpu_wait,
            on_cpu,
            within,
            unfinished_wait_ns,
        }
    }
}

/// a lock line: a lock file the build held, from when its take held it to when it let it go, with
/// where it was taken. a lock still held as the trace finished has no release, as a process that
/// ends holding one leaves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawLockLine", into = "RawLockLine")]
pub struct LockLine {
    path: Text,
    site: Option<WakeSite>,
    task: Option<u64>,
    step: Option<Step>,
    taken_ns: u64,
    released_ns: Option<u64>,
}

impl LockLine {
    /// the line, its release none for a lock still held as the trace finished, or the rule its
    /// times break.
    pub fn new(
        path: Text,
        (site, task, step): (Option<WakeSite>, Option<u64>, Option<Step>),
        taken_ns: u64,
        released_ns: Option<u64>,
    ) -> Result<Self, ContractError> {
        if let Some(released_ns) = released_ns
            && released_ns < taken_ns
        {
            return Err(ContractError::new(format!(
                "the lock {} was let go at {released_ns} ns, before its take at {taken_ns} ns",
                path.as_str()
            )));
        }
        Ok(Self {
            path,
            site,
            task,
            step,
            taken_ns,
            released_ns,
        })
    }

    /// the lock file, as its taker named it.
    pub fn path(&self) -> &Text {
        &self.path
    }

    /// the code that asked for the take, where it's known.
    pub fn site(&self) -> Option<&WakeSite> {
        self.site.as_ref()
    }

    /// the watched task the take was made for. none where no watched task ran it.
    pub fn task(&self) -> Option<u64> {
        self.task
    }

    /// the step the take was made under: that of the shortest span of the take's task, or of no
    /// task for a take outside every task, that covers the take. none where no such span does.
    pub fn step(&self) -> Option<Step> {
        self.step
    }

    pub fn taken_ns(&self) -> u64 {
        self.taken_ns
    }

    /// none for a lock still held as the trace finished.
    pub fn released_ns(&self) -> Option<u64> {
        self.released_ns
    }
}

/// a lock line as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawLockLine {
    /// the lock file, as its taker named it.
    path: Text,
    /// the code that asked for the take. null where nothing named it.
    #[serde(deserialize_with = "Option::deserialize")]
    site: Option<WakeSite>,
    /// the watched task the take was made for, by the number the trace gave it. null where no
    /// watched task ran it.
    #[serde(deserialize_with = "Option::deserialize")]
    task: Option<u64>,
    /// the step of the shortest span of the take's task, or of no task for a take outside every
    /// task, that covers the take. null where none does.
    #[serde(deserialize_with = "Option::deserialize")]
    step: Option<Step>,
    /// when the take held the lock, in nanoseconds after the trace started.
    taken_ns: u64,
    /// when the lock was let go, as taken_ns is. null for a lock still held as the trace
    /// finished.
    #[serde(deserialize_with = "Option::deserialize")]
    released_ns: Option<u64>,
}

impl TryFrom<RawLockLine> for LockLine {
    type Error = ContractError;

    fn try_from(raw: RawLockLine) -> Result<Self, Self::Error> {
        Self::new(
            raw.path,
            (raw.site, raw.task, raw.step),
            raw.taken_ns,
            raw.released_ns,
        )
    }
}

impl From<LockLine> for RawLockLine {
    fn from(line: LockLine) -> Self {
        Self {
            path: line.path,
            site: line.site,
            task: line.task,
            step: line.step,
            taken_ns: line.taken_ns,
            released_ns: line.released_ns,
        }
    }
}

shikumi_contract::closed_set! {
    /// what a wake line marks: one of the build's workers parking and coming back, which its
    /// runtime's park and unpark hooks record, and which of the gatherer's inputs it took, which
    /// the gatherer records as it takes one.
    WakeSource {
        Park = "park": "the worker is about to park, with no task it can run",
        Woke = "woke": "the worker came back from a park in which it blocked: the kernel counted a voluntary switch of the thread while it was parked",
        Ready = "ready": "the worker came back from a park without blocking: the runtime had work pending, or its driver had events ready at once",
        Unmeasured = "unmeasured": "the worker came back from a park, on a platform whose kernel doesn't say whether it blocked",
        GathererArrival = "gatherer-arrival": "the gatherer took owned outputs the units sent",
        GathererDone = "gatherer-done": "the gatherer took the units' end: every unit is done, so what it held for after the compilers goes to the cache",
        GathererNeed = "gatherer-need": "the gatherer took a derivation build's ask for the outputs it reads, which it publishes",
        GathererStop = "gatherer-stop": "the gatherer took the build's stop",
    }
}

impl WakeSource {
    /// whether the line marks a worker coming back from a park, which alone says what
    /// woke it.
    pub fn unparks(self) -> bool {
        match self {
            Self::Woke | Self::Ready | Self::Unmeasured => true,
            Self::Park
            | Self::GathererArrival
            | Self::GathererDone
            | Self::GathererNeed
            | Self::GathererStop => false,
        }
    }
}

shikumi_contract::closed_set! {
    /// what ended a park of one of the build's workers: where a watched task's wake was fired,
    /// marked as it's fired, or, with none, what the unpark hook finds of the rest.
    WokenBy {
        Thread = "thread": "a watched task was woken from a thread outside the runtime and the data-parallel pool, such as one of Shikumi's own, which names where it was started if Shikumi named it",
        Blocking = "blocking": "a watched task was woken from the runtime's blocking pool: a job given to it finished, or fired a wake as it ran",
        Pool = "pool": "a watched task was woken from the data-parallel pool: a batch handed to it finished, or fired a wake as it ran",
        Driver = "driver": "a watched task was woken by the runtime's driver, on the worker while it was parked: an I/O resource turned ready, a signal arrived or a timer fired, which the runtime doesn't say",
        Unwatched = "unwatched": "no watched wake was left for this unpark, and a task no wrapper watches waited in the runtime's queue for wakes from other threads",
        Unseen = "unseen": "no watched wake was left for this unpark, and no task waited in the runtime's queue for wakes from other threads: an unwatched task's driver wake, the driver's own wake as a timer or an I/O resource is registered, a wake whose task had run before the park, a watched wake another worker's unpark named first, whose work spilled over to this one, or a watched wake the driver fired while a running worker polled it without parking",
    }
}

impl WokenBy {
    /// whether the wake came from where a site can name it: a job one of the process's pools ran,
    /// named by the call that started it, or a thread Shikumi started, named by where it did.
    pub fn sited(self) -> bool {
        match self {
            Self::Blocking | Self::Pool | Self::Thread => true,
            Self::Driver | Self::Unwatched | Self::Unseen => false,
        }
    }
}

/// a call in the source, as a line names one: what handed a job to its pool or started a thread,
/// what a wait's poll was spawned by, or what took a lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WakeSite {
    /// the source file as the compiler was given it, from the workspace's root for Shikumi's own
    /// crates.
    pub file: Cow<'static, str>,
    pub line: NonZeroU32,
}

impl fmt::Display for WakeSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}

impl WakeSite {
    /// `site` as a reader names it: its `file:line`, or an unnamed call where there's none.
    pub fn named(site: Option<&Self>) -> String {
        site.map_or_else(|| "an unnamed call".to_owned(), ToString::to_string)
    }
}

/// a wake line. only an unpark says what woke the thread, and only one woken by a pool's job
/// or a thread Shikumi named where that was started, which reading one checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawWakeLine", into = "RawWakeLine")]
pub struct WakeLine {
    pub source: WakeSource,
    /// when it happened, in nanoseconds after the trace started.
    pub at_ns: u64,
    /// what ended the park an unpark line marks. none for every other line, and for an unpark in
    /// a trace written before unparks said.
    pub by: Option<WokenBy>,
    /// where the job or the thread whose wake ended the park was started. none for a wake nothing
    /// of shikumi-parallel's fired, and in a trace written before wakes said.
    pub site: Option<WakeSite>,
    /// the counters of the worker that parked or came back, read beside its time. a late step's
    /// wait for a CPU is read from its worker's readings, and a park is one. none for a line no
    /// worker wrote, and in a trace written before wake lines carried them.
    pub counters: Option<Schedstat>,
}

/// a wake line as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawWakeLine {
    source: WakeSource,
    /// when it happened, in nanoseconds after the trace started.
    at_ns: u64,
    /// what ended the park an unpark line marks. null on every other line. a trace from before
    /// unparks said leaves it out.
    #[serde(default)]
    by: Option<WokenBy>,
    /// where the job or the thread whose wake ended the park was started, on an unpark woken by the
    /// blocking pool, the data-parallel pool or a thread Shikumi named. null where no start named
    /// it. a trace from before wakes said leaves it out.
    #[serde(default)]
    site: Option<WakeSite>,
    /// the counters of the worker that parked or came back, read beside its time. null on a
    /// line no worker wrote. a trace from before wake lines carried them leaves it out.
    #[serde(default)]
    counters: Option<Schedstat>,
}

impl TryFrom<RawWakeLine> for WakeLine {
    type Error = ContractError;

    fn try_from(raw: RawWakeLine) -> Result<Self, Self::Error> {
        match (raw.by, &raw.site) {
            (Some(by), _) if !raw.source.unparks() => Err(ContractError::new(format!(
                "a {} wake line says it was woken by {by}, which only an unpark says",
                raw.source
            ))),
            (by, Some(site)) if !by.is_some_and(WokenBy::sited) => {
                Err(ContractError::new(format!(
                    "a wake line woken by {} names the site {}:{}, which only a wake from a pool's \
                     job or a thread has",
                    by.map_or("nothing", WokenBy::as_str),
                    site.file,
                    site.line
                )))
            }
            (_, Some(site)) if !shikumi_contract::is_text(&site.file) => Err(ContractError::new(
                format!("a wake line's site names the blank file {:?}", site.file),
            )),
            _ => Ok(Self {
                source: raw.source,
                at_ns: raw.at_ns,
                by: raw.by,
                site: raw.site,
                counters: raw.counters,
            }),
        }
    }
}

impl From<WakeLine> for RawWakeLine {
    fn from(line: WakeLine) -> Self {
        Self {
            source: line.source,
            at_ns: line.at_ns,
            by: line.by,
            site: line.site,
            counters: line.counters,
        }
    }
}

/// where a build's waits are recorded from, on any thread, a blocking job's included, so a
/// job holds no reference to the trace. a wait recorded after the trace
/// is finished isn't the build's, so it's left out, as a wake is.
#[derive(Debug, Clone)]
pub struct Waits {
    start_ns: u64,
    log: Arc<parted::Parted<Pending>>,
    /// each watched task whose future was first polled inside another's, by the task polling it:
    /// one entry a nested future, made at its first poll. a thread off its CPU while it adds one
    /// holds another thread's nested first poll, inside that poll, once per nested future.
    nested: Arc<std::sync::Mutex<std::collections::HashMap<u64, u64>>>,
    /// a thread off its CPU while it records a take or a release holds another thread's, once per
    /// take and once per release.
    locks: Arc<std::sync::Mutex<Locks>>,
}

/// the build's lock holds until the trace finishes.
#[derive(Debug, Default)]
struct Locks {
    /// the number the next take gets, which its release finds it by.
    next: u64,
    /// held now, by their numbers.
    open: std::collections::HashMap<u64, HeldLock>,
    let_go: Vec<HeldLock>,
    /// a take or a release once the trace finished isn't the build's.
    finished: bool,
}

/// a lock's hold as its record keeps it until the trace finishes, its times offsets from the
/// trace's start.
#[derive(Debug)]
struct HeldLock {
    path: String,
    site: Option<&'static std::panic::Location<'static>>,
    task: Option<u64>,
    taken: u64,
    released: Option<u64>,
}

impl HeldLock {
    /// the hold's line, its step that of the shortest of `spans` of its task that covers its
    /// take, a take outside every task under a span recorded outside every task, as an owner's
    /// are. none where its path can't be a line's.
    fn line(self, spans: &[Span]) -> Option<LockLine> {
        let step = spans
            .iter()
            .filter(|span| {
                span.task() == self.task
                    && span.start_ns() <= self.taken
                    && self.taken <= span.end_ns()
            })
            .min_by_key(|span| span.end_ns() - span.start_ns())
            .map(Span::step);
        LockLine::new(
            Text::new(self.path).ok()?,
            (site_of(self.site), self.task, step),
            self.taken,
            self.released,
        )
        .ok()
    }
}

/// a lock the trace saw taken: dropped as the lock goes, it records the release.
#[derive(Debug)]
pub struct LockHeld {
    waits: Waits,
    /// none for a take the trace left out.
    number: Option<u64>,
}

impl Drop for LockHeld {
    fn drop(&mut self) {
        let Some(number) = self.number else {
            return;
        };
        let released = monotonic_ns().saturating_sub(self.waits.start_ns);
        // a poisoned mutex is a panic elsewhere. a release isn't worth a second one in a drop.
        if let Ok(mut locks) = self.waits.locks.lock()
            && let Some(mut holding) = locks.open.remove(&number)
        {
            holding.released = Some(released.max(holding.taken));
            locks.let_go.push(holding);
        }
    }
}

/// a caller's location as a line's site. none for one whose line the compiler gave as 0.
fn site_of(site: Option<&'static std::panic::Location<'static>>) -> Option<WakeSite> {
    site.and_then(|site| {
        Some(WakeSite {
            file: Cow::Borrowed(site.file()),
            line: NonZeroU32::new(site.line())?,
        })
    })
}

/// a wait as its record keeps it until the trace finishes, which makes its [`WaitLine`]. it's
/// smaller than the line, as the size tests hold it. every record writes its entry into memory its
/// thread's part hasn't touched before, and each new page of that costs a fault. what only some
/// waits carry is boxed apart, as the line keeps it.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    /// offsets from the trace's start.
    asked: u64,
    began: u64,
    ended: u64,
    task: Option<u64>,
    site: Option<&'static std::panic::Location<'static>>,
    thread: Option<u32>,
    kind: WaitKind,
    rare: Option<Box<Rare>>,
}

/// the watched task a wait was made for, and what a held or busy poll's line adds.
///
/// - a held poll adds the worker it held, by its thread id, what that worker counted over it, how
///   long it waited for a CPU across it and how long it ran on one, and how long more it may have
///   been waiting where the trace ended before the poll did.
/// - a busy poll adds how long its own work ran on its CPU.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Tags {
    pub(crate) task: Option<u64>,
    pub(crate) thread: Option<u32>,
    pub(crate) counts: Option<Counts>,
    pub(crate) cpu_wait: Option<CpuWait>,
    pub(crate) on_cpu: Option<OnCpu>,
    pub(crate) unfinished_wait_ns: Option<NonZeroU64>,
}

/// a wait's three monotonic-clock readings, or offsets from a trace's start: its ask, its begin
/// and its end.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Times {
    pub(crate) asked_ns: u64,
    pub(crate) began_ns: u64,
    pub(crate) ended_ns: u64,
}

impl Pending {
    /// the wait's line, or none where no reader would take it.
    fn line(self) -> Option<WaitLine> {
        let site = site_of(self.site);
        let mut rare = self.rare;
        // counts or a range a line of its kind can't carry, or a range the hook got wrong, would
        // make the line one no reader takes, so it goes without them.
        if let Some(rare) = rare.as_deref_mut() {
            let held = self.kind == WaitKind::Held;
            rare.counts = rare.counts.filter(|_| held);
            rare.cpu_wait = rare
                .cpu_wait
                .filter(|cpu_wait| held && cpu_wait.fits(self.began, self.ended));
            rare.unfinished_wait_ns = rare
                .unfinished_wait_ns
                .filter(|wait| held && wait.get() <= self.ended.saturating_sub(self.began));
            let polled = carries_on_cpu(self.kind);
            rare.on_cpu = rare
                .on_cpu
                .filter(|on_cpu| polled && on_cpu.fits(self.began, self.ended));
        }
        let rare = rare.filter(|rare| **rare != Rare::default());
        WaitLine::checked(
            (self.kind, site, self.task, self.thread),
            Times {
                asked_ns: self.asked,
                began_ns: self.began,
                ended_ns: self.ended,
            },
            rare,
        )
        .ok()
    }
}

impl Waits {
    /// records that the watched task `task`'s future was first polled inside `parent`'s poll.
    pub(crate) fn nested(&self, task: u64, parent: u64) {
        if let Ok(mut nested) = self.nested.lock() {
            nested.entry(task).or_insert(parent);
        }
    }

    /// the outermost task `task`'s future was polled inside, through every task between. none for
    /// a task that ran on its own.
    fn outermost(nested: &std::collections::HashMap<u64, u64>, task: u64) -> Option<u64> {
        let mut at = *nested.get(&task)?;
        // a chain of nested futures is as deep as a build's code nests them. the bound only stops
        // a cycle a broken record could make.
        for _ in 0..nested.len() {
            match nested.get(&at) {
                Some(&parent) => at = parent,
                None => break,
            }
        }
        Some(at)
    }

    /// records a wait of `kind` from `site` on `what`, made for the watched task `task`, between
    /// three monotonic-clock readings: its ask, its begin and its end, taken no earlier than each
    /// other. one from before the trace's start is left out, as a tool's is, and a wait isn't
    /// worth failing the build over.
    pub fn record(
        &self,
        kind: WaitKind,
        site: Option<&'static std::panic::Location<'static>>,
        what: Option<&str>,
        task: Option<u64>,
        (asked_ns, began_ns, ended_ns): (u64, u64, u64),
    ) {
        let times = Times {
            asked_ns,
            began_ns,
            ended_ns,
        };
        let tags = Tags {
            task,
            ..Tags::default()
        };
        self.record_on(kind, site, what, tags, times);
    }

    /// [`Waits::record_on`] for a poll that `take` takes for this record, which it does only while
    /// the trace is open.
    pub(crate) fn record_taking(
        &self,
        kind: WaitKind,
        site: Option<&'static std::panic::Location<'static>>,
        tags: Tags,
        times: Times,
        take: impl FnOnce() -> bool,
    ) {
        if let Some(pending) = self.pending(kind, site, None, tags, times) {
            let _ = self.log.push_taking(pending, take, &mut |_| {});
        }
    }

    /// [`Waits::record`], with what `tags` adds of a busy poll's.
    pub(crate) fn record_on(
        &self,
        kind: WaitKind,
        site: Option<&'static std::panic::Location<'static>>,
        what: Option<&str>,
        tags: Tags,
        times: Times,
    ) {
        self.record_marking(kind, site, what, tags, times, &mut |_| {});
    }

    /// [`Waits::record_on`], passing `mark` each moment of the record it reaches, which the
    /// cost module times the record's parts between.
    pub(crate) fn record_marking(
        &self,
        kind: WaitKind,
        site: Option<&'static std::panic::Location<'static>>,
        what: Option<&str>,
        tags: Tags,
        times: Times,
        mark: &mut impl FnMut(parted::Mark),
    ) {
        if let Some(pending) = self.pending(kind, site, what, tags, times) {
            mark(parted::Mark::Made);
            // its number orders it among the trace's lines, which the log keeps itself.
            let _ = self.log.push_marking(pending, mark);
        }
    }

    /// the wait a record appends, its times made offsets from the trace's start. none for a wait
    /// from before it. whether a line holds its times is settled as the trace finishes.
    pub(crate) fn pending(
        &self,
        kind: WaitKind,
        site: Option<&'static std::panic::Location<'static>>,
        what: Option<&str>,
        Tags {
            task,
            thread,
            counts,
            cpu_wait,
            on_cpu,
            unfinished_wait_ns,
        }: Tags,
        Times {
            asked_ns,
            began_ns,
            ended_ns,
        }: Times,
    ) -> Option<Pending> {
        let began_ns = began_ns.max(asked_ns);
        let ended_ns = ended_ns.max(began_ns);
        let (Some(asked), Some(began), Some(ended)) = (
            asked_ns.checked_sub(self.start_ns),
            began_ns.checked_sub(self.start_ns),
            ended_ns.checked_sub(self.start_ns),
        ) else {
            return None;
        };
        let rare = Rare {
            what: what.and_then(|what| Text::new(what).ok()),
            counts,
            cpu_wait,
            on_cpu,
            unfinished_wait_ns,
            within: None,
        }
        .boxed();
        Some(Pending {
            asked,
            began,
            ended,
            task,
            site,
            thread,
            kind,
            rare,
        })
    }

    /// records a take of the lock file at `path` from `site`, between when its taker asked for it
    /// and when it held it, whether another holder had it or not, and starts its hold, which
    /// lasts until what it returns is dropped.
    pub fn record_lock(
        &self,
        path: &std::path::Path,
        site: Option<&'static std::panic::Location<'static>>,
        asked_ns: u64,
        held_ns: u64,
    ) -> LockHeld {
        let held_ns = held_ns.max(asked_ns);
        let (path, task) = (path.to_string_lossy(), shikumi_parallel::owner());
        self.record(
            WaitKind::Lock,
            site,
            Some(&path),
            task,
            (asked_ns, asked_ns, held_ns),
        );
        let number = held_ns.checked_sub(self.start_ns).and_then(|taken| {
            let mut locks = self.locks.lock().ok()?;
            if locks.finished {
                return None;
            }
            let number = locks.next;
            locks.next += 1;
            locks.open.insert(
                number,
                HeldLock {
                    path: path.into_owned(),
                    site,
                    task,
                    taken,
                    released: None,
                },
            );
            Some(number)
        });
        LockHeld {
            waits: self.clone(),
            number,
        }
    }

    /// `shikumi_state::lock::take`'s `on_wait`, which records the take of the lock it's given, as
    /// taken at its own caller. it reads the clock as the take starts. what it returns reads it
    /// again and records the take once the lock is held, and the hold until the lock goes.
    /// boxed, since a closure can't name the closure it returns.
    #[track_caller]
    pub fn on_wait(
        &self,
    ) -> impl FnOnce(&std::path::Path) -> Box<dyn FnOnce() -> LockHeld + Send> + Clone + Send + 'static
    {
        let (waits, site) = (self.clone(), std::panic::Location::caller());
        move |path| {
            let (path, asked_ns) = (path.to_owned(), monotonic_ns());
            Box::new(move || waits.record_lock(&path, Some(site), asked_ns, monotonic_ns()))
        }
    }

    /// every hold recorded, in the order taken, those still held without a release, and no take
    /// or release after this is recorded.
    fn finish_locks(&self) -> Vec<HeldLock> {
        let Ok(mut locks) = self.locks.lock() else {
            return Vec::new();
        };
        locks.finished = true;
        let mut holds = std::mem::take(&mut locks.let_go);
        holds.extend(locks.open.drain().map(|(_, holding)| holding));
        holds.sort_by_key(|holding| holding.taken);
        holds
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub schema_version: TraceVersion,
    /// when the trace started, in milliseconds since the Unix epoch.
    pub started_at_unix_ms: u64,
    /// when the trace started on the machine's monotonic clock, in nanoseconds, which every
    /// process on the machine shares: what puts the trace's spans on the clock of a process that
    /// timed the build, to the nanosecond.
    pub started_at_monotonic_ns: u64,
}

/// one run of a step, with what let it start. a step whose runs overlap, such as units compiling
/// side by side, has a span per run. it ends no earlier than it starts, its releases name at least
/// one piece of data or the command's start, and a resource it queued for was granted no later than
/// it started; [`Span::new`] and reading one both check that, and reading a whole trace checks that
/// each span it names came earlier and ended first.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSpan", into = "RawSpan")]
pub struct Span {
    step: Step,
    unit: Option<Text>,
    start_ns: u64,
    end_ns: u64,
    released: Vec<Release>,
    runtime_thread: Option<Scheduling>,
    stopped: bool,
    task: Option<u64>,
    thread: Option<u32>,
    /// what only a few steps' spans carry, kept apart so every other span, a trace's most, is
    /// that much smaller.
    detail: Option<Box<SpanDetail>>,
}

/// a keyed-copy stage's work over its files, each time summed over every file and every worker of
/// the pool it ran on, so the eight times add up to the workers' whole time in it: `threads` times
/// the stage's wall.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Staging {
    pub files: u64,
    pub threads: u32,
    /// the calls that made a directory, or found it made, which `directories_ns` is the time of.
    pub directory_calls: u64,
    /// making each copy's parent directories.
    pub directories_ns: u64,
    /// opening each source and reading it.
    pub reading_ns: u64,
    /// making each copy's file.
    pub creating_ns: u64,
    /// writing each copy and closing it.
    pub writing_ns: u64,
    /// the copy's time less its reads and writes: the digest's work and the copy loop's own.
    pub hashing_ns: u64,
    /// setting each copy's mode.
    pub mode_ns: u64,
    /// each file's work outside the kinds above.
    pub other_ns: u64,
    /// the workers' time in the stage with no file in hand: `threads` times the wall less every
    /// file's work.
    pub idle_ns: u64,
}

/// one kind of a keyed-copy stage's time: what its workers were doing, and its time in a stage.
pub type StagingKind = (&'static str, fn(&Staging) -> u64);

impl Staging {
    /// each kind of the stage's time, as what its workers were doing, which together are their
    /// whole time in it.
    pub const KINDS: [StagingKind; 8] = [
        ("making directories", |staging| staging.directories_ns),
        ("opening and reading sources", |staging| staging.reading_ns),
        ("creating copies", |staging| staging.creating_ns),
        ("writing and closing copies", |staging| staging.writing_ns),
        ("hashing", |staging| staging.hashing_ns),
        ("setting modes", |staging| staging.mode_ns),
        ("on other work on a file", |staging| staging.other_ns),
        ("with no file in hand", |staging| staging.idle_ns),
    ];

    /// every file's work: each kind but the workers' idle time.
    pub fn work_ns(&self) -> u64 {
        Self::KINDS.iter().map(|(_, kind)| kind(self)).sum::<u64>() - self.idle_ns
    }
}

/// two stages' work by kind added, as one stage of both's files on the larger pool would have it.
impl std::ops::Add for Staging {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            files: self.files + other.files,
            threads: self.threads.max(other.threads),
            directory_calls: self.directory_calls + other.directory_calls,
            directories_ns: self.directories_ns + other.directories_ns,
            reading_ns: self.reading_ns + other.reading_ns,
            creating_ns: self.creating_ns + other.creating_ns,
            writing_ns: self.writing_ns + other.writing_ns,
            hashing_ns: self.hashing_ns + other.hashing_ns,
            mode_ns: self.mode_ns + other.mode_ns,
            other_ns: self.other_ns + other.other_ns,
            idle_ns: self.idle_ns + other.idle_ns,
        }
    }
}

impl Span {
    pub fn new(
        step: Step,
        unit: Option<Text>,
        start_ns: u64,
        end_ns: u64,
        released: Vec<Release>,
    ) -> Result<Self, ContractError> {
        Self::try_from(RawSpan {
            step,
            unit,
            start_ns,
            end_ns,
            released,
            runtime_thread: None,
            stopped: false,
            task: None,
            thread: None,
            spread: None,
            wal_pages: None,
            copied_pages: None,
            staging: None,
        })
    }

    /// the span, saying `detail` beyond its times, unchecked against its step: for a test's span.
    pub fn with_detail(self, detail: SpanDetail) -> Self {
        Self {
            detail: detail.boxed(),
            ..self
        }
    }

    fn detail(&self) -> SpanDetail {
        self.detail.as_deref().copied().unwrap_or_default()
    }

    /// a keyed-stage span's work by kind over its files. none on every other span, on a span its
    /// run recorded without them, and in a trace written before stages said.
    pub fn staging(&self) -> Option<Staging> {
        self.detail().staging
    }

    /// the work the run spread over a pool's threads. none for a run that spread none, and in a
    /// trace written before spans said.
    pub fn spread(&self) -> Option<Spread> {
        self.detail().spread
    }

    /// the WAL's size in pages as SQLite's hook read it inside the commit this span is part of, or
    /// as a checkpoint span's checkpoint found it. none on every other span, and in a trace written
    /// before commits said.
    pub fn wal_pages(&self) -> Option<u32> {
        self.detail().wal_pages
    }

    /// the WAL's pages a checkpoint span copied into the database file, which stop at the oldest
    /// snapshot a reader held. none on every other span, and in a trace written before
    /// checkpoints said.
    pub fn copied_pages(&self) -> Option<u32> {
        self.detail().copied_pages
    }

    /// the span, recorded for the watched task numbered `task`.
    pub fn with_task(self, task: Option<u64>) -> Self {
        Self { task, ..self }
    }

    /// the span, started on the thread numbered `thread`.
    pub fn with_thread(self, thread: Option<u32>) -> Self {
        Self { thread, ..self }
    }

    /// the thread the run's start was read on, a runtime worker or any other, by its id. none for
    /// a start given without one, and in a trace written before spans said.
    pub fn thread(&self) -> Option<u32> {
        self.thread
    }

    /// the watched task the run was recorded for, by the number its trace gave it: the task being
    /// polled, or the one that started the job it was recorded in. none where no watched task
    /// ran it, and in a trace written before spans said.
    pub fn task(&self) -> Option<u64> {
        self.task
    }

    /// the span, marked as a run stopped part way or not.
    pub fn with_stopped(self, stopped: bool) -> Self {
        Self { stopped, ..self }
    }

    /// whether the run was stopped before its program's exit was read, as a failed build stops
    /// the units still running, so its end is when it stopped rather than when its step finished.
    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// the span, with its worker's counters at its start and end.
    pub fn with_runtime_thread(self, runtime_thread: Option<Scheduling>) -> Self {
        Self {
            runtime_thread,
            ..self
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }

    /// the unit the run was for. none for a step that serves the whole build, such as opening
    /// connections or one validity query over every unit.
    pub fn unit(&self) -> Option<&Text> {
        self.unit.as_ref()
    }

    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }

    pub fn end_ns(&self) -> u64 {
        self.end_ns
    }

    /// what let the run start: the data it needed and any resource it queued for.
    pub fn released(&self) -> &[Release] {
        &self.released
    }

    /// the counters of the worker the run's start and end were read on. none for a run whose
    /// start or end wasn't read on one worker, and in a trace written before spans said.
    pub fn runtime_thread(&self) -> Option<Scheduling> {
        self.runtime_thread
    }

    /// the earlier spans whose end let the run start.
    pub fn after(&self) -> impl Iterator<Item = SpanId> + '_ {
        self.released.iter().filter_map(|release| match release {
            Release::After { span } => Some(*span),
            _ => None,
        })
    }
}

/// a span as written, before its rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawSpan {
    step: Step,
    /// the unit the run was for. null for a step that serves the whole build.
    #[serde(deserialize_with = "Option::deserialize")]
    unit: Option<Text>,
    /// when the run started, in nanoseconds after the trace started.
    start_ns: u64,
    /// when the run ended, in nanoseconds after the trace started.
    end_ns: u64,
    /// what let the run start.
    released: Vec<Release>,
    /// the counters of the worker the run's start and end were read on, read beside them. null for
    /// a run whose start or end was read on another thread or in another process. a trace from
    /// before spans said leaves it out.
    #[serde(default)]
    runtime_thread: Option<Scheduling>,
    /// whether the run was stopped before its program's exit was read, as a failed build stops
    /// the units still running, its end then the moment it stopped. a trace from before 13.3
    /// leaves it out.
    #[serde(default)]
    stopped: bool,
    /// the watched task the run was recorded for, by the number the trace gave it. null where
    /// no watched task ran it. a trace from before spans said leaves it out.
    #[serde(default)]
    task: Option<u64>,
    /// the thread the run's start was read on, a runtime worker or any other, by its id. null for
    /// a start given without one, and left out by a trace from before spans said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    thread: Option<u32>,
    /// the work the run spread over a pool's threads, null for a run that spread none, and left
    /// out by a trace from before spans said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    spread: Option<Spread>,
    /// the WAL's size in pages as SQLite's hook read it inside the commit this span is part of,
    /// or as a checkpoint span's checkpoint found it. null on every other span, and left out by a
    /// trace from before commits said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    wal_pages: Option<u32>,
    /// the WAL's pages a checkpoint span copied into the database file. null on every other
    /// span, and left out by a trace from before checkpoints said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    copied_pages: Option<u32>,
    /// a keyed-stage span's work by kind over its files. null on every other span and on one
    /// its run recorded without them, and left out by a trace from before stages said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    staging: Option<Staging>,
}

impl TryFrom<RawSpan> for Span {
    type Error = ContractError;

    fn try_from(raw: RawSpan) -> Result<Self, Self::Error> {
        if raw.end_ns < raw.start_ns {
            return Err(ContractError::new(format!(
                "a {:?} span ends at {} ns, before it starts at {} ns",
                raw.step, raw.end_ns, raw.start_ns
            )));
        }
        if !raw.released.iter().any(|release| {
            matches!(
                release,
                Release::Start | Release::After { .. } | Release::Partway { .. }
            )
        }) {
            return Err(ContractError::new(format!(
                "a {:?} span names no data it waited for, nor the command's start",
                raw.step
            )));
        }
        for release in &raw.released {
            if let Release::Queued {
                resource,
                asked_ns,
                granted_ns,
                ..
            } = *release
                && !(asked_ns <= granted_ns && granted_ns <= raw.start_ns)
            {
                return Err(ContractError::new(format!(
                    "a {:?} span queued for {resource:?} from {asked_ns} ns to {granted_ns} ns, \
                     which doesn't end by its start at {} ns",
                    raw.step, raw.start_ns
                )));
            }
            if let Release::HeldBy {
                resource,
                start_ns,
                end_ns,
                ..
            } = *release
            {
                let queued = raw.released.iter().any(|queued| {
                    matches!(*queued, Release::Queued { resource: queue, .. } if queue == resource)
                });
                if !queued || start_ns > end_ns {
                    return Err(ContractError::new(format!(
                        "a {:?} span names {resource:?} held from {start_ns} ns to {end_ns} ns, \
                         which isn't a hold its queue for {resource:?} waited behind",
                        raw.step
                    )));
                }
            }
        }
        for (detail, present) in [
            (Detail::Spread, raw.spread.is_some()),
            (Detail::WalPages, raw.wal_pages.is_some()),
            (Detail::CopiedPages, raw.copied_pages.is_some()),
            (Detail::Staging, raw.staging.is_some()),
        ] {
            if present && !detail.carried_by(raw.step) {
                return Err(ContractError::new(format!(
                    "a {:?} span says {}, which only a {} span does",
                    raw.step,
                    detail.what(),
                    detail.carriers()
                )));
            }
        }
        Ok(Self {
            step: raw.step,
            unit: raw.unit,
            start_ns: raw.start_ns,
            end_ns: raw.end_ns,
            released: raw.released,
            runtime_thread: raw.runtime_thread,
            stopped: raw.stopped,
            task: raw.task,
            thread: raw.thread,
            detail: SpanDetail {
                spread: raw.spread,
                wal_pages: raw.wal_pages,
                copied_pages: raw.copied_pages,
                staging: raw.staging,
            }
            .boxed(),
        })
    }
}

impl From<Span> for RawSpan {
    fn from(span: Span) -> Self {
        let SpanDetail {
            spread,
            wal_pages,
            copied_pages,
            staging,
        } = span.detail();
        Self {
            step: span.step,
            unit: span.unit,
            start_ns: span.start_ns,
            end_ns: span.end_ns,
            released: span.released,
            runtime_thread: span.runtime_thread,
            stopped: span.stopped,
            task: span.task,
            thread: span.thread,
            spread,
            wal_pages,
            copied_pages,
            staging,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnitLine {
    pub unit: Text,
    pub outcome: Outcome,
    /// when the tool the unit's program runs, such as the compiler the Rust builder starts, ran:
    /// from its start to its exit, as the program read the clock. null for a unit whose program
    /// said nothing of it, and absent from every trace before a program could say it.
    #[serde(default)]
    pub tool: Option<Interval>,
    /// the parts of the unit's setup and of its program's own work around its tool, each where its
    /// executor or its program timed it, in the order they were recorded. a part sits inside one of
    /// the unit's sandbox-setup, process-start, compile or link spans, so no bucket counts it
    /// twice.
    #[serde(default)]
    pub parts: Vec<Part>,
    /// each bounded resource the unit held, from its grant to its release, in the order they were
    /// given back: what a step queued for the resource waited behind.
    #[serde(default)]
    pub holds: Vec<Hold>,
    /// why the unit ran again on disk after its run in the memory root failed, null for a unit
    /// that didn't: the build's memory filled, and the unit's spans before its run again are
    /// that failed run's. [`UnitLine::again`] says what the run again did.
    #[serde(default)]
    pub ran_out: Option<RanOut>,
    /// what the unit's run again on disk did, once its run in the memory root failed for want of
    /// room: placed what that run's tool finished, or ran the tool again. null for a unit that
    /// didn't run again, and for a fused pair's metadata unit, whose pair's codegen unit says it.
    /// absent from every trace before 15.9.
    #[serde(default)]
    pub again: Option<Again>,
    /// why the unit got no cutoff or cache hit though nothing it reads changed, null for a unit
    /// that ran for what it reads: its derivation gave different bytes from one build to the
    /// next. absent from every trace before 13.4.
    #[serde(default)]
    pub irreproducible: Option<Irreproducible>,
    /// the height its build's queue ordered its claims by, the plan's guessed cost on the
    /// costliest chain from it to the build's end: what says which of the units waiting for a
    /// bounded resource was the most urgent. null for a unit that claimed none, and absent from
    /// every trace before 15.3.
    #[serde(default)]
    pub height: Option<u32>,
    /// how the build's run started the unit's task, null where it didn't, and left out by a trace
    /// from before lines said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub started: Option<Started>,
    /// each lookup the build made of the unit, in the order they were made: the walk's, and the
    /// unit's own where the walk's didn't stand. empty for a unit nothing looked up, and left out
    /// by a trace from before lines said.
    #[serde(default)]
    pub lookups: Vec<Lookup>,
}

impl UnitLine {
    /// the line of `unit`, with `outcome`, that says nothing more: what a reader's test starts a
    /// line from, naming only the fields it sets.
    pub fn of(unit: Text, outcome: Outcome) -> Self {
        Self {
            unit,
            outcome,
            tool: None,
            parts: Vec::new(),
            holds: Vec::new(),
            ran_out: None,
            again: None,
            irreproducible: None,
            height: None,
            started: None,
            lookups: Vec::new(),
        }
    }
}

/// how a build's run started a unit's task, in nanoseconds after the trace started: the poll of
/// the run's task that started it, with the units that poll started before it, and the run's work
/// for it, gathering what its inputs gave, wrapping its future to be watched and spawning its
/// task, then when the task was first polled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Started {
    /// the poll of the run's task that started it, by the process's number for it: units with the
    /// same number were started in one poll. null where the run wasn't polled under a watched
    /// future, which numbers no poll.
    #[serde(deserialize_with = "Option::deserialize")]
    pub poll: Option<u64>,
    /// how many units that poll started before this one.
    pub before: u32,
    /// the run's gathering, to its wrapping, or to its ask for a unit it asked admission for.
    pub gathering: Interval,
    /// for a unit the run asked admission for before making its task, the stretch from that ask
    /// to its grant, which its task was made at. null for every other unit, and left out by a
    /// trace from before runs asked.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub asked: Option<Interval>,
    pub wrapping: Interval,
    pub spawning: Interval,
    pub polled_ns: u64,
}

/// one lookup of a unit in the user's database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Lookup {
    /// the derivation the unit was made into. null for a node the build writes itself, which
    /// nothing is asked about.
    #[serde(deserialize_with = "Option::deserialize")]
    pub derivation: Option<Text>,
    /// the unit's source-reads key in hex. null where none was made.
    #[serde(deserialize_with = "Option::deserialize")]
    pub key: Option<Text>,
    pub found: LookupFound,
    /// when the action index was read by the derivation, in nanoseconds after the trace started.
    /// null where that read wasn't made.
    #[serde(deserialize_with = "Option::deserialize")]
    pub by_derivation: Option<Interval>,
    /// when the runs were read by the key, as by_derivation is. null where that read wasn't made.
    #[serde(deserialize_with = "Option::deserialize")]
    pub by_key: Option<Interval>,
}

shikumi_contract::closed_set! {
    /// what a unit's lookup found.
    LookupFound {
        Action = "action": "the action index named an output for its derivation",
        SourceReads = "source-reads": "a run under its source-reads key whose reads still hold",
        Written = "written": "a node the build writes, whose address its inputs give",
        Missed = "missed": "neither the action index nor a run under its key had an output",
    }
}

/// when the build's records of the outputs it handed over were committed, in nanoseconds after
/// the trace started: when the write was queued for the database's committer, and the commit it
/// rode in, from SQLite's commit's start to its end. every write grouped into one transaction
/// shares that commit's stretch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Committed {
    pub queued_ns: u64,
    pub commit: Interval,
}

shikumi_contract::closed_set! {
    /// how a unit's derivation was found to give different bytes from one build to the next.
    Irreproducible {
        Rebuilt = "rebuilt": "a build of it gave another output than an earlier build's",
        Checked = "checked": "the push's check built it twice and got other bytes",
    }
}

shikumi_contract::closed_set! {
    /// what said a unit's run had no room in the memory root for its run directory, which sends
    /// it to run again on disk, once.
    RanOut {
        NoSpace = "no-space": "the run's own error named the filesystem as full",
        FreeSpace = "free-space": "the memory filesystem had less free than a run's room when the run failed",
        Memory = "memory": "the machine's available memory neared its reserve, so the run was stopped in memory",
    }
}

shikumi_contract::closed_set! {
    /// what a unit's run again on disk did, after its run in the memory root failed for want of
    /// room.
    Again {
        Placed = "placed": "its program placed what the failed run's tool had finished, from the warm directory that run kept, and ran no tool",
        Ran = "ran": "its program ran its tool again, from the start the failed run had",
    }
}

shikumi_contract::closed_set! {
    /// where a build's run directories and the copies it handed the cache were, and why.
    Memory {
        Used = "used": "in the user's memory root, the whole build",
        Filled = "filled": "in the user's memory root until it filled, then on disk",
        Drained = "drained": "in the user's memory root until the machine's available memory neared its reserve, then on disk",
        Unread = "unread": "on disk from the first, or from the point the machine's available memory or the memory filesystem's room couldn't be read, since a build that can't read them can't keep the reserve",
        Short = "short": "on disk: the memory filesystem or the machine was under its reserve as the build started",
        NoFilesystem = "no-filesystem": "on disk: there's no memory filesystem of the user's own",
    }
}

/// one stretch a unit held a bounded resource for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Hold {
    pub resource: Resource,
    pub start_ns: u64,
    pub end_ns: u64,
    /// the data-parallel pool's thread the hold ran on, by its index in the pool. null for a hold
    /// that isn't of one of the pool's threads. a thread's gaps between its holds are the pool
    /// handing out work.
    #[serde(deserialize_with = "Option::deserialize")]
    pub thread: Option<u32>,
}

/// one part of a unit's setup or of its program's work around its tool. only the unmounts part
/// says what it took down and the CPU it spent, which reading a part checks. whether it has to is
/// its trace's [`Unmounts`] rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawPart", into = "RawPart")]
pub struct Part {
    part: SetupPart,
    start_ns: u64,
    end_ns: u64,
    unmounted: Option<Unmounted>,
}

impl Part {
    pub fn part(&self) -> SetupPart {
        self.part
    }

    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }

    pub fn end_ns(&self) -> u64 {
        self.end_ns
    }

    /// what the unmounts part took down and the CPU it spent. none for any other part.
    pub fn unmounted(&self) -> Option<Unmounted> {
        self.unmounted
    }

    fn check(&self, unmounts: Unmounts) -> Result<(), ContractError> {
        match (self.part, self.unmounted, unmounts) {
            (SetupPart::Unmounts, None, Unmounts::Measured) => Err(ContractError::new(
                "an unmounts part doesn't say what it took down".to_owned(),
            )),
            (SetupPart::Unmounts, Some(_), Unmounts::Unmeasured) => Err(ContractError::new(
                "an unmounts part says what it took down, in a trace from before any did"
                    .to_owned(),
            )),
            _ => Ok(()),
        }
    }
}

/// whether a trace's unmounts parts say what they took down. each one does in this version's
/// traces, and none did in a trace written before runs measured their unmounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmounts {
    Measured,
    Unmeasured,
}

/// a part as written, before its rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawPart {
    part: SetupPart,
    start_ns: u64,
    end_ns: u64,
    /// for the unmounts part, what it took down and the CPU it spent. null for every other part.
    #[serde(default)]
    unmounted: Option<Unmounted>,
}

impl TryFrom<RawPart> for Part {
    type Error = ContractError;

    fn try_from(raw: RawPart) -> Result<Self, Self::Error> {
        match (raw.part, raw.unmounted) {
            (part, Some(_)) if part != SetupPart::Unmounts => Err(ContractError::new(format!(
                "a {part} part says what an unmounts part took down"
            ))),
            _ => Ok(Self {
                part: raw.part,
                start_ns: raw.start_ns,
                end_ns: raw.end_ns,
                unmounted: raw.unmounted,
            }),
        }
    }
}

impl From<Part> for RawPart {
    fn from(part: Part) -> Self {
        Self {
            part: part.part,
            start_ns: part.start_ns,
            end_ns: part.end_ns,
            unmounted: part.unmounted,
        }
    }
}

/// a run's unmounts: how many of the slot's last run's entries it took down, and the slot's
/// process's CPU time across them, which beside the part's wall time tells its work from its
/// waiting, on the kernel's mount lock among others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Unmounted {
    pub entries: u64,
    pub cpu_ns: u64,
}

shikumi_contract::closed_set! {
    /// the parts a unit's setup and its program's work around its tool are timed in: the engine's
    /// steps before the build slot, the sandbox's either side of the process's start, and the
    /// Rust builder's before and after rustc.
    SetupPart {
        Closure = "closure": "walking the unit's input closure",
        RunDirectory = "run-directory": "making the run's directory in the build's staging",
        SlotChoice = "slot-choice": "choosing the free slot nearest the unit's closure",
        OutputDirectory = "output-directory": "making the output's directory in the run's",
        Entries = "entries": "working out the view's entries against the slot's last run",
        SlotProcess = "slot-process": "the slot's process being there for the run, started if new",
        Plan = "plan": "working out the run's binds against the last run's",
        Send = "send": "sending the run to the slot's process",
        ProcessStart = "process-start": "the slot's process taking the run",
        Unmounts = "unmounts": "taking down what the last run had bound",
        StaleFiles = "stale-files": "removing files the last run had and this one doesn't",
        Files = "files": "writing the run's files",
        Binds = "binds": "binding the run's entries",
        Output = "output": "binding the output",
        Scratch = "scratch": "mounting the run's scratch",
        ViewCopy = "view-copy": "copying the view into the scratch",
        ScratchBinds = "scratch-binds": "binding into the scratch",
        Links = "links": "making the links that stand for inputs that are links",
        Watch = "watch": "watching the binds a program could reach",
        FirstProcess = "first-process": "starting the program's process in the run namespaces",
        ProgramStart = "program-start": "the program's start, from its exec to its first own step",
        WorkDirs = "work-dirs": "the builder making rustc's work directory and its name",
        SourceLink = "source-link": "the builder linking the package's source",
        Reach = "reach": "the builder reading the nodes the compile reaches",
        LibraryLinks = "library-links": "the builder linking each library at its named path",
        Command = "command": "the builder writing rustc's command line",
        Token = "token": "the builder waiting for a jobserver token",
        Release = "release": "the builder releasing a fused pair's metadata, from reading rustc's notice that it's written to saying it's released, after copying it and what rustc read",
        MoveOutputs = "move-outputs": "the builder moving rustc's outputs into place",
        Reads = "reads": "the builder writing what rustc read",
        WorkRemoval = "work-removal": "the builder removing rustc's work",
        EnvReads = "env-reads": "the builder recording the environment the session read",
        NamedLink = "named-link": "the builder removing the name rustc wrote at",
        ProgramExit = "program-exit": "the program's exit after its last own step, as its executor saw it",
    }
}

/// a stretch of a trace's time, in nanoseconds from the trace's start, as a span's are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Interval {
    pub start_ns: u64,
    pub end_ns: u64,
}

/// what a whole build sent and reused. its default says nothing of either, which a test's line
/// fills in as far as it needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct BuildLine {
    /// NAR bytes of sources sent to the store.
    pub source_bytes_sent: u64,
    /// NAR bytes of unit outputs sent to the store, by re-addressing or adding them.
    pub output_bytes_sent: u64,
    /// the work products in the sessions this run kept itself that rustc took from their seeds
    /// rather than made again, which is what shows a seed was used, not only given. a build that
    /// hands some runs' keeps to its worktree's owner counts the rest, and the owner's line counts
    /// those, so the build reused the two counts' sum. null where this run keeps no sessions: a
    /// build that keeps none at all, and an owner handed no keeps.
    #[serde(deserialize_with = "Option::deserialize")]
    pub reused: Option<u64>,
    /// every store path the build added to the store, as absolute paths in sorted order: the
    /// sources and derivations it sent, the outputs it published or had built, and its roots'
    /// generation. the trace fills it from what its build recorded with [`Trace::added`], so
    /// whoever made the paths can delete them once nothing needs them.
    pub added: Vec<String>,
    /// every store path a hold of the build's own named, as absolute paths in sorted order: its
    /// walk's, which a unit's own hold isn't. the trace fills it from what its build recorded with
    /// [`Trace::held`].
    pub held: Vec<String>,
    /// every store path a generation write rooted, its store part, as absolute paths in sorted
    /// order, whether the build or its owner wrote it. the trace fills it from what was recorded
    /// with [`Trace::rooted`].
    pub rooted: Vec<String>,
    /// the outputs the build handed to Shikumi's cache, by the store paths they're addressed
    /// with, as absolute paths in sorted order: in the cache, never in the store unless something
    /// asked the store for them. null for a build that handed none over.
    #[serde(deserialize_with = "Option::deserialize")]
    pub handed: Option<Handed>,
    /// the outputs earlier builds handed the cache that this one used while their copies still
    /// waited in the front tier for an owner to land them, as `handed` names its own. null for a
    /// build that used none, and left out by a trace from before 15.10, whose `handed` names them
    /// too.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub waiting: Option<Handed>,
    /// what an owner copied into the cache's disk tier, by the NAR bytes of the outputs it copied.
    /// one it moved there, from a front tier on the same filesystem, counts none. null for a build,
    /// which copies nothing there.
    #[serde(deserialize_with = "Option::deserialize")]
    pub copied: Option<Copied>,
    /// how the build placed its executables under the worktree's `bin`. null for one that placed
    /// none, and for an owner.
    #[serde(deserialize_with = "Option::deserialize")]
    pub installed: Option<Installed>,
    /// where the build's work was, and why. null for a build that placed no work of its own, such
    /// as one without a worktree.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory: Option<Memory>,
    /// the build's runtime's blocking pool as its units began and ended, which the trace fills
    /// from what its engine recorded. null for a build whose units didn't all run, and left out by
    /// a trace from before builds said.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub blocking_pool: Option<BlockingPool>,
    /// the threads the process started outside its pools while the build's units ran, and those
    /// running as they began and ended, which the trace fills from what its engine recorded. null
    /// where `blocking_pool` is, and left out by a trace from before 15.3.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub threads: Option<Threads>,
    /// the connections the build's store opened to its daemon, read as the build ended. null for
    /// a build whose store opens none of its own, and left out by a trace from before builds said.
    // boxed, since a build line is most of the size of every trace's end.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub daemon: Option<Box<Daemon>>,
    /// when the records of the outputs the build handed over were committed. null for a build
    /// that wrote none, such as one that made nothing, and left out by a trace from before builds
    /// said.
    // boxed, as `daemon` is.
    #[serde(default)]
    #[schemars(extend("default" = null))]
    pub records: Option<Box<Committed>>,
}

/// the connections a build's store opened to its daemon, and the build's own scheduling class,
/// null where procfs didn't give it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Daemon {
    #[serde(deserialize_with = "Option::deserialize")]
    pub class: Option<SchedClass>,
    pub connections: Vec<DaemonConnection>,
    /// what the match of connections to the processes serving them had to go on at the build's
    /// end: the connections the build's process still had open to its daemon, its own store's
    /// and any other store's in it, the processes here serving the process read whole, and those
    /// found serving it that couldn't be read whole. a connection is given its process only when
    /// the first two agree and the third is none.
    pub open: u32,
    pub found: u32,
    pub unread: u32,
    /// the daemon processes found in none of the forms the reading takes, any client's: where
    /// `found` is none and this isn't, the daemon's form is one the reading doesn't know, not one
    /// that served no connection. a trace from before builds said leaves it out.
    #[serde(default)]
    #[schemars(extend("default" = 0))]
    pub other_form: u32,
    /// each process found serving the build that couldn't be read whole: which read failed and
    /// what failed it. empty where every one was read, and left out by a trace from before
    /// builds said.
    #[serde(default)]
    #[schemars(extend("default" = []))]
    pub unread_reads: Vec<UnreadRead>,
}

/// a daemon process found serving a build that couldn't be read whole: its id, the procfs read
/// that failed, and the error that failed it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct UnreadRead {
    pub pid: u32,
    pub read: shikumi_contract::ProcRead,
    pub error: Text,
}

/// one connection to the daemon. its times are in nanoseconds from the trace's start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct DaemonConnection {
    /// when its open began.
    pub began_ns: u64,
    /// when its socket or ssh process was connected.
    pub connected_ns: u64,
    /// when the daemon answered its greeting.
    pub greeted_ns: u64,
    /// the process that served it. null where none here could be told apart from the others
    /// serving the build, or the connection had closed by the build's end.
    #[serde(deserialize_with = "Option::deserialize")]
    pub served: Option<ServingProcess>,
}

/// a daemon process as the build's end read it: the clock tick it started in, which is as near as
/// procfs gives a start, its threads' time on a CPU and waiting for one over its life to the
/// build's end, and its scheduling class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct ServingProcess {
    pub pid: u32,
    pub started: Interval,
    pub on_cpu_ns: u64,
    pub run_delay_ns: u64,
    pub class: SchedClass,
}

/// the threads a process started outside its pools over a build's units: how many it started, and
/// how many were running as the units began and as they ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Threads {
    pub started: u64,
    pub live_at_start: u64,
    pub live_at_end: u64,
}

/// the threads a build's runtime's blocking pool had made, as its units began and as they ended.
/// the pool keeps every thread it makes, so the second is its most, and what it gained over the
/// units were jobs that found no thread idle and made one, holding the lock every job's start
/// takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct BlockingPool {
    pub threads_at_start: u32,
    pub threads_at_end: u32,
}

/// how a build placed its executables: each place is a link to its output's stable name, made now
/// or already there, or a copy, made only where the filesystem its output's copy is on runs no
/// programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Installed {
    pub linked: u32,
    /// places that were the link already, left as they were.
    pub kept: u32,
    pub copied: u32,
    /// whether the user's memory root's filesystem runs programs. null where there's no memory
    /// root or its mount couldn't be read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory_runs_programs: Option<bool>,
}

/// what an owner copied into the cache's disk tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Copied {
    pub output_bytes: u64,
}

/// the outputs a build handed to the cache: at least one, as absolute paths in sorted order. a
/// build that handed none over says null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
#[schemars(transform = at_least_one)]
pub struct Handed(Vec<String>);

impl Handed {
    /// `paths` sorted, or none for none.
    pub fn of(paths: impl IntoIterator<Item = String>) -> Option<Self> {
        let mut paths: Vec<String> = paths.into_iter().collect();
        paths.sort();
        (!paths.is_empty()).then_some(Self(paths))
    }

    pub fn paths(&self) -> &[String] {
        &self.0
    }
}

impl TryFrom<Vec<String>> for Handed {
    type Error = ContractError;

    fn try_from(paths: Vec<String>) -> Result<Self, Self::Error> {
        if paths.is_empty() {
            return Err(ContractError::new(
                "a build's handed outputs are null where it handed none over, never empty",
            ));
        }
        if !paths.is_sorted() {
            return Err(ContractError::new("a build's handed outputs aren't sorted"));
        }
        Ok(Self(paths))
    }
}

impl From<Handed> for Vec<String> {
    fn from(handed: Handed) -> Self {
        handed.0
    }
}

/// a list's schema holding at least one item.
fn at_least_one(schema: &mut Schema) {
    schema.insert("minItems".to_owned(), 1.into());
}

/// what a failed build added to the store before it stopped, as [`BuildLine::added`] says it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct FailedLine {
    pub added: Vec<String>,
}

/// the published schema of one trace line.
pub fn line_schema() -> Schema {
    schemars::schema_for!(Line)
}

/// what a trace's lines say the whole build sent and reused, its build line. none for a trace
/// with none, as a failed build's.
pub fn build_line(lines: &[Line]) -> Option<&BuildLine> {
    lines.iter().find_map(|line| match line {
        Line::Build(build) => Some(build),
        _ => None,
    })
}

/// a trace's lines read back and checked against the rules that span lines: one header, first,
/// each unit's outcome at most once, one build or failed line at most, and a span released by
/// another's data naming one written before it that ended by its start.
pub fn read(text: &str) -> Result<Vec<Line>, ContractError> {
    read_with(text, Unmounts::Measured)
}

/// a trace's lines read as [`read`] reads them, holding its unmounts parts to `unmounts`.
pub fn read_with(text: &str, unmounts: Unmounts) -> Result<Vec<Line>, ContractError> {
    let mut lines = Vec::new();
    let mut units = std::collections::HashSet::new();
    let mut ended = false;
    // the spans so far, by their place among the spans.
    let mut spans: Vec<Span> = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line: Line = serde_json::from_str(line)
            .map_err(|error| ContractError::new(format!("line {}: {error}", number + 1)))?;
        if let Line::Span(span) = &line {
            follows(&spans, span)
                .map_err(|error| ContractError::new(format!("line {}: {error}", number + 1)))?;
            spans.push(span.clone());
        }
        if let Line::Unit(unit) = &line {
            for part in &unit.parts {
                part.check(unmounts)
                    .map_err(|error| ContractError::new(format!("line {}: {error}", number + 1)))?;
            }
        }
        match (&line, number) {
            (Line::Header(_), 0) => {}
            (Line::Header(_), _) => {
                return Err(ContractError::new(format!(
                    "line {}: a trace has one header, on its first line",
                    number + 1
                )));
            }
            (_, 0) => {
                return Err(ContractError::new(
                    "line 1: a trace starts with its header".to_owned(),
                ));
            }
            (Line::Unit(unit), _) if !units.insert(unit.unit.as_str().to_owned()) => {
                return Err(ContractError::new(format!(
                    "line {}: unit {} has a second outcome",
                    number + 1,
                    unit.unit.as_str()
                )));
            }
            (Line::Build(_) | Line::Failed(_), _) if std::mem::replace(&mut ended, true) => {
                return Err(ContractError::new(format!(
                    "line {}: a trace has one build or failed line at most",
                    number + 1
                )));
            }
            _ => {}
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return Err(ContractError::new(
            "a trace starts with its header".to_owned(),
        ));
    }
    partway(&spans.iter().collect::<Vec<_>>())?;
    Ok(lines)
}

/// checks that each span `span`'s data was released by is among `before`, the spans written
/// before it, and ended by its start, and that each holder its queues name is among them too.
fn follows(before: &[Span], span: &Span) -> Result<(), ContractError> {
    let named = |span: &Span| match span.unit() {
        Some(unit) => format!("{:?} of {}", span.step(), unit.as_str()),
        None => format!("{:?}", span.step()),
    };
    for release in span.released() {
        if let Release::HeldBy { span: by, .. } = release
            && before.get(by.index()).is_none()
        {
            return Err(ContractError::new(format!(
                "a {} span's queue names span {} as its holder, which isn't written before it",
                named(span),
                by.index()
            )));
        }
        if let Release::After { span: by } = release {
            match before.get(by.index()) {
                Some(by) if by.end_ns() <= span.start_ns() => {}
                Some(earlier) => {
                    return Err(ContractError::new(format!(
                        "a {} span released by span {} ({}) starts at {} ns, before that one \
                         ends at {} ns",
                        named(span),
                        by.index(),
                        named(earlier),
                        span.start_ns(),
                        earlier.end_ns()
                    )));
                }
                None => {
                    return Err(ContractError::new(format!(
                        "a {} span is released by span {}, which isn't written before it",
                        named(span),
                        by.index()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// checks that each span released part way through another unit's step names a time inside a
/// span of that step and unit, as [`release::Covering`] finds one, no later than its own start.
fn partway(spans: &[&Span]) -> Result<(), ContractError> {
    let covering = release::Covering::new(spans.iter().copied());
    for span in spans {
        for release in span.released() {
            if let Release::Partway { step, unit, at_ns } = release {
                let inside = covering.covering(*step, unit, *at_ns).is_some();
                if !inside || *at_ns > span.start_ns() {
                    return Err(ContractError::new(format!(
                        "a {:?} span is released part way through {step:?} of {} at {at_ns} ns, \
                         which no such span covers after its start, by this one's at {} ns",
                        span.step(),
                        unit.as_str(),
                        span.start_ns()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// a trace that can't be written: a step ran before the trace started, which a span can't say,
/// so the step would vanish, or a span or a part breaks a rule reading it back would refuse it for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceError {
    BeforeStart(Step),
    Span(ContractError),
    Part(ContractError),
}

impl fmt::Display for TraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BeforeStart(step) => write!(
                f,
                "a {step:?} step started before the trace did, so the trace can't place it"
            ),
            Self::Span(error) => write!(f, "a recorded span breaks the trace's rules: {error}"),
            Self::Part(error) => write!(f, "a recorded part breaks the trace's rules: {error}"),
        }
    }
}

impl std::error::Error for TraceError {}

/// collects a build's spans and unit outcomes from any thread, against a start instant on the
/// monotonic clock. each record is appended to its thread's own part of a log, so it costs a hot
/// path little and waits on another thread only where [`Waits`] and the log's parts say. nothing
/// is written until the build ends. a step that started before the trace is kept as an error
/// rather than clamped, since clamping it would hide exactly the bookkeeping a trace must not miss.
#[derive(Debug)]
pub struct Trace {
    start_ns: u64,
    started_at_unix_ms: u64,
    /// everything but the spans, wakes and waits, in the order recorded, which finishing the
    /// trace replays into one [`Recorded`].
    entries: Arc<parted::Parted<Entry>>,
    /// marking a wake, on whichever thread fires it, takes no lock.
    woken: Arc<wake::Woken>,
    /// the runtime's hooks go on firing as the command ends, and the finished trace stays what it
    /// was.
    wakes: Arc<parted::Parted<WakeLine>>,
    waits: Waits,
    /// the number the next watched task gets, from 1, so a line names the task it was made for.
    tasks: std::sync::atomic::AtomicU64,
    /// where each addition is appended as it's recorded, once [`Trace::journal_to`] names it.
    journal: std::sync::OnceLock<journal::Journal>,
    /// whether the poll hooks read the worker's counters at every poll's start, which
    /// [`Trace::count_each_poll`] sets, rather than only where its park hooks read them.
    each_poll: std::sync::atomic::AtomicBool,
    /// whether the process writes the trace, which [`Trace::keep`] sets.
    kept: std::sync::atomic::AtomicBool,
    /// the runtimes [`Trace::waking`] was called on, whose polls under way the finish settles.
    slots: std::sync::Mutex<Vec<Arc<poll::Slot>>>,
    spans: Arc<parted::Parted<Recording>>,
}

/// one record of the trace's, other than a span, a wake or a wait, its times already offsets.
#[derive(Debug)]
enum Entry {
    Unit(UnitName, Outcome),
    Units(Vec<(UnitName, Outcome)>),
    Tool(UnitName, Interval),
    Part(UnitName, Part),
    Hold(UnitName, Hold),
    RanOut(UnitName, RanOut),
    Again(UnitName, Again),
    Irreproducible(UnitName, Irreproducible),
    Height(UnitName, u32),
    Started(UnitName, Started),
    Lookup(UnitName, Lookup),
    Committed(Committed),
    Added(Vec<String>),
    Held(Vec<String>),
    Rooted(Vec<String>),
    Build(BuildLine),
    Threads(Threads),
    BlockingPool(BlockingPool),
    Failed,
    BeforeStart(Step),
}

/// what a trace's entries add up to once it's finished.
#[derive(Debug, Default)]
struct Recorded {
    units: Vec<(UnitName, Outcome)>,
    /// when each unit's tool ran, as its program said, its times already offsets.
    tools: Vec<(UnitName, Interval)>,
    /// each unit's setup parts, its times already offsets.
    parts: Vec<(UnitName, Part)>,
    /// each unit's holds of a bounded resource, its times already offsets.
    holds: Vec<(UnitName, Hold)>,
    /// each unit that ran again on disk once the memory root filled, and what said so.
    ran_out: Vec<(UnitName, RanOut)>,
    /// each unit's run again on disk, and what it did.
    again: Vec<(UnitName, Again)>,
    irreproducible: Vec<(UnitName, Irreproducible)>,
    /// each unit's height, as its first claim gave it.
    heights: Vec<(UnitName, u32)>,
    started: Vec<(UnitName, Started)>,
    lookups: Vec<(UnitName, Lookup)>,
    /// when the build's handed-over records committed, which the build line is given when the
    /// trace finishes.
    committed: Option<Committed>,
    build: Option<BuildLine>,
    failed: bool,
    added: std::collections::BTreeSet<String>,
    held: std::collections::BTreeSet<String>,
    rooted: std::collections::BTreeSet<String>,
    /// the runtime's blocking pool as the build's units began and ended, which the build line is
    /// given when the trace finishes.
    blocking_pool: Option<BlockingPool>,
    /// the threads started outside the pools over the build's units, given to the build line the
    /// same way.
    threads: Option<Threads>,
    before_start: Option<Step>,
}

impl Recorded {
    /// the entries, in the order they were recorded, added up.
    fn of(entries: Vec<Entry>) -> Self {
        let mut recorded = Self::default();
        for entry in entries {
            match entry {
                Entry::Unit(unit, outcome) => recorded.units.push((unit, outcome)),
                Entry::Units(units) => recorded.units.extend(units),
                Entry::Tool(unit, interval) => recorded.tools.push((unit, interval)),
                Entry::Part(unit, part) => recorded.parts.push((unit, part)),
                Entry::Hold(unit, hold) => recorded.holds.push((unit, hold)),
                Entry::RanOut(unit, why) => recorded.ran_out.push((unit, why)),
                Entry::Again(unit, how) => recorded.again.push((unit, how)),
                Entry::Irreproducible(unit, why) => recorded.irreproducible.push((unit, why)),
                Entry::Height(unit, height) => recorded.heights.push((unit, height)),
                Entry::Started(unit, started) => recorded.started.push((unit, started)),
                Entry::Lookup(unit, lookup) => recorded.lookups.push((unit, lookup)),
                Entry::Committed(committed) => recorded.committed = Some(committed),
                Entry::Added(paths) => recorded.added.extend(paths),
                Entry::Held(paths) => recorded.held.extend(paths),
                Entry::Rooted(paths) => recorded.rooted.extend(paths),
                Entry::Build(build) => recorded.build = Some(build),
                Entry::Threads(threads) => recorded.threads = Some(threads),
                Entry::BlockingPool(pool) => recorded.blocking_pool = Some(pool),
                Entry::Failed => recorded.failed = true,
                Entry::BeforeStart(step) => {
                    recorded.before_start.get_or_insert(step);
                }
            }
        }
        recorded
    }
}

/// one span as recorded, its times already offsets from the trace's start.
#[derive(Debug)]
struct Recording {
    step: Step,
    unit: Option<UnitName>,
    start_ns: u64,
    end_ns: u64,
    released: Vec<Release>,
    runtime_thread: Option<Scheduling>,
    stopped: bool,
    task: Option<u64>,
    thread: Option<u32>,
    detail: Option<Box<SpanDetail>>,
}

/// one of what a span may say beyond its times, each carried by its own steps alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Detail {
    Spread,
    WalPages,
    CopiedPages,
    Staging,
}

impl Detail {
    /// whether a span of `step` carries it: the one rule a trace's writer follows and its reader
    /// holds. a keep's checkpoint is read for the traces that wrote one.
    pub fn carried_by(self, step: Step) -> bool {
        match self {
            Self::Spread => step == Step::KeepHash,
            Self::WalPages => matches!(
                step,
                Step::KeepCommit | Step::KeepCheckpoint | Step::Checkpoint
            ),
            Self::CopiedPages => step == Step::Checkpoint,
            Self::Staging => step == Step::KeyedStage,
        }
    }

    fn what(self) -> &'static str {
        match self {
            Self::Spread => "work spread over a pool's threads",
            Self::WalPages => "the WAL's size in pages",
            Self::CopiedPages => "the pages a checkpoint copied",
            Self::Staging => "a keyed-copy stage's work",
        }
    }

    fn carriers(self) -> &'static str {
        match self {
            Self::Spread => "keep-hash",
            Self::WalPages => "commit or checkpoint",
            Self::CopiedPages => "checkpoint",
            Self::Staging => "keyed-stage",
        }
    }
}

/// what a recorded span says beyond its times: the work it spread over a pool's threads, the
/// WAL's size in pages its commit's hook or its checkpoint read, the pages a checkpoint copied,
/// and a keyed-copy stage's work by kind, each none where [`Detail::carried_by`] says its step
/// doesn't carry it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpanDetail {
    pub spread: Option<Spread>,
    pub wal_pages: Option<u32>,
    pub copied_pages: Option<u32>,
    pub staging: Option<Staging>,
}

impl SpanDetail {
    /// none where the span says none of it.
    fn boxed(self) -> Option<Box<Self>> {
        (self != Self::default()).then(|| Box::new(self))
    }
}

/// a unit's name as a trace records it: checked once, when the unit's handle is made, and shared
/// by every span recorded for it after, so recording one copies a pointer, not the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitName(Arc<Text>);

impl UnitName {
    pub fn new(name: impl Into<String>) -> Result<Self, ContractError> {
        Ok(Self(Arc::new(Text::new(name)?)))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// what releases a step that reads data this unit's `step` wrote part way through its run, at
    /// the monotonic-clock reading `at_ns`.
    pub fn partway(&self, step: Step, at_ns: u64) -> Release {
        Release::Partway {
            step,
            unit: Text::clone(&self.0),
            at_ns,
        }
    }
}

impl fmt::Display for UnitName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// a finished trace: its header, spans and outcomes, ready to write or to bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub header: Header,
    pub spans: Vec<Span>,
    pub units: Vec<UnitLine>,
    pub wakes: Vec<WakeLine>,
    pub waits: Vec<WaitLine>,
    pub locks: Vec<LockLine>,
    /// none for a trace whose recorder had no whole build to say it of, such as an engine's own.
    pub end: Option<End>,
}

/// how a whole build ended, as its trace's last line says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Built(Box<BuildLine>),
    Failed(FailedLine),
}

impl End {
    /// every store path the build added, whether it finished or not.
    pub fn added(&self) -> &[String] {
        match self {
            Self::Built(build) => &build.added,
            Self::Failed(failed) => &failed.added,
        }
    }

    fn line(&self) -> Line {
        match self {
            Self::Built(build) => Line::Build((**build).clone()),
            Self::Failed(failed) => Line::Failed(failed.clone()),
        }
    }
}

impl Trace {
    /// starts the trace now.
    pub fn start() -> Self {
        Self::starting_at(monotonic_ns())
    }

    /// starts the trace at a monotonic-clock reading taken earlier, such as the one a record's
    /// timer took.
    pub fn starting_at(start_ns: u64) -> Self {
        // the logs close together. whichever a finish takes first, a record made after it is
        // refused by every log, never kept by one the finish hasn't reached.
        let closed = Arc::default();
        Self {
            start_ns,
            started_at_unix_ms: unix_ms(),
            entries: Arc::new(parted::Parted::closing_with(&closed)),
            woken: Arc::default(),
            wakes: Arc::new(parted::Parted::closing_with(&closed)),
            waits: Waits {
                start_ns,
                log: Arc::new(parted::Parted::closing_with(&closed)),
                nested: Arc::default(),
                locks: Arc::default(),
            },
            tasks: std::sync::atomic::AtomicU64::new(1),
            journal: std::sync::OnceLock::new(),
            each_poll: std::sync::atomic::AtomicBool::new(false),
            kept: std::sync::atomic::AtomicBool::new(false),
            slots: std::sync::Mutex::default(),
            spans: Arc::new(parted::Parted::closing_with(&closed)),
        }
    }

    /// marks the trace as one its process writes. a reading that costs something only to tell
    /// the trace, such as a hash's counters or the daemon's processes, is taken only for a kept
    /// trace, so a build that writes none pays for none of them.
    pub fn keep(&self) {
        self.kept.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// whether [`Trace::keep`] was asked for.
    pub fn kept(&self) -> bool {
        self.kept.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// has the poll hooks read the worker's counters at every poll's start, for a test or a
    /// reading run. a held line's counts are then its own poll's alone, and its wait for a CPU is
    /// read from the poll's start, at two system calls a poll. a build's trace reads none at a
    /// poll's start. its counts run from the worker's last wake, and its wait for a CPU from the
    /// latest reading the worker took.
    pub fn count_each_poll(&self) {
        self.each_poll
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// whether [`Trace::count_each_poll`] was asked for.
    pub(crate) fn counts_each_poll(&self) -> bool {
        self.each_poll.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// appends every addition from now on to a journal at `path`, which it creates, so a build
    /// ended before its trace is written still names what it added. a second journal is refused.
    pub fn journal_to(&self, path: &std::path::Path) -> io::Result<()> {
        let journal = journal::Journal::create(path)?;
        self.journal
            .set(journal)
            .map_err(|_| io::Error::new(io::ErrorKind::AlreadyExists, "the trace has a journal"))
    }

    /// the first append to the journal that failed, if one did.
    pub fn journal_failure(&self) -> Option<JournalError> {
        self.journal.get().and_then(journal::Journal::failure)
    }

    /// removes the journal, once the trace that names its additions is written.
    pub fn journal_done(&self) -> io::Result<()> {
        self.journal.get().map_or(Ok(()), journal::Journal::remove)
    }

    /// where the build's waits are recorded from.
    pub fn waits(&self) -> &Waits {
        &self.waits
    }

    /// appends `entry` to the trace's record. one appended once the trace is finished isn't the
    /// build's, so it's left out.
    fn enter(&self, entry: Entry) {
        let _ = self.entries.push(entry);
    }

    /// records one run of `step` between two readings, [`Trace::now`]'s or bare monotonic-clock
    /// ones, for `unit` or for the whole build, released by `released`, whose queued times are
    /// monotonic-clock readings too. a bare reading can come from another process on this
    /// machine, since the clock is shared. the span keeps a worker's counters where both its
    /// readings were taken on it. its id is what a step its data releases names. it has none
    /// where the trace didn't keep it, for a step from before the trace's start, which fails the
    /// trace, or one recorded once the trace is finished, which isn't the build's.
    pub fn record(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        released: &[Release],
        start: impl Into<Moment>,
        end: impl Into<Moment>,
    ) -> Option<SpanId> {
        self.push(
            step,
            unit,
            released,
            (start.into(), end.into()),
            (false, SpanDetail::default()),
        )
    }

    /// records a run of `step` that was stopped before its program's exit was read, as
    /// [`Trace::record`] does, its end the moment it stopped.
    pub fn record_stopped(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        released: &[Release],
        start: impl Into<Moment>,
        end: impl Into<Moment>,
    ) -> Option<SpanId> {
        self.push(
            step,
            unit,
            released,
            (start.into(), end.into()),
            (true, SpanDetail::default()),
        )
    }

    fn push(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        released: &[Release],
        (start, end): (Moment, Moment),
        (stopped, detail): (bool, SpanDetail),
    ) -> Option<SpanId> {
        let (start_ns, end_ns, thread) = (start.ns(), end.ns(), start.thread());
        let runtime_thread = Moment::scheduling(start, end);
        let released: Option<Vec<Release>> = released
            .iter()
            .map(|release| release.map_times(|at| self.offset(at)))
            .collect();
        let (Some(Interval { start_ns, end_ns }), Some(released)) =
            (self.interval(start_ns, end_ns), released)
        else {
            self.enter(Entry::BeforeStart(step));
            return None;
        };
        // its number is its place among the spans, which is its id.
        let at = self.spans.push(Recording {
            step,
            unit: unit.cloned(),
            start_ns,
            end_ns,
            released,
            runtime_thread,
            stopped,
            task: shikumi_parallel::owner(),
            thread,
            detail: detail.boxed(),
        });
        // a trace of more spans than an id counts couldn't be written, so a span past it is
        // refused like one recorded once the trace is finished.
        at.and_then(|at| u32::try_from(at).ok()).map(SpanId)
    }

    /// a monotonic-clock reading now, with this worker's counters read just after it when this
    /// is one of the build's runtime workers. a step on it is timed with this. a span read on any
    /// other thread carries no counters rather than its own, since its lateness is a wait of the
    /// worker that started it, which another thread's counters don't measure. it carries the
    /// thread, which a capture of that thread's switches reads it on.
    pub fn now(&self) -> Moment {
        let ns = monotonic_ns();
        if wake::is_runtime_thread_of(self) {
            Moment::on_this_thread(ns)
        } else {
            Moment::off_the_workers(ns)
        }
    }

    /// times `run` as one run of `step` for the whole build.
    pub fn time<T>(
        &self,
        step: Step,
        released: &[Release],
        run: impl FnOnce() -> T,
    ) -> (T, Option<SpanId>) {
        let start = self.now();
        let value = run();
        let span = self.record(step, None, released, start, self.now());
        (value, span)
    }

    /// times a future as one run of `step`, from its first poll to its completion, for `unit` or
    /// for the whole build.
    pub async fn time_async<T>(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        released: &[Release],
        run: impl Future<Output = T>,
    ) -> (T, Option<SpanId>) {
        let start = self.now();
        let value = run.await;
        let span = self.record(step, unit, released, start, self.now());
        (value, span)
    }

    /// records a step of `chain`'s sequence between two readings, [`Trace::now`]'s or a bare
    /// monotonic-clock reading's, released by what the chain says, and makes it the data the
    /// chain's next step waits for. a step the trace didn't keep leaves the chain waiting for what
    /// it waited for.
    pub fn step(
        &self,
        chain: &mut Chain,
        step: Step,
        unit: Option<&UnitName>,
        start: impl Into<Moment>,
        end: impl Into<Moment>,
    ) -> Option<SpanId> {
        let span = self.record(step, unit, chain.released(), start, end);
        if let Some(span) = span {
            chain.followed(span);
        }
        span
    }

    /// records a step of `chain`'s sequence as [`Trace::step`] does, with what its span says
    /// beyond its times.
    pub fn step_detailed(
        &self,
        chain: &mut Chain,
        (step, unit): (Step, Option<&UnitName>),
        (start, end): (Moment, Moment),
        detail: SpanDetail,
    ) -> Option<SpanId> {
        let span = self.push(step, unit, chain.released(), (start, end), (false, detail));
        if let Some(span) = span {
            chain.followed(span);
        }
        span
    }

    /// times a future as a step of `chain`'s sequence, as [`Trace::step`] records one.
    pub async fn time_step<T>(
        &self,
        chain: &mut Chain,
        step: Step,
        unit: Option<&UnitName>,
        run: impl Future<Output = T>,
    ) -> T {
        let start = self.now();
        let value = run.await;
        self.step(chain, step, unit, start, self.now());
        value
    }

    /// records what happened to a unit.
    pub fn unit(&self, unit: &UnitName, outcome: Outcome) {
        self.enter(Entry::Unit(unit.clone(), outcome));
    }

    /// records when `unit`'s tool ran, between two monotonic-clock readings its program took,
    /// for its unit's line. a reading from before the trace's start isn't one the trace can hold,
    /// so it's left out, and the unit says nothing of its tool.
    pub fn tool(&self, unit: &UnitName, start_ns: u64, end_ns: u64) {
        if let Some(interval) = self.interval(start_ns, end_ns) {
            self.enter(Entry::Tool(unit.clone(), interval));
        }
    }

    /// a monotonic-clock reading as the trace's time. none for one from before the trace's start,
    /// which the trace can't hold.
    fn offset(&self, at_ns: u64) -> Option<u64> {
        at_ns.checked_sub(self.start_ns)
    }

    /// two monotonic-clock readings as a stretch of the trace's time, ending no earlier than it
    /// starts. none where it starts before the trace.
    fn interval(&self, start_ns: u64, end_ns: u64) -> Option<Interval> {
        Some(Interval {
            start_ns: self.offset(start_ns)?,
            end_ns: self.offset(end_ns.max(start_ns))?,
        })
    }

    /// records a part of `unit`'s setup or its program's work around its tool, between two
    /// monotonic-clock readings. one from before the trace's start is left out, as a tool's is.
    /// the unmounts part goes through [`Trace::unmounts`].
    pub fn part(&self, unit: &UnitName, part: SetupPart, start_ns: u64, end_ns: u64) {
        self.record_part(unit, part, start_ns, end_ns, None);
    }

    /// records `unit`'s unmounts part as [`Trace::part`] records any other, with what it took
    /// down.
    pub fn unmounts(&self, unit: &UnitName, start_ns: u64, end_ns: u64, unmounted: Unmounted) {
        self.record_part(unit, SetupPart::Unmounts, start_ns, end_ns, Some(unmounted));
    }

    fn record_part(
        &self,
        unit: &UnitName,
        part: SetupPart,
        start_ns: u64,
        end_ns: u64,
        unmounted: Option<Unmounted>,
    ) {
        let Some(Interval { start_ns, end_ns }) = self.interval(start_ns, end_ns) else {
            return;
        };
        self.enter(Entry::Part(
            unit.clone(),
            Part {
                part,
                start_ns,
                end_ns,
                unmounted,
            },
        ));
    }

    /// records that `unit` held `resource` between two monotonic-clock readings, its grant and its
    /// release, with the data-parallel pool's thread it's recorded on, if any, as the pool's work
    /// records its holds. a reading from before the trace's start is left out, as a tool's is. a
    /// held resource records its hold from its `drop`, which runs while a panic unwinds too, where
    /// a second panic aborts with no cause named. so appending an entry never panics.
    pub fn hold(&self, unit: &UnitName, resource: Resource, start_ns: u64, end_ns: u64) {
        let Some(Interval { start_ns, end_ns }) = self.interval(start_ns, end_ns) else {
            return;
        };
        let thread = shikumi_parallel::rayon::current_thread_index()
            .map(|index| u32::try_from(index).unwrap_or(u32::MAX));
        self.enter(Entry::Hold(
            unit.clone(),
            Hold {
                resource,
                start_ns,
                end_ns,
                thread,
            },
        ));
    }

    /// records `source` happening now. a wake from before the trace's start, or after it's
    /// finished, isn't the build's, so it's left out.
    pub fn wake(&self, source: WakeSource) {
        self.record_wake(source, None, None);
    }

    fn record_wake(&self, source: WakeSource, by: Option<WokenBy>, site: Option<WakeSite>) {
        let now = self.now();
        let Some(at_ns) = self.offset(now.ns()) else {
            return;
        };
        let _ = self.wakes.push(WakeLine {
            source,
            at_ns,
            by,
            site,
            counters: now.counters(),
        });
    }

    /// records on `unit`'s line that its derivation gives different bytes from one build to the
    /// next, found as `why` says.
    pub fn irreproducible(&self, unit: &UnitName, why: Irreproducible) {
        self.enter(Entry::Irreproducible(unit.clone(), why));
    }

    /// records on `unit`'s line the height its build's queue orders its claims by.
    pub fn height(&self, unit: &UnitName, height: u32) {
        self.enter(Entry::Height(unit.clone(), height));
    }

    /// records on `unit`'s line how the run started its task. one reading from before the trace's
    /// start is left out, as a tool's is. it takes:
    ///
    /// - the `poll` of the run's task that started it, and the units that poll started `before`
    ///   it;
    /// - four monotonic-clock readings, the start of its gathering, wrapping, spawning and that
    ///   spawn's end, and its task's first poll;
    /// - for a unit the run asked admission for before making its task, its ask and its grant,
    ///   where its gathering ends and its wait for the task begins.
    pub fn started(
        &self,
        unit: &UnitName,
        (poll, before): (Option<u64>, u32),
        [gathering, wrapping, spawning, spawned]: [u64; 4],
        asked: Option<(u64, u64)>,
        polled_ns: u64,
    ) {
        let asked = asked.and_then(|(ask, grant)| Some((ask, self.interval(ask, grant)?)));
        let gathered = asked.map_or(wrapping, |(ask, _)| ask);
        let (Some(gathering), Some(wrapping), Some(spawning), Some(polled_ns)) = (
            self.interval(gathering, gathered),
            self.interval(wrapping, spawning),
            self.interval(spawning, spawned),
            self.offset(polled_ns),
        ) else {
            return;
        };
        self.enter(Entry::Started(
            unit.clone(),
            Started {
                poll,
                before,
                gathering,
                asked: asked.map(|(_, asked)| asked),
                wrapping,
                spawning,
                polled_ns,
            },
        ));
    }

    /// records on `unit`'s line one lookup of it: the derivation and the source-reads key it was
    /// looked up by, what it found, and two pairs of monotonic-clock readings around its action
    /// index's read and its runs' read, each none where that read wasn't made. a read from before
    /// the trace's start is left out, as a tool's is.
    pub fn lookup(
        &self,
        unit: &UnitName,
        (derivation, key): (Option<&str>, Option<&str>),
        found: LookupFound,
        [by_derivation, by_key]: [Option<(u64, u64)>; 2],
    ) {
        let stretch = |read: Option<(u64, u64)>| {
            let (start, end) = read?;
            self.interval(start, end)
        };
        self.enter(Entry::Lookup(
            unit.clone(),
            Lookup {
                derivation: derivation.and_then(|derivation| Text::new(derivation).ok()),
                key: key.and_then(|key| Text::new(key).ok()),
                found,
                by_derivation: stretch(by_derivation),
                by_key: stretch(by_key),
            },
        ));
    }

    /// records, for the build line, when the records of the outputs the build handed over were
    /// committed: three monotonic-clock readings, as the write was queued and as the commit it
    /// rode in began and ended. one from before the trace's start leaves it out, as a tool's is.
    pub fn committed(&self, queued_ns: u64, (start, end): (u64, u64)) {
        if let (Some(queued_ns), Some(commit)) = (self.offset(queued_ns), self.interval(start, end))
        {
            self.enter(Entry::Committed(Committed { queued_ns, commit }));
        }
    }

    /// records that `unit` runs again on disk, for its unit's line, since its run failed for want
    /// of room in the memory root, as `why` says.
    pub fn ran_out(&self, unit: &UnitName, why: RanOut) {
        self.enter(Entry::RanOut(unit.clone(), why));
    }

    /// records what `unit`'s run again on disk did, for its unit's line.
    pub fn again(&self, unit: &UnitName, how: Again) {
        self.enter(Entry::Again(unit.clone(), how));
    }

    /// records what happened to each of many units, as one entry.
    pub fn units(&self, units: impl IntoIterator<Item = (UnitName, Outcome)>) {
        self.enter(Entry::Units(units.into_iter().collect()));
    }

    /// records store paths the build added, as absolute paths, for its build line, and appends
    /// them to the journal first, where there is one.
    pub fn added(&self, paths: impl IntoIterator<Item = String>) {
        let paths: Vec<String> = paths.into_iter().collect();
        if let Some(journal) = self.journal.get() {
            journal.append(&paths);
        }
        self.enter(Entry::Added(paths));
    }

    /// records store paths a hold of the build's own named: the one its walk makes for what it
    /// found and its inputs, which a unit's own hold isn't.
    pub fn held(&self, paths: impl IntoIterator<Item = String>) {
        self.enter(Entry::Held(paths.into_iter().collect()));
    }

    /// records store paths a generation write rooted: its store part, whoever writes it.
    pub fn rooted(&self, paths: impl IntoIterator<Item = String>) {
        self.enter(Entry::Rooted(paths.into_iter().collect()));
    }

    /// records what the whole build sent and reused.
    pub fn build(&self, build: BuildLine) {
        self.enter(Entry::Build(build));
    }

    /// a monotonic-clock reading as the trace's time, which a reading from before the trace
    /// started reads as its start.
    pub fn since_start(&self, monotonic_ns: u64) -> u64 {
        self.offset(monotonic_ns).unwrap_or(0)
    }

    /// records the threads started outside the pools over the build's units, which its build line
    /// says.
    pub fn threads(&self, threads: Threads) {
        self.enter(Entry::Threads(threads));
    }

    /// records the runtime's blocking pool as the build's units began and ended, which its build
    /// line says.
    pub fn blocking_pool(&self, pool: BlockingPool) {
        self.enter(Entry::BlockingPool(pool));
    }

    /// records that the build failed, so its trace ends with what it added rather than a build
    /// line.
    pub fn failed(&self) {
        self.enter(Entry::Failed);
    }

    /// the trace's lines as [`Trace::finish`] gives them, or, where what was recorded breaks the
    /// trace's rules, that error beside the header and a failed line naming every store path the
    /// build added. those paths are in the store whatever the steps' record says, and only the
    /// trace names them for whoever deletes them.
    pub fn finish_naming_added(&self) -> Result<Finished, Box<(TraceError, Finished)>> {
        self.settle_polls();
        self.finish_recorded(Recorded::of(self.entries.take()))
            .map_err(|(error, added)| {
                let named = Finished {
                    header: self.header(),
                    spans: Vec::new(),
                    units: Vec::new(),
                    wakes: Vec::new(),
                    waits: Vec::new(),
                    locks: Vec::new(),
                    end: Some(End::Failed(FailedLine {
                        added: added.into_iter().collect(),
                    })),
                };
                Box::new((error, named))
            })
    }

    /// the trace's lines, or the first rule what was recorded breaks. it takes what was
    /// recorded, so a failed build's caller can finish it while a task it stopped still holds a
    /// handle.
    ///
    /// it first waits for the traced runtimes' polls under way to end, up to
    /// [`SCHEDULING_BOUND_NS`]. one still under way then has held its worker past the late bound,
    /// so it's a held line that ends here. called on one of those runtimes' own workers, it waits
    /// for none, and a poll that hasn't passed the bound yet and goes on past it is missing.
    pub fn finish(&self) -> Result<Finished, TraceError> {
        self.settle_polls();
        self.finish_recorded(Recorded::of(self.entries.take()))
            .map_err(|(error, _)| error)
    }

    /// the trace's header line.
    fn header(&self) -> Header {
        Header {
            schema_version: TraceVersion,
            started_at_unix_ms: self.started_at_unix_ms,
            started_at_monotonic_ns: self.start_ns,
        }
    }

    /// [`Trace::finish`], from the entries it took, or the rule they break beside every store
    /// path they say the build added.
    fn finish_recorded(
        &self,
        recorded: Recorded,
    ) -> Result<Finished, (TraceError, std::collections::BTreeSet<String>)> {
        let wakes = self.wakes.take();
        let nested = self
            .waits
            .nested
            .lock()
            .map(|nested| nested.clone())
            .unwrap_or_default();
        let waits: Vec<WaitLine> = self
            .waits
            .log
            .take_with(Pending::line)
            .into_iter()
            .map(
                |wait| match wait.task().and_then(|task| Waits::outermost(&nested, task)) {
                    Some(within) => wait.with_within(Some(within)),
                    None => wait,
                },
            )
            .collect();
        let holds = self.waits.finish_locks();
        let recordings = self.spans.take();
        if let Some(step) = recorded.before_start {
            return Err((TraceError::BeforeStart(step), recorded.added));
        }
        let spans = match spans_of(recordings) {
            Ok(spans) => spans,
            Err(error) => return Err((error, recorded.added)),
        };
        let locks = holds
            .into_iter()
            .filter_map(|holding| holding.line(&spans))
            .collect();
        let parts = match parts_of(recorded.parts) {
            Ok(parts) => parts,
            Err(error) => return Err((error, recorded.added)),
        };
        // each unit's extras gathered once, by its name. a unit's first height and start are
        // its own.
        let mut extras: std::collections::HashMap<Text, Extras> = std::collections::HashMap::new();
        for (unit, parts) in parts {
            extras.entry(unit).or_default().parts = parts;
        }
        for (unit, interval) in recorded.tools {
            extras.entry(text(unit)).or_default().tool = Some(interval);
        }
        for (unit, hold) in recorded.holds {
            extras.entry(text(unit)).or_default().holds.push(hold);
        }
        for (unit, why) in recorded.ran_out {
            extras.entry(text(unit)).or_default().ran_out = Some(why);
        }
        for (unit, how) in recorded.again {
            extras.entry(text(unit)).or_default().again = Some(how);
        }
        for (unit, why) in recorded.irreproducible {
            extras.entry(text(unit)).or_default().irreproducible = Some(why);
        }
        for (unit, height) in recorded.heights {
            extras
                .entry(text(unit))
                .or_default()
                .height
                .get_or_insert(height);
        }
        for (unit, start) in recorded.started {
            extras
                .entry(text(unit))
                .or_default()
                .started
                .get_or_insert(start);
        }
        for (unit, lookup) in recorded.lookups {
            extras.entry(text(unit)).or_default().lookups.push(lookup);
        }
        Ok(Finished {
            header: self.header(),
            spans,
            units: recorded
                .units
                .into_iter()
                .map(|(unit, outcome)| {
                    let unit = text(unit);
                    let extras = extras.remove(&unit).unwrap_or_default();
                    UnitLine {
                        tool: extras.tool,
                        parts: extras.parts,
                        holds: extras.holds,
                        ran_out: extras.ran_out,
                        again: extras.again,
                        irreproducible: extras.irreproducible,
                        height: extras.height,
                        started: extras.started,
                        lookups: extras.lookups,
                        unit,
                        outcome,
                    }
                })
                .collect(),
            wakes,
            waits,
            locks,
            end: match (recorded.failed, recorded.build) {
                (true, _) => Some(End::Failed(FailedLine {
                    added: recorded.added.into_iter().collect(),
                })),
                (false, Some(build)) => Some(End::Built(Box::new(BuildLine {
                    added: recorded.added.into_iter().collect(),
                    held: recorded.held.into_iter().collect(),
                    rooted: recorded.rooted.into_iter().collect(),
                    blocking_pool: build.blocking_pool.or(recorded.blocking_pool),
                    threads: build.threads.or(recorded.threads),
                    records: build.records.or(recorded.committed.map(Box::new)),
                    ..build
                }))),
                (false, None) => None,
            },
        })
    }
}

/// what a unit's line carries beside its outcome, as the trace recorded it by the unit's name.
#[derive(Default)]
struct Extras {
    tool: Option<Interval>,
    parts: Vec<Part>,
    holds: Vec<Hold>,
    ran_out: Option<RanOut>,
    again: Option<Again>,
    irreproducible: Option<Irreproducible>,
    height: Option<u32>,
    started: Option<Started>,
    lookups: Vec<Lookup>,
}

/// a unit's name as its lines write it.
fn text(name: UnitName) -> Text {
    Arc::unwrap_or_clone(name.0)
}

/// the spans `recordings` make, in their order, or the first rule one breaks.
fn spans_of(recordings: Vec<Recording>) -> Result<Vec<Span>, TraceError> {
    let mut spans = Vec::with_capacity(recordings.len());
    for recording in recordings {
        let SpanDetail {
            spread,
            wal_pages,
            copied_pages,
            staging,
        } = recording.detail.as_deref().copied().unwrap_or_default();
        // as written, so a recording is held to every rule a reader holds a span to.
        let span = Span::try_from(RawSpan {
            step: recording.step,
            unit: recording.unit.map(text),
            start_ns: recording.start_ns,
            end_ns: recording.end_ns,
            released: recording.released,
            runtime_thread: recording.runtime_thread,
            stopped: recording.stopped,
            task: recording.task,
            thread: recording.thread,
            spread,
            wal_pages,
            copied_pages,
            staging,
        })
        .map_err(TraceError::Span)?;
        follows(&spans, &span).map_err(TraceError::Span)?;
        spans.push(span);
    }
    partway(&spans.iter().collect::<Vec<_>>()).map_err(TraceError::Span)?;
    Ok(spans)
}

/// each unit's setup parts, or the first rule one breaks.
fn parts_of(
    recorded: Vec<(UnitName, Part)>,
) -> Result<std::collections::HashMap<Text, Vec<Part>>, TraceError> {
    let mut parts: std::collections::HashMap<Text, Vec<Part>> = std::collections::HashMap::new();
    for (unit, part) in recorded {
        let part = Part::try_from(RawPart::from(part)).map_err(TraceError::Part)?;
        part.check(Unmounts::Measured).map_err(TraceError::Part)?;
        parts.entry(text(unit)).or_default().push(part);
    }
    Ok(parts)
}

impl Finished {
    /// writes the trace as JSON lines: the header, the spans, the units, the waits, the locks, the
    /// wakes, then the build's line, which a reader takes as the last.
    /// a large build's spans and units are most of its trace, so they're serialized in chunks on
    /// the data-parallel pool and written in their order.
    pub fn write(&self, out: &mut impl io::Write) -> io::Result<()> {
        fn line(line: &Line, out: &mut Vec<u8>) -> io::Result<()> {
            serde_json::to_writer(&mut *out, line).map_err(io::Error::from)?;
            out.push(b'\n');
            Ok(())
        }
        fn chunked<T: Sync>(
            items: &[T],
            each: impl Fn(&T) -> Line + Sync,
        ) -> io::Result<Vec<Vec<u8>>> {
            use shikumi_parallel::rayon::prelude::*;
            items
                .par_chunks(CHUNK)
                .map(|chunk| {
                    let mut bytes = Vec::new();
                    for item in chunk {
                        line(&each(item), &mut bytes)?;
                    }
                    Ok(bytes)
                })
                .collect()
        }
        const CHUNK: usize = 1024;
        let mut head = Vec::new();
        line(&Line::Header(self.header.clone()), &mut head)?;
        out.write_all(&head)?;
        for chunk in chunked(&self.spans, |span| Line::Span(span.clone()))? {
            out.write_all(&chunk)?;
        }
        for chunk in chunked(&self.units, |unit| Line::Unit(unit.clone()))? {
            out.write_all(&chunk)?;
        }
        for chunk in chunked(&self.waits, |wait| Line::Wait(wait.clone()))? {
            out.write_all(&chunk)?;
        }
        for chunk in chunked(&self.locks, |lock| Line::Lock(lock.clone()))? {
            out.write_all(&chunk)?;
        }
        for chunk in chunked(&self.wakes, |wake| Line::Wake(wake.clone()))? {
            out.write_all(&chunk)?;
        }
        if let Some(end) = &self.end {
            let mut tail = Vec::new();
            line(&end.line(), &mut tail)?;
            out.write_all(&tail)?;
        }
        Ok(())
    }

    /// the wall time at least one span covers, in nanoseconds. the rest went to work no span
    /// names, such as scheduling and waiting.
    pub fn covered_ns(&self) -> u64 {
        let mut spans: Vec<(u64, u64)> =
            self.spans.iter().map(|s| (s.start_ns, s.end_ns)).collect();
        spans.sort_unstable();
        let (mut covered, mut reach) = (0, 0);
        for (start, end) in spans {
            let start = start.max(reach);
            if end > start {
                covered += end - start;
                reach = end;
            }
        }
        covered
    }
}

/// holds this thread on its CPU until it has run `held` there, however long the machine keeps it
/// off one, for a test that needs work whose own time on a CPU is known. a spin timed by the wall
/// would run less than that on a loaded machine.
#[cfg(test)]
pub(crate) fn on_cpu_for(held: std::time::Duration) {
    let cpu_ns = || {
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `now` is a valid timespec that lives across the call, which writes it, and
        // CLOCK_THREAD_CPUTIME_ID is a clock the supported kernels all have.
        let read = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
        assert_eq!(read, 0, "reading the thread's CPU clock");
        u64::try_from(now.tv_sec).unwrap() * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap()
    };
    let until = cpu_ns() + u64::try_from(held.as_nanos()).unwrap();
    while cpu_ns() < until {
        std::hint::spin_loop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a hold is recorded from a `drop`, which runs while a panic unwinds, where a second panic
    // aborts with no cause named. so a hold a drop records as its thread's panic unwinds is
    // recorded, rather than lost or panicking again.
    #[test]
    fn a_hold_is_recorded_from_a_drop_as_a_panic_unwinds() {
        struct Held<'a>(&'a Trace, &'a UnitName);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                let now = monotonic_ns();
                self.0.hold(self.1, Resource::Admission, now, now + 1);
            }
        }
        let trace = Trace::start();
        let unit = UnitName::new("held").unwrap();
        trace.unit(&unit, Outcome::Reused);
        let unwound = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let _held = Held(&trace, &unit);
                    panic!("a panic while a resource is held, on purpose");
                })
                .join()
        });
        assert!(unwound.is_err());
        let units = trace.finish().unwrap().units;
        assert_eq!(units[0].holds.len(), 1, "{units:?}");
    }

    /// one line of every kind, which the schema test walks: a kind added to [`Line`] without a
    /// line here leaves the schema with a kind this list lacks, and fails.
    fn one_of_each() -> Vec<Line> {
        let unit = Text::new("u0000").unwrap();
        vec![
            Line::Header(Header {
                schema_version: TraceVersion,
                started_at_unix_ms: 1,
                started_at_monotonic_ns: 1,
            }),
            Line::Span(
                Span::new(Step::KeyedStage, None, 0, 1, vec![Release::Start])
                    .unwrap()
                    .with_detail(SpanDetail {
                        staging: Some(Staging {
                            files: 2,
                            threads: 1,
                            ..Staging::default()
                        }),
                        ..SpanDetail::default()
                    }),
            ),
            Line::Span(
                Span::new(
                    Step::Compile,
                    Some(unit.clone()),
                    1,
                    2,
                    vec![
                        Release::Start,
                        Release::Queued {
                            resource: Resource::BuildSlot,
                            asked_ns: 0,
                            granted_ns: 1,
                            asked_runtime_thread: None,
                            granted_runtime_thread: None,
                        },
                    ],
                )
                .unwrap()
                .with_runtime_thread(Some(
                    Scheduling::new(
                        Schedstat {
                            on_cpu_ns: 1,
                            run_delay_ns: 2,
                            thread: Some(9),
                        },
                        Schedstat {
                            on_cpu_ns: 3,
                            run_delay_ns: 4,
                            thread: Some(9),
                        },
                    )
                    .unwrap(),
                )),
            ),
            Line::Span(
                Span::new(
                    Step::OutputAdd,
                    Some(unit.clone()),
                    2,
                    3,
                    vec![
                        Release::After { span: SpanId(0) },
                        Release::Partway {
                            step: Step::Compile,
                            unit: unit.clone(),
                            at_ns: 1,
                        },
                        Release::Queued {
                            resource: Resource::WriteLock,
                            asked_ns: 1,
                            granted_ns: 2,
                            asked_runtime_thread: None,
                            granted_runtime_thread: None,
                        },
                        Release::HeldBy {
                            resource: Resource::WriteLock,
                            span: SpanId(0),
                            start_ns: 1,
                            end_ns: 2,
                        },
                    ],
                )
                .unwrap(),
            ),
            Line::Unit(UnitLine {
                tool: Some(Interval {
                    start_ns: 1,
                    end_ns: 2,
                }),
                parts: vec![
                    Part {
                        part: SetupPart::Unmounts,
                        start_ns: 1,
                        end_ns: 2,
                        unmounted: Some(Unmounted {
                            entries: 3,
                            cpu_ns: 1,
                        }),
                    },
                    Part {
                        part: SetupPart::Binds,
                        start_ns: 1,
                        end_ns: 2,
                        unmounted: None,
                    },
                ],
                holds: vec![Hold {
                    resource: Resource::BuildSlot,
                    start_ns: 1,
                    end_ns: 2,
                    thread: None,
                }],
                ..UnitLine::of(unit, Outcome::Reused)
            }),
            Line::Build(BuildLine {
                source_bytes_sent: 1,
                output_bytes_sent: 2,
                reused: Some(3),
                added: vec!["/nix/store/00000000000000000000000000000000-a".to_owned()],
                handed: Handed::of(["/nix/store/00000000000000000000000000000000-b".to_owned()]),
                ..BuildLine::default()
            }),
            Line::Failed(FailedLine {
                added: vec!["/nix/store/00000000000000000000000000000000-a".to_owned()],
            }),
            Line::Wake(WakeLine {
                source: WakeSource::Woke,
                at_ns: 7,
                by: Some(WokenBy::Blocking),
                site: Some(WakeSite {
                    file: "crates/a/src/lib.rs".into(),
                    line: NonZeroU32::MIN,
                }),
                counters: Some(Schedstat {
                    on_cpu_ns: 5,
                    run_delay_ns: 6,
                    thread: Some(9),
                }),
            }),
            Line::Wait(
                WaitLine::new(
                    WaitKind::Job,
                    Some(WakeSite {
                        file: "crates/a/src/lib.rs".into(),
                        line: NonZeroU32::MIN,
                    }),
                    None,
                    (2, 4, 9),
                )
                .unwrap(),
            ),
            Line::Lock(
                LockLine::new(
                    Text::new("/roots/lock").unwrap(),
                    (
                        Some(WakeSite {
                            file: "crates/a/src/lib.rs".into(),
                            line: NonZeroU32::MIN,
                        }),
                        Some(1),
                        Some(Step::State),
                    ),
                    3,
                    Some(5),
                )
                .unwrap(),
            ),
        ]
    }

    // a take recorded through `on_wait` names the lock it was given and runs from the hook's call
    // to the lock being held, and reads back as a lock wait. one recorded after the trace is
    // finished isn't the build's, and isn't written.
    #[test]
    fn a_lock_wait_names_its_lock_and_runs_from_its_wait_to_its_hold() {
        let trace = Trace::start();
        let before = monotonic_ns() - trace.start_ns;
        let held = (trace.waits().on_wait())(std::path::Path::new("/state/ingest.lock"));
        std::thread::sleep(std::time::Duration::from_millis(2));
        held();
        let after = monotonic_ns() - trace.start_ns;
        let finished = trace.finish().unwrap();
        (trace.waits().on_wait())(std::path::Path::new("/late.lock"))();
        assert_eq!(trace.finish().unwrap().waits, Vec::new());
        let mut bytes = Vec::new();
        finished.write(&mut bytes).unwrap();
        let lines = read(std::str::from_utf8(&bytes).unwrap()).unwrap();
        let waits: Vec<&WaitLine> = lines.iter().filter_map(Line::wait).collect();
        let [wait] = waits.as_slice() else {
            panic!("one wait was recorded: {waits:?}");
        };
        assert_eq!(wait.kind(), WaitKind::Lock);
        assert_eq!(wait.what().map(Text::as_str), Some("/state/ingest.lock"));
        assert!(
            before <= wait.asked_ns()
                && wait.asked_ns() + 2_000_000 <= wait.ended_ns()
                && wait.ended_ns() <= after,
            "{wait:?} isn't the wait from {before} ns to {after} ns"
        );
    }

    // a take through `on_wait` writes a lock line in the taker's trace, from the take to the
    // release. it names the lock, the line that asked for the hook, the task, and the step that
    // task's span covered the take with. a lock still held as the trace finishes has no release.
    // the take's wait line names the same line.
    #[test]
    fn a_lock_s_hold_is_written_from_its_take_to_its_release() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Trace::start();
        let (kept, asked_at) = runtime.block_on(trace.watched(async {
            let start = trace.now();
            let (on_wait, asked_at) = (trace.waits().on_wait(), line!());
            let holding = on_wait(std::path::Path::new("/roots/lock"))();
            drop(holding);
            let kept = (trace.waits().on_wait())(std::path::Path::new("/ingest/lock"))();
            trace.step(
                &mut Chain::of(vec![Release::Start]),
                Step::State,
                None,
                start,
                trace.now(),
            );
            (kept, asked_at)
        }));
        let mut bytes = Vec::new();
        trace.finish().unwrap().write(&mut bytes).unwrap();
        drop(kept);
        let lines: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let site = serde_json::json!({"file": file!(), "line": asked_at});
        let locks: Vec<&serde_json::Value> =
            lines.iter().filter(|line| line["kind"] == "lock").collect();
        let [released, still] = locks.as_slice() else {
            panic!("two holds were written: {lines:?}");
        };
        assert_eq!(released["path"], "/roots/lock", "{released}");
        assert_eq!(released["site"], site, "{released}");
        assert_eq!(released["step"], "state", "{released}");
        assert_eq!(released["task"], 1, "{released}");
        assert!(
            released["released_ns"].as_u64() >= released["taken_ns"].as_u64()
                && released["taken_ns"].as_u64().is_some(),
            "{released}"
        );
        assert_eq!(still["path"], "/ingest/lock", "{still}");
        assert!(still["released_ns"].is_null(), "{still}");
        let waits: Vec<&serde_json::Value> = lines
            .iter()
            .filter(|line| line["kind"] == "wait" && line["on"] == "lock")
            .collect();
        assert_eq!(waits.len(), 2, "{lines:?}");
        assert_eq!(waits[0]["site"], site, "{}", waits[0]);
    }

    // an owner runs no watched task: a take outside every task is under the step of the shortest
    // span recorded outside every task that covers it.
    #[test]
    fn a_take_outside_every_task_is_under_the_step_that_covers_it() {
        let trace = Trace::start();
        let start = trace.now();
        let held = (trace.waits().on_wait())(std::path::Path::new("/roots/lock"))();
        drop(held);
        trace.step(
            &mut Chain::of(vec![Release::Start]),
            Step::Rooting,
            None,
            start,
            trace.now(),
        );
        let locks = trace.finish().unwrap().locks;
        let [lock] = locks.as_slice() else {
            panic!("one hold was written: {locks:?}");
        };
        assert_eq!((lock.task(), lock.step()), (None, Some(Step::Rooting)));
    }

    // a wait made for a watched future that another watched future awaits inside its own poll, as
    // a command's task awaits its rooted build, says the outer task: its line carries the task
    // it was made for and the one whose poll polled that, and a wait of the outer task carries
    // none.
    #[test]
    fn a_wait_of_a_future_awaited_inside_another_task_names_that_task() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let record = |trace: &Trace| {
            let at = monotonic_ns();
            trace.waits().record(
                WaitKind::Sleep,
                None,
                None,
                shikumi_parallel::owner(),
                (at, at, at + 1),
            );
        };
        runtime.block_on(trace.watched(async {
            // the outer poll's own work held past the busy bound, as load can make any poll: a
            // busy line of its own, which the sleeps this test plants don't count.
            let until = monotonic_ns() + 2 * wake::BUSY.as_nanos() as u64;
            while monotonic_ns() < until {
                std::hint::spin_loop();
            }
            record(&trace);
            trace.watched(async { record(&trace) }).await;
        }));
        let waits = Arc::into_inner(trace).unwrap().finish().unwrap().waits;
        let said: Vec<(Option<u64>, Option<u64>)> = waits
            .iter()
            .filter(|wait| wait.kind() == WaitKind::Sleep)
            .map(|wait| (wait.task(), wait.within()))
            .collect();
        assert_eq!(said, [(Some(1), None), (Some(2), Some(1))]);
    }

    // a blocking job one of the build's watched tasks awaits is a job wait of its trace, named by
    // the call that started it: with the pool's one thread held by a job ahead of it, its hop,
    // handed to taken, is that job's time, and its own work is its own.
    #[test]
    fn a_job_held_up_by_a_busy_pool_is_a_job_wait_with_its_hop() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let hold = std::time::Duration::from_millis(30);
        // the job ahead counts its hold from when the job behind has been handed to the pool, so
        // the hop is the whole hold however late either starts.
        let (handed, behind_handed) = std::sync::mpsc::channel();
        let behind_at = line!() + 6;
        runtime.block_on(trace.watched(async move {
            let ahead = shikumi_parallel::start_blocking(move || {
                behind_handed.recv().unwrap();
                std::thread::sleep(hold);
            });
            let behind = shikumi_parallel::blocking(move || std::thread::sleep(hold / 3));
            // the job behind is handed over at its first poll, which join makes before this one.
            let ((), ahead, ()) = tokio::join!(biased; behind, ahead, async move {
                handed.send(()).unwrap();
            });
            ahead.unwrap();
        }));
        let waits = trace.finish().unwrap().waits;
        let jobs: Vec<&WaitLine> = waits
            .iter()
            .filter(|wait| wait.kind() == WaitKind::Job)
            .collect();
        assert_eq!(jobs.len(), 2, "{waits:?}");
        assert!(jobs.iter().all(|job| {
            job.site()
                .is_some_and(|site| site.file.ends_with("crates/trace/src/lib.rs"))
        }));
        let behind = jobs
            .iter()
            .find(|job| job.site().is_some_and(|site| site.line.get() == behind_at))
            .expect("the job behind is named by the call that started it");
        assert!(
            behind.ended_ns() - behind.began_ns() >= 10_000_000,
            "the job behind ran less than its own 10 ms: {behind:?}"
        );
        assert!(
            behind.began_ns() - behind.asked_ns() >= 20_000_000,
            "the job behind waited no hop for the pool's one thread: {behind:?}"
        );
    }

    // a wait line's times run in order, and only a job's begins after its ask.
    #[test]
    fn a_wait_s_times_are_checked() {
        assert!(WaitLine::new(WaitKind::Job, None, None, (2, 4, 9)).is_ok());
        assert!(WaitLine::new(WaitKind::Job, None, None, (5, 4, 9)).is_err());
        assert!(WaitLine::new(WaitKind::Lock, None, None, (2, 4, 9)).is_err());
        assert!(WaitLine::new(WaitKind::Sleep, None, None, (2, 2, 1)).is_err());
    }

    // a held poll's line carries what its thread counted and reads back with it. a line of any
    // other kind that says it carries counts is refused, since nothing counts over one.
    #[test]
    fn only_a_held_line_carries_its_thread_s_counts() {
        let counts = Counts {
            since: CountedSince::Woke,
            usage: Usage {
                minor_faults: 1,
                major_faults: 0,
                voluntary_switches: 2,
                involuntary_switches: 0,
            },
        };
        let held = WaitLine::new(WaitKind::Held, None, None, (2, 2, 9))
            .unwrap()
            .with_counts(Some(counts));
        let text = serde_json::to_string(&held).unwrap();
        let read: WaitLine = serde_json::from_str(&text).unwrap();
        assert_eq!(read.counts(), Some(counts));
        let busy = text.replace("\"on\":\"held\"", "\"on\":\"busy\"");
        assert!(
            serde_json::from_str::<WaitLine>(&busy).is_err(),
            "a busy line with counts was read: {busy}"
        );
    }

    // each thread records its wait lines apart, and the trace gives them back in the order they
    // were recorded, whichever thread recorded each. a line recorded once it's finished is left
    // out.
    #[test]
    fn wait_lines_from_many_threads_come_back_in_their_order() {
        let trace = Trace::start();
        let record = |task: u64| {
            let now = monotonic_ns();
            trace
                .waits()
                .record(WaitKind::Sleep, None, None, Some(task), (now, now, now));
        };
        for task in 0..6 {
            if task % 2 == 0 {
                record(task);
            } else {
                std::thread::scope(|scope| {
                    scope.spawn(|| record(task));
                });
            }
        }
        let waits = trace.finish().unwrap().waits;
        assert_eq!(
            waits.iter().map(WaitLine::task).collect::<Vec<_>>(),
            (0..6).map(Some).collect::<Vec<_>>()
        );
        record(6);
        assert!(trace.finish().unwrap().waits.is_empty());
    }

    // a wait line keeps what only a held poll's line carries apart from the line, so the common
    // line, which a finished trace holds one of for every wait, takes 128 bytes or less.
    #[test]
    fn a_wait_line_takes_128_bytes_or_less() {
        let size = std::mem::size_of::<WaitLine>();
        assert!(size <= 128, "{size} bytes");
    }

    // a wait line, held or not, writes as its fields as written do and reads back as itself, so
    // what a line keeps apart changes nothing in the trace's JSON.
    #[test]
    fn a_wait_line_writes_as_its_fields_and_reads_back() {
        let counts = Counts {
            since: CountedSince::Poll,
            usage: Usage {
                minor_faults: 1,
                ..Usage::default()
            },
        };
        let cpu_wait = CpuWait::new(2, 3).unwrap();
        let held = WaitLine::new(WaitKind::Held, None, None, (10, 10, 20))
            .unwrap()
            .with_task(Some(4))
            .with_thread(Some(5))
            .with_counts(Some(counts))
            .with_cpu_wait(Some(cpu_wait))
            .unwrap();
        let job = WaitLine::new(WaitKind::Job, None, None, (1, 2, 3))
            .unwrap()
            .with_task(Some(1));
        let raw =
            |line: &WaitLine, task, thread, times: (u64, u64, u64), counts, cpu_wait| RawWaitLine {
                on: line.kind(),
                site: None,
                what: None,
                task,
                thread,
                asked_ns: times.0,
                began_ns: times.1,
                ended_ns: times.2,
                counts,
                cpu_wait,
                on_cpu: None,
                unfinished_wait_ns: None,
                within: None,
            };
        let written = [
            (
                raw(
                    &held,
                    Some(4),
                    Some(5),
                    (10, 10, 20),
                    Some(counts),
                    Some(cpu_wait),
                ),
                held,
            ),
            (raw(&job, Some(1), None, (1, 2, 3), None, None), job),
        ];
        for (raw, line) in written {
            let text = serde_json::to_string(&line).unwrap();
            assert_eq!(text, serde_json::to_string(&raw).unwrap());
            assert_eq!(serde_json::from_str::<WaitLine>(&text).unwrap(), line);
        }
    }

    // a span and its recording keep what only a few steps carry apart from them, so the common
    // span, which a trace holds one of for every run, stays small. growing either is a change to
    // what every span costs.
    #[test]
    fn a_span_and_its_recording_keep_their_size() {
        assert_eq!(
            (
                std::mem::size_of::<Span>(),
                std::mem::size_of::<Recording>()
            ),
            (152, 136)
        );
    }

    // a record keeps its wait in 72 bytes until the trace finishes, so its thread's part writes
    // little fresh memory per record. growing it is a change to what every record costs.
    #[test]
    fn a_kept_wait_takes_72_bytes() {
        assert_eq!(std::mem::size_of::<Pending>(), 72);
    }

    // waits enough for their lines to be built in several pieces at once come back in the order
    // they were recorded.
    #[test]
    fn many_waits_read_back_in_their_order() {
        let trace = Trace::start();
        let start = trace.waits().start_ns;
        for at in 0..20_000u64 {
            trace.waits().record(
                WaitKind::Job,
                None,
                None,
                Some(at),
                (start + at, start + at, start + at + 1),
            );
        }
        let tasks: Vec<Option<u64>> = trace
            .finish()
            .unwrap()
            .waits
            .iter()
            .map(WaitLine::task)
            .collect();
        assert_eq!(tasks, (0..20_000).map(Some).collect::<Vec<_>>());
    }

    // a wait kept until the trace finishes reads back as the line its record would have made,
    // with what a lock's and a held poll's carry, and one no line holds is left out.
    #[test]
    fn a_kept_wait_reads_back_as_its_line() {
        let trace = Trace::start();
        let start = trace.waits().start_ns;
        let site = std::panic::Location::caller();
        let counts = Counts {
            since: CountedSince::Poll,
            usage: Usage {
                minor_faults: 1,
                ..Usage::default()
            },
        };
        let cpu_wait = CpuWait::new(2, 3).unwrap();
        trace.waits().record_on(
            WaitKind::Held,
            Some(site),
            None,
            Tags {
                task: Some(4),
                thread: Some(5),
                counts: Some(counts),
                cpu_wait: Some(cpu_wait),
                on_cpu: None,
                unfinished_wait_ns: None,
            },
            Times {
                asked_ns: start + 10,
                began_ns: start + 10,
                ended_ns: start + 20,
            },
        );
        trace.waits().record(
            WaitKind::Lock,
            None,
            Some("/state/ingest.lock"),
            None,
            (start + 30, start + 30, start + 31),
        );
        trace.waits().record_on(
            WaitKind::Lock,
            None,
            None,
            Tags {
                counts: Some(counts),
                ..Tags::default()
            },
            Times {
                asked_ns: start + 40,
                began_ns: start + 40,
                ended_ns: start + 41,
            },
        );
        // a lock's wait that began after its ask is no line's.
        trace.waits().record(
            WaitKind::Lock,
            None,
            None,
            None,
            (start + 50, start + 51, start + 52),
        );
        let waits = trace.finish().unwrap().waits;
        let held = WaitLine::new(
            WaitKind::Held,
            Some(WakeSite {
                file: Cow::Borrowed(site.file()),
                line: NonZeroU32::new(site.line()).unwrap(),
            }),
            None,
            (10, 10, 20),
        )
        .unwrap()
        .with_task(Some(4))
        .with_thread(Some(5))
        .with_counts(Some(counts))
        .with_cpu_wait(Some(cpu_wait))
        .unwrap();
        let lock = WaitLine::new(
            WaitKind::Lock,
            None,
            Some(Text::new("/state/ingest.lock").unwrap()),
            (30, 30, 31),
        )
        .unwrap();
        assert_eq!(waits[..2], [held, lock]);
        assert_eq!(waits.len(), 3, "{waits:?}");
    }

    // only a held line says its worker's wait for a CPU, as a range within the poll: a range on
    // any other line, upside down, or past the poll's length is refused.
    #[test]
    fn only_a_held_line_carries_its_wait_for_a_cpu_within_its_length() {
        let held = WaitLine::new(WaitKind::Held, None, None, (2, 2, 9)).unwrap();
        let carried = held
            .clone()
            .with_cpu_wait(CpuWait::new(1, 7))
            .expect("a range within the poll");
        let text = serde_json::to_string(&carried).unwrap();
        assert_eq!(
            serde_json::from_str::<WaitLine>(&text).unwrap().cpu_wait(),
            CpuWait::new(1, 7)
        );
        for refused in [
            text.replace("\"on\":\"held\"", "\"on\":\"busy\""),
            text.replace("\"most_ns\":7", "\"most_ns\":8"),
            text.replace("\"least_ns\":1", "\"least_ns\":8"),
        ] {
            assert!(
                serde_json::from_str::<WaitLine>(&refused).is_err(),
                "read: {refused}"
            );
        }
        assert_eq!(held.with_cpu_wait(CpuWait::new(0, 8)), None);
    }

    // a busy or held poll's time on its CPU is read back as written, and refused on any other
    // line, past the poll's length, or with its least past its most. a trace from before lines
    // said reads a busy line with none.
    #[test]
    fn only_a_busy_or_held_line_carries_its_time_on_a_cpu_within_its_length() {
        let busy = WaitLine::new(WaitKind::Busy, None, None, (10, 10, 17))
            .unwrap()
            .with_on_cpu(OnCpu::new(1, 7))
            .unwrap();
        let text = serde_json::to_string(&busy).unwrap();
        let held = text.replace("\"on\":\"busy\"", "\"on\":\"held\"");
        for line in [&text, &held] {
            assert_eq!(
                serde_json::from_str::<WaitLine>(line).unwrap().on_cpu(),
                OnCpu::new(1, 7),
                "{line}"
            );
        }
        for refused in [
            text.replace("\"on\":\"busy\"", "\"on\":\"sleep\""),
            text.replace("\"most_ns\":7", "\"most_ns\":8"),
            text.replace("\"least_ns\":1", "\"least_ns\":8"),
        ] {
            assert!(
                serde_json::from_str::<WaitLine>(&refused).is_err(),
                "read: {refused}"
            );
        }
        assert_eq!(busy.clone().with_on_cpu(OnCpu::new(0, 8)), None);
        let older = text.replace(",\"on_cpu\":{\"least_ns\":1,\"most_ns\":7}", "");
        assert_ne!(older, text, "the line wrote no time on a CPU: {text}");
        assert_eq!(
            serde_json::from_str::<WaitLine>(&older).unwrap().on_cpu(),
            None
        );
    }

    // a poll's own work on its CPU is bounded by its thread's readings either side: what they
    // count off the CPU can't be its work, what they count on it can't pass its own wall, and the
    // watched polls inside it aren't its own. readings of two threads, or that don't bracket the
    // poll, bound nothing.
    #[test]
    fn a_poll_s_own_work_on_its_cpu_is_bounded_by_its_readings_either_side() {
        let at = |on_cpu_ns| Schedstat {
            on_cpu_ns,
            run_delay_ns: 0,
            thread: Some(1),
        };
        // readings at 0 and 100 around a poll from 10 to 90: 60 on its CPU, so 40 off it, which
        // leaves at least 40 of the poll's 80, and at most 60, on it.
        assert_eq!(
            Bound::on_cpu_across((0, at(0)), (10, 90), 0, (100, at(60))),
            OnCpu::new(40, 60)
        );
        // 30 of it inside other watched polls: its own wall is 50.
        assert_eq!(
            Bound::on_cpu_across((0, at(0)), (10, 90), 30, (100, at(60))),
            OnCpu::new(10, 50)
        );
        // on its CPU the whole time: exact.
        assert_eq!(
            Bound::on_cpu_across((10, at(0)), (10, 90), 0, (90, at(80))),
            OnCpu::new(80, 80)
        );
        let elsewhere = Schedstat {
            thread: Some(2),
            ..at(60)
        };
        assert_eq!(
            Bound::on_cpu_across((0, at(0)), (10, 90), 0, (100, elsewhere)),
            None
        );
        assert_eq!(
            Bound::on_cpu_across((20, at(0)), (10, 90), 0, (100, at(60))),
            None
        );
        assert_eq!(
            Bound::on_cpu_across((0, at(70)), (10, 90), 0, (100, at(60))),
            None
        );
    }

    // a holder says whom a queue waited behind, so one beside no queue for its resource, or
    // whose hold ends before it starts, says nothing true and is refused.
    #[test]
    fn a_holder_beside_no_queue_for_its_resource_is_refused() {
        let held = |queued, (start_ns, end_ns)| {
            Span::new(
                Step::State,
                None,
                3,
                4,
                vec![
                    Release::Start,
                    Release::Queued {
                        resource: queued,
                        asked_ns: 1,
                        granted_ns: 2,
                        asked_runtime_thread: None,
                        granted_runtime_thread: None,
                    },
                    Release::HeldBy {
                        resource: Resource::WriteLock,
                        span: SpanId(0),
                        start_ns,
                        end_ns,
                    },
                ],
            )
        };
        assert!(held(Resource::WriteLock, (1, 2)).is_ok());
        assert!(held(Resource::Core, (1, 2)).is_err());
        assert!(held(Resource::WriteLock, (2, 1)).is_err());
    }

    // the drift check proves the tracked file matches its generator, not that the generator
    // covers the definition: every kind of line the schema allows is one a trace writes, each
    // written line validates against it, and every step is in it.
    #[test]
    fn the_schema_has_every_kind_of_line_and_every_step() {
        let schema = serde_json::to_value(line_schema()).unwrap();
        let kinds: std::collections::BTreeSet<String> = schema["oneOf"]
            .as_array()
            .expect("the schema is one of the line kinds")
            .iter()
            .map(|variant| {
                variant["properties"]["kind"]["const"]
                    .as_str()
                    .expect("each line kind names itself")
                    .to_owned()
            })
            .collect();
        let written: std::collections::BTreeSet<String> = one_of_each()
            .iter()
            .map(|line| {
                let value = serde_json::to_value(line).unwrap();
                value["kind"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(kinds, written);
        let rendered = serde_json::to_string(&schema).unwrap();
        for step in Step::ALL {
            let name = serde_json::to_string(step).unwrap();
            assert!(rendered.contains(&name), "the schema has no step {name}");
        }
        for resource in Resource::ALL {
            let name = serde_json::to_string(resource).unwrap();
            assert!(
                rendered.contains(&name),
                "the schema has no resource {name}"
            );
            assert_eq!(name, format!("\"{}\"", resource.as_str()));
        }
        // every kind of release the schema allows is one a written line carries.
        let released: std::collections::BTreeSet<String> = schema["$defs"]["Release"]["oneOf"]
            .as_array()
            .expect("a release is one of its kinds")
            .iter()
            .map(|variant| {
                variant["properties"]["kind"]["const"]
                    .as_str()
                    .expect("each release kind names itself")
                    .to_owned()
            })
            .collect();
        let carried: std::collections::BTreeSet<String> = one_of_each()
            .iter()
            .filter_map(|line| match line {
                Line::Span(span) => Some(span.released().to_vec()),
                _ => None,
            })
            .flatten()
            .map(|release| {
                serde_json::to_value(release).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        assert_eq!(released, carried);
        for step in Step::ALL {
            assert_eq!(
                serde_json::to_value(step).unwrap(),
                step.as_str(),
                "{step:?}"
            );
        }
        let sources: std::collections::BTreeSet<&str> = schema["$defs"]["WakeSource"]["enum"]
            .as_array()
            .expect("a wake's source is one of its names")
            .iter()
            .map(|name| name.as_str().expect("each source is a name"))
            .collect();
        for source in WakeSource::ALL {
            assert!(
                sources.contains(source.as_str()),
                "the schema has no wake source {source}"
            );
        }
        assert_eq!(sources.len(), WakeSource::ALL.len());
        let woken: std::collections::BTreeSet<&str> = schema["$defs"]["WokenBy"]["enum"]
            .as_array()
            .expect("what woke a park is one of its names")
            .iter()
            .map(|name| name.as_str().expect("each is a name"))
            .collect();
        let named: std::collections::BTreeSet<&str> =
            WokenBy::ALL.iter().map(|by| by.as_str()).collect();
        assert_eq!(woken, named);
    }

    // only an unpark says what woke the thread. a park or a gatherer's line saying it is refused,
    // and an unpark that doesn't is one a 12.0 trace wrote, which reads.
    #[test]
    fn only_an_unpark_line_says_what_woke_it() {
        let header = serde_json::to_string(&Line::Header(Header {
            schema_version: TraceVersion,
            started_at_unix_ms: 0,
            started_at_monotonic_ns: 0,
        }))
        .unwrap();
        for source in WakeSource::ALL {
            let said = format!(r#"{{"kind":"wake","source":"{source}","at_ns":1,"by":"driver"}}"#);
            let read = read(&format!("{header}\n{said}\n"));
            if source.unparks() {
                let lines = read.unwrap();
                assert!(
                    matches!(
                        lines[1],
                        Line::Wake(WakeLine {
                            by: Some(WokenBy::Driver),
                            ..
                        })
                    ),
                    "{lines:?}"
                );
            } else {
                assert!(
                    read.unwrap_err()
                        .to_string()
                        .contains("only an unpark says"),
                    "a {source} line said what woke it"
                );
            }
        }
        let older = header.replace(r#""minor":2"#, r#""minor":0"#);
        let lines = read(&format!(
            "{older}\n{}\n",
            r#"{"kind":"wake","source":"woke","at_ns":1}"#
        ))
        .unwrap();
        assert!(
            matches!(lines[1], Line::Wake(WakeLine { by: None, .. })),
            "{lines:?}"
        );
    }

    // a site comes only with an unpark a pool's job or a thread Shikumi named ended, and names a
    // file and a line. any other wake naming one is refused.
    #[test]
    fn only_a_wake_from_a_pool_s_job_names_where_it_started() {
        let header = serde_json::to_string(&Line::Header(Header {
            schema_version: TraceVersion,
            started_at_unix_ms: 0,
            started_at_monotonic_ns: 0,
        }))
        .unwrap();
        let wake = |source: &str, by: &str, site: &str| {
            read(&format!(
                r#"{header}
{{"kind":"wake","source":"{source}","at_ns":1,"by":{by},"site":{site}}}
"#
            ))
        };
        let site = r#"{"file":"crates/a/src/lib.rs","line":3}"#;
        for &by in WokenBy::ALL {
            let read = wake("woke", &format!(r#""{by}""#), site);
            if by.sited() {
                let lines = read.unwrap();
                let Line::Wake(line) = &lines[1] else {
                    panic!("{lines:?}");
                };
                assert_eq!(
                    line.site,
                    Some(WakeSite {
                        file: "crates/a/src/lib.rs".into(),
                        line: NonZeroU32::new(3).unwrap(),
                    })
                );
            } else {
                let error = read.unwrap_err().to_string();
                assert!(
                    error.contains("only a wake from a pool's job or a thread"),
                    "{by}: {error}"
                );
            }
        }
        assert!(wake("park", "null", site).is_err());
        assert!(wake("woke", "null", site).is_err());
        assert!(wake("woke", r#""pool""#, r#"{"file":" ","line":3}"#).is_err());
        assert!(wake("woke", r#""pool""#, r#"{"file":"a.rs","line":0}"#).is_err());
        assert!(wake("woke", r#""pool""#, "null").is_ok());
    }

    // a wake is the trace's only while the trace is open: one from after `finish`, as the runtime's
    // hooks fire while the command ends, isn't written anywhere.
    #[test]
    fn a_wake_after_the_trace_is_finished_is_left_out() {
        let trace = Trace::start();
        trace.wake(WakeSource::GathererArrival);
        let first = trace.finish().unwrap();
        trace.wake(WakeSource::GathererDone);
        let second = trace.finish().unwrap();
        assert_eq!(
            first
                .wakes
                .iter()
                .map(|wake| wake.source)
                .collect::<Vec<_>>(),
            vec![WakeSource::GathererArrival]
        );
        assert!(second.wakes.is_empty(), "{:?}", second.wakes);
    }

    // wake lines come before the build's line, which every reader takes as the trace's last, and
    // read back as written.
    #[test]
    fn wake_lines_come_before_the_build_line_and_read_back() {
        let trace = Trace::start();
        let ((), _) = trace.time(Step::Connect, &[Release::Start], || ());
        trace.wake(WakeSource::Park);
        trace.wake(WakeSource::Woke);
        trace.build(BuildLine::default());
        let mut bytes = Vec::new();
        trace.finish().unwrap().write(&mut bytes).unwrap();
        let lines = read(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert!(matches!(lines.last(), Some(Line::Build(_))), "{lines:?}");
        let wakes: Vec<WakeSource> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Wake(wake) => Some(wake.source),
                _ => None,
            })
            .collect();
        assert_eq!(wakes, vec![WakeSource::Park, WakeSource::Woke]);
    }

    // the tracked schema is generated from [`Line`]. this fails when it drifts, and
    // `shikumi-bench schema --write .` from the repository's root regenerates it.
    #[test]
    fn the_tracked_schema_matches_the_type() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SCHEMA_PATH);
        let tracked = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            tracked == shikumi_contract::render_json(&line_schema()),
            "{SCHEMA_PATH} is stale; run `shikumi-bench schema --write .` from the repository's root"
        );
    }

    #[test]
    fn a_finished_trace_reads_back_as_written() {
        let trace = Trace::starting_at(monotonic_ns());
        let ((), connected) = trace.time(Step::Connect, &[Release::Start], || ());
        let connected = connected.unwrap();
        let unit = UnitName::new("u0000").unwrap();
        let asked = monotonic_ns();
        let granted = monotonic_ns();
        trace.record(
            Step::Compile,
            Some(&unit),
            &[
                Release::After { span: connected },
                Release::Queued {
                    resource: Resource::BuildSlot,
                    asked_ns: asked,
                    granted_ns: granted,
                    asked_runtime_thread: None,
                    granted_runtime_thread: None,
                },
            ],
            monotonic_ns(),
            monotonic_ns(),
        );
        trace.unit(
            &unit,
            Outcome::Ran {
                run: Run::OwnedSandbox {
                    fused: false,
                    seeded: false,
                },
                provenance: Provenance::Asserted,
            },
        );
        let lines = |trace: Trace| {
            let finished = trace.finish().unwrap();
            let mut bytes = Vec::new();
            finished.write(&mut bytes).unwrap();
            (
                read(std::str::from_utf8(&bytes).unwrap()).unwrap(),
                finished,
            )
        };
        let (written, finished) = lines(trace);
        assert_eq!(written.len(), 4);
        assert_eq!(written[0], Line::Header(finished.header.clone()));
        assert_eq!(written[2], Line::Span(finished.spans[1].clone()));
        // a build's line comes after its units, whatever was recorded first.
        let trace = Trace::start();
        let line = BuildLine {
            source_bytes_sent: 5,
            ..BuildLine::default()
        };
        trace.build(line.clone());
        trace.unit(&unit, Outcome::Reused);
        // what the build recorded it added fills the line, each path once, in order.
        trace.added(["/nix/store/b".to_owned(), "/nix/store/a".to_owned()]);
        trace.added(["/nix/store/a".to_owned()]);
        let (written, _) = lines(trace);
        let line = BuildLine {
            added: vec!["/nix/store/a".to_owned(), "/nix/store/b".to_owned()],
            ..line
        };
        assert_eq!(written.last(), Some(&Line::Build(line)));
    }

    /// a header line at the trace crate's own version.
    fn header() -> String {
        format!(
            r#"{{"kind":"header","schema_version":{{"major":{},"minor":{}}},"started_at_unix_ms":1,"started_at_monotonic_ns":1}}"#,
            TraceVersion::MAJOR,
            TraceVersion::MINOR
        )
    }

    // only the unmounts part says what it took down, and in this version it always does: a reader
    // refuses any other part that says it and an unmounts part that doesn't, a reader of an older
    // trace refuses an unmounts part that does, and a trace whose unmounts part was recorded
    // without it doesn't finish.
    #[test]
    fn only_the_unmounts_part_says_what_it_took_down() {
        let header = header();
        let read_part = |part: &str| {
            read(&format!(
                r#"{header}
{{"kind":"unit","unit":"a","outcome":{{"kind":"reused"}},"parts":[{part}]}}"#
            ))
        };
        let measure = r#""unmounted":{"entries":2,"cpu_ns":1}"#;
        let unmounts = format!(r#"{{"part":"unmounts","start_ns":1,"end_ns":2,{measure}}}"#);
        assert!(read_part(&unmounts).is_ok());
        let on_binds = format!(r#"{{"part":"binds","start_ns":1,"end_ns":2,{measure}}}"#);
        let refused = read_part(&on_binds).unwrap_err().to_string();
        assert!(
            refused.contains("a binds part says what an unmounts part took down"),
            "{refused}"
        );
        let refused = read_part(r#"{"part":"unmounts","start_ns":1,"end_ns":2}"#)
            .unwrap_err()
            .to_string();
        assert!(
            refused.contains("an unmounts part doesn't say what it took down"),
            "{refused}"
        );
        let read_older = |part: &str| {
            read_with(
                &format!(
                    r#"{header}
{{"kind":"unit","unit":"a","outcome":{{"kind":"reused"}},"parts":[{part}]}}"#
                ),
                Unmounts::Unmeasured,
            )
        };
        assert!(read_older(r#"{"part":"unmounts","start_ns":1,"end_ns":2}"#).is_ok());
        let refused = read_older(&unmounts).unwrap_err().to_string();
        assert!(
            refused.contains("an unmounts part says what it took down, in a trace from before"),
            "{refused}"
        );
        let refused = read_older(&on_binds).unwrap_err().to_string();
        assert!(
            refused.contains("a binds part says what an unmounts part took down"),
            "{refused}"
        );
        let trace = Trace::start();
        let unit = UnitName::new("a").unwrap();
        trace.unit(&unit, Outcome::Reused);
        let now = monotonic_ns();
        trace.part(&unit, SetupPart::Unmounts, now, now);
        let refused = trace.finish().unwrap_err().to_string();
        assert!(
            refused.contains("an unmounts part doesn't say what it took down"),
            "{refused}"
        );
    }

    #[test]
    fn a_trace_that_breaks_a_rule_is_refused() {
        let header = header();
        let build = concat!(
            r#"{"kind":"build","source_bytes_sent":1,"output_bytes_sent":0,"#,
            r#""reused":null,"added":[],"handed":null,"copied":null,"installed":null,"held":[],"rooted":[],"memory":"used"}"#
        );
        let failed = r#"{"kind":"failed","added":[]}"#;
        let released = |start: u64, end: u64, released: &str| {
            format!(
                concat!(
                    r#"{{"kind":"span","step":"compile","unit":null,"#,
                    r#""start_ns":{},"end_ns":{},"released":[{}]}}"#
                ),
                start, end, released
            )
        };
        let span = |start: u64, end: u64| released(start, end, r#"{"kind":"start"}"#);
        let after = |by: u32| format!(r#"{{"kind":"after","span":{by}}}"#);
        let queued = |asked: u64, granted: u64| {
            format!(
                concat!(
                    r#"{{"kind":"queued","resource":"build-slot","#,
                    r#""asked_ns":{},"granted_ns":{}}}"#
                ),
                asked, granted
            )
        };
        let unit = r#"{"kind":"unit","unit":"a","outcome":{"kind":"reused"}}"#;
        let cases = [
            span(1, 2),
            format!("{header}\n{header}"),
            format!("{header}\n{}", span(5, 4)),
            format!("{header}\n{unit}\n{unit}"),
            r#"{"kind":"header","schema_version":1,"started_at_unix_ms":1}"#.to_owned(),
            r#"{"kind":"header","schema_version":{"major":4,"minor":9},"started_at_unix_ms":1}"#
                .to_owned(),
            format!("{header}\n{build}\n{build}"),
            // a build that both finished and failed.
            format!("{header}\n{build}\n{failed}"),
            format!("{header}\n{failed}\n{failed}"),
            format!(
                "{header}\n{}",
                r#"{"kind":"build","source_bytes_sent":1,"output_bytes_sent":0,"added":[]}"#
            ),
            // where a build's work was is said, null where it placed none, never left out.
            format!(
                "{header}\n{}",
                r#"{"kind":"build","source_bytes_sent":1,"output_bytes_sent":0,"reused":null,"added":[],"handed":null,"copied":null,"installed":null,"held":[],"rooted":[]}"#
            ),
            format!(
                "{header}\n{}",
                r#"{"kind":"span","step":"compile","unit":null,"start_ns":1,"end_ns":2}"#
            ),
            format!(
                "{header}\n{}",
                r#"{"kind":"unit","unit":"","outcome":{"kind":"reused"}}"#
            ),
            // a span that names no reason it started, or only a resource.
            format!("{header}\n{}", released(1, 2, "")),
            format!("{header}\n{}", released(1, 2, &queued(0, 1))),
            // a resource granted after the span started.
            format!(
                "{header}\n{}",
                released(1, 2, &format!(r#"{{"kind":"start"}},{}"#, queued(0, 3)))
            ),
            // released by a span not written before it, or one that hadn't ended.
            format!("{header}\n{}", released(3, 4, &after(0))),
            format!("{header}\n{}\n{}", span(1, 5), released(3, 6, &after(0))),
            String::new(),
        ];
        for case in cases {
            assert!(read(&case).is_err(), "accepted {case:?}");
        }
        let good = format!(
            "{header}\n{}\n{}\n{unit}\n{build}",
            span(1, 2),
            released(3, 4, &format!("{},{}", after(0), queued(2, 3)))
        );
        assert!(read(&good).is_ok(), "{:?}", read(&good));
        let failed = format!("{header}\n{}\n{unit}\n{failed}", span(1, 2));
        assert!(read(&failed).is_ok(), "{:?}", read(&failed));
    }

    // a large trace's spans are serialized in chunks side by side, and read back in the order
    // they were recorded, each released by the one before.
    #[test]
    fn a_trace_of_many_spans_is_written_in_its_order() {
        let trace = Trace::starting_at(0);
        let mut released = vec![Release::Start];
        for n in 0..5000u64 {
            let span = trace.record(Step::State, None, &released, n * 10 + 1, n * 10 + 5);
            released = vec![Release::After {
                span: span.unwrap(),
            }];
        }
        let finished = trace.finish().unwrap();
        let mut written = Vec::new();
        finished.write(&mut written).unwrap();
        let lines = read(std::str::from_utf8(&written).unwrap()).unwrap();
        let spans: Vec<&Span> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Span(span) => Some(span),
                _ => None,
            })
            .collect();
        assert_eq!(spans.len(), 5000);
        assert!(
            spans
                .iter()
                .zip(&finished.spans)
                .all(|(read, made)| *read == made)
        );
    }

    // a build that fails still says what it added, so whoever ran it can delete that, and says
    // it failed rather than giving a build line, whatever it recorded of one.
    #[test]
    fn a_failed_build_s_trace_ends_with_what_it_added() {
        let trace = Trace::start();
        trace.added(["/nix/store/b".to_owned(), "/nix/store/a".to_owned()]);
        trace.build(BuildLine {
            source_bytes_sent: 1,
            ..BuildLine::default()
        });
        trace.failed();
        let finished = trace.finish().unwrap();
        let mut written = Vec::new();
        finished.write(&mut written).unwrap();
        let lines = read(std::str::from_utf8(&written).unwrap()).unwrap();
        let failed = FailedLine {
            added: vec!["/nix/store/a".to_owned(), "/nix/store/b".to_owned()],
        };
        assert_eq!(lines.last(), Some(&Line::Failed(failed)));
        assert_eq!(
            finished.end.unwrap().added(),
            ["/nix/store/a", "/nix/store/b"]
        );
    }

    // a part-way release names a moment inside a span of the step and unit it names, at or
    // before its own start: one outside every such span, inside another unit's or another step's,
    // or after its own start is refused, and one inside its unit's span is read.
    #[test]
    fn a_part_way_release_has_to_fall_inside_its_units_step() {
        let header = header();
        let span = |step: &str, unit: &str, start: u64, end: u64, released: &str| {
            format!(
                concat!(
                    r#"{{"kind":"span","step":"{}","unit":"{}","start_ns":{},"end_ns":{},"#,
                    r#""released":[{}]}}"#
                ),
                step, unit, start, end, released
            )
        };
        let compiles = format!(
            "{}\n{}",
            span("compile", "a", 10, 20, r#"{"kind":"start"}"#),
            span("compile", "b", 30, 40, r#"{"kind":"start"}"#)
        );
        let partway = |step: &str, unit: &str, at: u64, start: u64| {
            let release =
                format!(r#"{{"kind":"partway","step":"{step}","unit":"{unit}","at_ns":{at}}}"#);
            format!(
                "{header}\n{compiles}\n{}",
                span("output-add", "c", start, start + 1, &release)
            )
        };
        for case in [
            partway("compile", "a", 25, 50),
            partway("compile", "b", 15, 50),
            partway("link", "a", 15, 50),
            partway("compile", "a", 15, 12),
        ] {
            assert!(read(&case).is_err(), "accepted {case:?}");
        }
        let good = partway("compile", "a", 15, 50);
        assert!(read(&good).is_ok(), "{:?}", read(&good));
    }

    #[test]
    fn a_recorded_span_with_no_reason_fails_the_trace_where_its_recorded() {
        let trace = Trace::start();
        trace.record(Step::Compile, None, &[], monotonic_ns(), monotonic_ns());
        assert!(matches!(trace.finish(), Err(TraceError::Span(_))));
        let trace = Trace::start();
        trace.record(
            Step::Compile,
            None,
            &[Release::After { span: SpanId(3) }],
            monotonic_ns(),
            monotonic_ns(),
        );
        assert!(matches!(trace.finish(), Err(TraceError::Span(_))));
    }

    // an owned run says whether it was seeded, which no 2.x reader required, so a trace any 2.x
    // version wrote is refused by its version rather than read with a seeded run filled in. a 3.0
    // reader knows no build line, so a 3.0 trace is refused by its version too, rather than
    // read as a build that sent and reused nothing. a 3.x span says nothing of what released it,
    // so a 3.1 trace is refused rather than read as a build with no waits to check.
    #[test]
    fn a_trace_an_earlier_version_wrote_is_refused() {
        let unit = |run: &str| {
            format!(
                r#"{{"kind":"unit","unit":"a","outcome":{{"kind":"ran","run":{run},"provenance":"asserted"}}}}"#
            )
        };
        let trace = |major: u32, minor: u32, step: &str, run: &str| {
            format!(
                "{{\"kind\":\"header\",\
                 \"schema_version\":{{\"major\":{major},\"minor\":{minor}}},\
                 \"started_at_unix_ms\":1}}\n\
                 {{\"kind\":\"span\",\"step\":\"{step}\",\"unit\":null,\"start_ns\":1,\"end_ns\":2}}\n{}",
                unit(run)
            )
        };
        for (version, document) in [
            (
                "2.0",
                trace(
                    2,
                    0,
                    "connect",
                    r#"{"executor":"owned-sandbox","fused":false}"#,
                ),
            ),
            (
                "2.1",
                trace(
                    2,
                    1,
                    "client-configuration",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
            (
                "3.0",
                trace(
                    3,
                    0,
                    "client-configuration",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
            (
                "3.1",
                trace(
                    3,
                    1,
                    "client-configuration",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
            (
                "4.1",
                trace(
                    4,
                    1,
                    "compile",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
            // a 4.x unit says nothing of its setup's parts, so a 4.3 trace is refused rather than
            // read as units whose setup had none.
            (
                "4.3",
                trace(
                    4,
                    3,
                    "compile",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
            // a 5.x build says nothing of where its work was, so a 5.0 trace is refused rather
            // than read as a build that placed none.
            (
                "5.0",
                trace(
                    5,
                    0,
                    "compile",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
        ] {
            let error = read(&document).expect_err(version).to_string();
            assert!(
                error.contains(&format!("version {version} is not")),
                "{version}: {error}"
            );
        }
    }

    // a step's record never copies the spans its thread recorded before it, which would fault in
    // fresh pages inside the poll that records it: the first span stays where it was put past
    // thousands more, and the finished trace keeps every span, in order, under the id its record
    // gave it.
    #[test]
    fn recording_a_span_moves_none_recorded_before_it() {
        let trace = Trace::start();
        let ids: Vec<Option<SpanId>> = (0..3000u64)
            .map(|at| {
                let first = trace.spans.first_here();
                let id = trace.record(
                    Step::State,
                    None,
                    &[Release::Start],
                    trace.start_ns + at,
                    trace.start_ns + at,
                );
                if let Some(first) = first {
                    let now = trace.spans.first_here();
                    assert_eq!(now, Some(first), "recording span {at} moved the first");
                }
                id
            })
            .collect();
        let finished = trace.finish().unwrap();
        assert_eq!(
            ids,
            (0..3000).map(|id| Some(SpanId(id))).collect::<Vec<_>>()
        );
        assert!(
            finished
                .spans
                .iter()
                .enumerate()
                .all(|(at, span)| span.start_ns() == at as u64),
            "the finished trace lost or reordered its spans"
        );
    }

    // a step started on a thread that isn't one of the build's runtime workers, such as a pool's,
    // names that thread, so a reader can read the step's lateness on it.
    #[test]
    fn a_step_started_off_the_workers_names_the_thread_that_started_it() {
        let trace = Trace::start();
        let thread = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let late = trace.start_ns + 2 * SCHEDULING_BOUND_NS;
                    while monotonic_ns() < late {
                        std::hint::spin_loop();
                    }
                    let start = trace.now();
                    trace.record(Step::State, None, &[Release::Start], start, trace.now());
                    crate::sched::read().and_then(|counters| counters.thread)
                })
                .join()
                .unwrap()
        });
        let finished = trace.finish().unwrap();
        let late = past_bound(&finished.spans, &[]);
        assert!(thread.is_some(), "this kernel gives no thread counters");
        assert!(
            matches!(&late[..], [late] if late.worker == thread),
            "{late:?}, started on {thread:?}"
        );
    }

    // a span says its worker's counters at its start and end, which never fall. one that
    // says nothing of them reads with none, as does one whose writer read its start or end
    // elsewhere and wrote null.
    #[test]
    fn a_span_s_runtime_thread_counters_are_optional_and_never_fall() {
        let header = header();
        let span = |counters: &str| {
            read(&format!(
                r#"{header}
{{"kind":"span","step":"state","unit":null,"start_ns":1,"end_ns":2,"released":[{{"kind":"start"}}]{counters}}}"#
            ))
        };
        let counters = |of: &Result<Vec<Line>, ContractError>| match &of.as_ref().unwrap()[1] {
            Line::Span(span) => span.runtime_thread(),
            line => panic!("{line:?} isn't the planted span"),
        };
        let read_counters = span(
            r#","runtime_thread":{"start":{"on_cpu_ns":1,"run_delay_ns":2},"end":{"on_cpu_ns":3,"run_delay_ns":5}}"#,
        );
        let scheduling = counters(&read_counters).expect("the span's counters");
        assert_eq!(
            (
                scheduling.start().run_delay_ns,
                scheduling.end().run_delay_ns
            ),
            (2, 5)
        );
        assert_eq!(counters(&span(r#","runtime_thread":null"#)), None);
        let older = header.clone();
        let old = read(&format!(
            r#"{older}
{{"kind":"span","step":"state","unit":null,"start_ns":1,"end_ns":2,"released":[{{"kind":"start"}}]}}"#
        ));
        assert_eq!(counters(&old), None);
        let refused = span(
            r#","runtime_thread":{"start":{"on_cpu_ns":1,"run_delay_ns":5},"end":{"on_cpu_ns":3,"run_delay_ns":2}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(refused.contains("which one thread's never do"), "{refused}");
    }

    // a span's details read back only on the steps that carry them: a hash's spread on a keep's
    // hash, the WAL's pages on a commit or a checkpoint, the pages copied on the owner's
    // checkpoint. the same detail on a step that never carries it is refused.
    #[test]
    fn a_span_s_details_are_read_only_on_the_steps_that_carry_them() {
        let header = header();
        let span = |step: &str, detail: &str| {
            read(&format!(
                r#"{header}
{{"kind":"span","step":"{step}","unit":null,"start_ns":1,"end_ns":2,"released":[{{"kind":"start"}}],{detail}}}"#
            ))
        };
        let spread = r#""spread":{"items":1,"bytes":1,"reading_ns":1,"computing_ns":1,"on_cpu_ns":null,"run_delay_ns":null}"#;
        for (carried, detail) in [
            ("keep-hash", spread),
            ("keep-commit", r#""wal_pages":3"#),
            ("checkpoint", r#""wal_pages":3"#),
            ("checkpoint", r#""copied_pages":3"#),
        ] {
            assert!(span(carried, detail).is_ok(), "{carried} refused {detail}");
            let refused = span("state", detail);
            assert!(refused.is_err(), "a state span read {detail}");
        }
    }

    // a run stopped before its exit was read is recorded as stopped and reads back so.
    #[test]
    fn a_stopped_run_s_span_says_so() {
        let trace = Trace::start();
        let start = monotonic_ns();
        trace.record_stopped(Step::Compile, None, &[Release::Start], start, start + 1);
        trace.record(Step::Compile, None, &[Release::Start], start, start + 1);
        let mut bytes = Vec::new();
        trace.finish().unwrap().write(&mut bytes).unwrap();
        let stopped: Vec<bool> = read(std::str::from_utf8(&bytes).unwrap())
            .unwrap()
            .iter()
            .filter_map(|line| match line {
                Line::Span(span) => Some(span.stopped()),
                _ => None,
            })
            .collect();
        assert_eq!(stopped, [true, false]);
    }

    // a queue says its worker's counters at its ask and its grant. one that says nothing
    // of them reads with none, as does one whose writer asked or was granted elsewhere and wrote
    // null.
    #[test]
    fn a_queue_s_runtime_thread_counters_are_optional() {
        let header = header();
        let queued = |counters: &str| {
            format!(
                r#"{{"kind":"span","step":"build","unit":null,"start_ns":5,"end_ns":6,"released":[{{"kind":"start"}},{{"kind":"queued","resource":"build-slot","asked_ns":1,"granted_ns":2{counters}}}]}}"#
            )
        };
        let readings =
            |header: &str, counters: &str| match &read(&format!("{header}\n{}", queued(counters)))
                .unwrap()[1]
            {
                Line::Span(span) => match span.released()[1] {
                    Release::Queued {
                        asked_runtime_thread,
                        granted_runtime_thread,
                        ..
                    } => (asked_runtime_thread, granted_runtime_thread),
                    ref release => panic!("{release:?} isn't the planted queue"),
                },
                line => panic!("{line:?} isn't the planted span"),
            };
        assert_eq!(
            readings(
                &header,
                r#","asked_runtime_thread":{"on_cpu_ns":1,"run_delay_ns":2},"granted_runtime_thread":null"#
            ),
            (
                Some(Schedstat {
                    on_cpu_ns: 1,
                    run_delay_ns: 2,
                    thread: None
                }),
                None
            )
        );
        let older = header.clone();
        assert_eq!(readings(&older, ""), (None, None));
    }

    // a step timed on the build's runtime thread carries that thread's counters, from a moment
    // read on it to the next, whether it's recorded on a chain or on its own. one timed on the
    // runtime's blocking pool, or between bare clock readings, carries none, as does a grant read
    // on the pool beside an ask read on the runtime thread.
    #[test]
    fn a_step_timed_on_the_runtime_thread_carries_its_counters_and_no_other_does() {
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all();
        let runtime = watch_wakes(&mut builder).build().unwrap();
        let trace = Arc::new(Trace::start());
        runtime.block_on(async {
            let _waking = trace.waking();
            let mut chain = Chain::start();
            trace
                .time_step(&mut chain, Step::State, None, async {
                    let spun = std::time::Instant::now();
                    while spun.elapsed() < std::time::Duration::from_millis(2) {
                        std::hint::spin_loop();
                    }
                })
                .await;
            let start = trace.now();
            trace.step(&mut chain, Step::Results, None, start, trace.now());
            let start = trace.now();
            trace.record(Step::Planning, None, &[Release::Start], start, trace.now());
            let asked = trace.now();
            let pool = Arc::clone(&trace);
            let granted = shikumi_parallel::blocking(move || pool.now()).await;
            chain.queued(Resource::Core, asked, granted);
            trace.step(
                &mut chain,
                Step::Results,
                None,
                monotonic_ns(),
                monotonic_ns(),
            );
            let elsewhere = Arc::clone(&trace);
            shikumi_parallel::blocking(move || {
                elsewhere.time(Step::Connect, &[Release::Start], || ());
            })
            .await;
        });
        drop(runtime);
        let spans = trace.finish().unwrap().spans;
        let counted: Vec<(Step, bool)> = spans
            .iter()
            .map(|span| (span.step(), span.runtime_thread().is_some()))
            .collect();
        assert_eq!(
            counted,
            [
                (Step::State, true),
                (Step::Results, true),
                (Step::Planning, true),
                (Step::Results, false),
                (Step::Connect, false)
            ]
        );
        // the ask was made on the runtime thread, the grant on the blocking pool.
        let readings = spans[3]
            .released()
            .iter()
            .find_map(|release| match *release {
                Release::Queued {
                    asked_runtime_thread,
                    granted_runtime_thread,
                    ..
                } => Some((
                    asked_runtime_thread.is_some(),
                    granted_runtime_thread.is_some(),
                )),
                _ => None,
            });
        assert_eq!(readings, Some((true, false)));
        let spun = spans[0].runtime_thread().unwrap();
        assert!(spun.end().on_cpu_ns > spun.start().on_cpu_ns);
    }

    #[test]
    fn a_step_recorded_before_the_trace_started_is_refused() {
        let trace = Trace::starting_at(1_000);
        trace.record(Step::Readdress, None, &[Release::Start], 900, 1_100);
        assert_eq!(
            trace.finish(),
            Err(TraceError::BeforeStart(Step::Readdress))
        );
    }

    // a record that lands while the trace finishes is the build's in every log or in none: once a
    // unit's outcome is refused, a span recorded after it is refused too, rather than kept by a
    // log the finish hasn't reached yet. the finish is held at the waits log, after it took the
    // entries and before it took the spans.
    #[test]
    fn the_trace_s_logs_close_together() {
        let trace = Arc::new(Trace::start());
        let unit = UnitName::new("late").unwrap();
        let finishing = Arc::clone(&trace);
        let finisher = trace.waits.log.holding_parts(
            |_| true,
            || {
                let finisher = std::thread::spawn(move || finishing.finish());
                while !trace.entries.is_closed() {
                    std::thread::yield_now();
                }
                trace.unit(&unit, Outcome::Reused);
                let now = monotonic_ns();
                trace.record(Step::Compile, Some(&unit), &[Release::Start], now, now);
                finisher
            },
        );
        let finished = finisher.join().unwrap().unwrap();
        assert_eq!(
            (finished.units.len(), finished.spans.len()),
            (0, 0),
            "the unit's outcome was refused and its span recorded after it was kept: {:?}",
            finished.spans
        );
    }

    /// records one entry of every kind on `trace`, and a span, a wake and a wait, so every log a
    /// worker's poll writes to gets an item. the wake is pushed as its hook pushes it, since
    /// [`Trace::wake`] reads the thread's counters, which nothing here should rest on.
    fn record_one_of_each(trace: &Trace) {
        let unit = UnitName::new("u0000").unwrap();
        let at = trace.start_ns + 1;
        trace.unit(&unit, Outcome::Reused);
        trace.units([(unit.clone(), Outcome::Reused)]);
        trace.tool(&unit, at, at);
        trace.part(&unit, SetupPart::Closure, at, at);
        let unmounted = Unmounted {
            entries: 1,
            cpu_ns: 1,
        };
        trace.unmounts(&unit, at, at, unmounted);
        trace.hold(&unit, Resource::Admission, at, at);
        trace.ran_out(&unit, RanOut::NoSpace);
        trace.again(&unit, Again::Placed);
        trace.irreproducible(&unit, Irreproducible::Rebuilt);
        trace.height(&unit, 1);
        trace.started(&unit, (None, 0), [at; 4], None, at);
        trace.lookup(&unit, (None, None), LookupFound::Action, [None, None]);
        trace.committed(at, (at, at));
        trace.added(["/nix/store/00000000000000000000000000000000-a".to_owned()]);
        trace.held(["/nix/store/00000000000000000000000000000000-a".to_owned()]);
        trace.rooted(["/nix/store/00000000000000000000000000000000-a".to_owned()]);
        trace.build(BuildLine::default());
        trace.threads(Threads {
            started: 1,
            live_at_start: 1,
            live_at_end: 1,
        });
        trace.blocking_pool(BlockingPool {
            threads_at_start: 1,
            threads_at_end: 1,
        });
        trace.failed();
        trace.record(Step::State, None, &[Release::Start], at, at);
        // a span from before the trace's start is an entry too.
        trace.record(Step::Readdress, None, &[Release::Start], at - 2, at);
        let _ = trace.wakes.push(WakeLine {
            source: WakeSource::Woke,
            at_ns: 1,
            by: None,
            site: None,
            counters: None,
        });
        trace
            .waits()
            .record(WaitKind::Sleep, None, None, None, (at, at, at));
    }

    /// which kind `entry` is, from 0 to [`ENTRY_KINDS`]: a kind added to [`Entry`] fails to build
    /// here until [`record_one_of_each`]'s test counts it.
    fn entry_kind(entry: &Entry) -> usize {
        match entry {
            Entry::Unit(..) => 0,
            Entry::Units(..) => 1,
            Entry::Tool(..) => 2,
            Entry::Part(..) => 3,
            Entry::Hold(..) => 4,
            Entry::RanOut(..) => 5,
            Entry::Irreproducible(..) => 6,
            Entry::Height(..) => 7,
            Entry::Started(..) => 8,
            Entry::Lookup(..) => 9,
            Entry::Committed(..) => 10,
            Entry::Added(..) => 11,
            Entry::Held(..) => 12,
            Entry::Rooted(..) => 13,
            Entry::Build(..) => 14,
            Entry::Threads(..) => 15,
            Entry::BlockingPool(..) => 16,
            Entry::Failed => 17,
            Entry::BeforeStart(..) => 18,
            Entry::Again(..) => 19,
        }
    }

    const ENTRY_KINDS: usize = 20;

    // the records the appends below make are every kind the trace has: an entry of each kind, and
    // a span, a wake and a wait.
    #[test]
    fn one_of_each_record_reaches_every_log_with_every_kind() {
        let trace = Trace::starting_at(1_000);
        record_one_of_each(&trace);
        let mut seen = [false; ENTRY_KINDS];
        for entry in trace.entries.take() {
            seen[entry_kind(&entry)] = true;
        }
        assert_eq!(seen, [true; ENTRY_KINDS], "an entry kind went unrecorded");
        assert_eq!(
            (
                trace.spans.take().len(),
                trace.wakes.take().len(),
                trace.waits.log.take().len()
            ),
            (1, 1, 1)
        );
    }

    /// what the appending thread tells the check, in the order it happens.
    enum Told {
        /// its first appends are done.
        Ready,
        /// an append is about to wait on a lock another thread holds.
        Waiting,
        /// every append returned.
        Returned,
    }

    /// whether every append `append` makes, on a thread of its own, returns while `hold` holds
    /// what it holds, before the hold is let go. the thread appends once before the hold, since a
    /// thread's first append to a log takes the list of parts, which another's first can hold.
    /// an append that would wait calls the function it's given first, and the first thing the
    /// thread tells the check under the hold decides: no clock, no counter of the kernel's.
    fn appends_return_while_held(
        hold: impl FnOnce(&mut dyn FnMut()),
        append: impl Fn(&dyn Fn()) + Sync,
    ) -> bool {
        let (go, going) = std::sync::mpsc::channel::<()>();
        let (tell, told) = std::sync::mpsc::channel();
        let append = &append;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                append(&|| {});
                tell.send(Told::Ready).unwrap();
                going.recv().unwrap();
                append(&|| tell.send(Told::Waiting).unwrap());
                tell.send(Told::Returned).unwrap();
            });
            assert!(matches!(told.recv().unwrap(), Told::Ready));
            let mut first = None;
            hold(&mut || {
                go.send(()).unwrap();
                first = Some(told.recv().unwrap());
            });
            matches!(first, Some(Told::Returned))
        })
    }

    // a thread recording into the trace while another thread's part of every log is held, as a
    // recorder off its CPU mid-record holds it, returns from every record: the logs' parts are
    // never a lock a worker's poll waits on. it covers the parts alone. the three shared locks a
    // record does take are outside it, each bounded where it lives: a thread's first item on a
    // log (`Parted::add_part`), a nested watched future's first poll (`Waits::nested`), and a
    // lock file's take and release (`Waits::locks`).
    #[test]
    fn every_record_returns_while_another_thread_s_part_of_every_log_is_held() {
        let trace = Trace::starting_at(1_000);
        // this thread's parts come first in every log, so they're the ones the hold takes.
        record_one_of_each(&trace);
        let first = |at: usize| at == 0;
        let returned = appends_return_while_held(
            |run| {
                trace.entries.holding_parts(first, || {
                    trace.spans.holding_parts(first, || {
                        trace.wakes.holding_parts(first, || {
                            trace.waits.log.holding_parts(first, run);
                        });
                    });
                });
            },
            |_| record_one_of_each(&trace),
        );
        assert!(returned, "a record waited on another thread's part");
    }

    // the check's red: a log with one lock around every append, which a holder off its CPU would
    // hold every appending thread on, fails it.
    #[test]
    fn a_log_with_one_lock_around_its_appends_fails_the_check() {
        let log = std::sync::Mutex::new(Vec::new());
        let append = |waiting: &dyn Fn()| {
            let mut items = match log.try_lock() {
                Ok(items) => items,
                Err(std::sync::TryLockError::WouldBlock) => {
                    waiting();
                    log.lock().unwrap()
                }
                Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            };
            items.push(0u64);
        };
        let returned = appends_return_while_held(
            |run| {
                let _held = log.lock().unwrap();
                run();
            },
            append,
        );
        assert!(!returned, "the check passed a log every append waits on");
    }

    // a build that handed nothing over says null. an empty list is refused, as is an unsorted one.
    #[test]
    fn pending_paths_are_null_or_some_in_order() {
        assert_eq!(Handed::of(Vec::new()), None);
        let refused = |text: &str| serde_json::from_str::<Handed>(text).is_err();
        assert!(refused("[]"));
        assert!(refused(r#"["/nix/store/b", "/nix/store/a"]"#));
        let read: Handed = serde_json::from_str(r#"["/nix/store/a", "/nix/store/b"]"#).unwrap();
        assert_eq!(read.paths(), ["/nix/store/a", "/nix/store/b"]);
    }

    // a keyed-stage span carries its stage's work by kind through a written trace and back, and
    // a reader refuses that work on a span of any other step.
    #[test]
    fn a_keyed_stage_span_alone_says_its_stage_s_work() {
        let staging = Staging {
            files: 3,
            threads: 2,
            directory_calls: 2,
            directories_ns: 10,
            reading_ns: 20,
            creating_ns: 25,
            writing_ns: 30,
            hashing_ns: 40,
            mode_ns: 5,
            other_ns: 15,
            idle_ns: 80,
        };
        let trace = Trace::start();
        let mut chain = Chain::start();
        let start = trace.now();
        let end = trace.now();
        trace.step_detailed(
            &mut chain,
            (Step::KeyedStage, None),
            (start, end),
            SpanDetail {
                staging: Some(staging),
                ..SpanDetail::default()
            },
        );
        let mut written = Vec::new();
        trace.finish().unwrap().write(&mut written).unwrap();
        let text = String::from_utf8(written).unwrap();
        let spans: Vec<Option<Staging>> = read(&text)
            .unwrap()
            .into_iter()
            .filter_map(|line| match line {
                Line::Span(span) => Some(span.staging()),
                _ => None,
            })
            .collect();
        assert_eq!(spans, [Some(staging)]);
        let elsewhere = text.replace("\"keyed-stage\"", "\"keyed-place\"");
        let refused = read(&elsewhere).unwrap_err().to_string();
        assert!(refused.contains("only a keyed-stage span"), "{refused}");
    }
}
