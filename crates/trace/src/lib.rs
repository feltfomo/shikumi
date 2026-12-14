//! the build trace, whose lines, their times and their readers
//! docs/architecture/contracts.md describes.
//!
//! [`Line`] is the contract's one definition: the schema is generated from it, and a trace is
//! read back, and checked, through it.

mod handoff;
mod idle;
mod release;
mod sched;
mod stage;
mod step;
mod timeline;
mod wake;

use std::borrow::Cow;
use std::fmt;
use std::io;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, Text, contract_version};

pub use handoff::{Handoff, Written, handoffs};
pub use idle::{Idle, Waiting, idle};
pub use release::{
    Activity, Chain, Counted, Critical, Late, Lateness, Leg, Release, Resource,
    SCHEDULING_BOUND_NS, SpanId, Tail, Unread, Wait, critical, is_late, late, past_bound, path,
    ready_ns,
};
pub use sched::{Moment, Schedstat, Scheduling};
pub use shikumi_contract::Provenance;
pub use stage::{Stage, quiet_ns, stage};
pub use step::Step;
pub use timeline::{Cause, Placed, Timed, place, timeline};
pub use wake::{BUSY, Waking, Watched, watch_wakes, watch_wakes_then};

contract_version!(
    /// the trace contract's version.
    TraceVersion,
    13,
    9,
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

/// which executor ran a unit. a backend never sees this; the trace does, so a profile can tell
/// the two apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Executor {
    /// Shikumi ran the unit's program in its own sandbox and added the output by content.
    OwnedSandbox,
    /// the daemon built the unit's derivation in its sandbox.
    Derivation,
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
    /// a moment the build's runtime thread parked or came back, and what woke it, or its gatherer
    /// took an input, in the order they happened, before the build or failed line.
    Wake(WakeLine),
    /// a wait for a lock file's lock that another holder had, as a trace before 13.8 wrote it; a
    /// trace now writes it as a [`Line::Wait`] of [`WaitKind::Lock`], and reading one gives that.
    LockWait(LockWaitLine),
    /// a stretch something on Shikumi's side waited, with what it waited on and where, in the
    /// order the waits ended, before the wake lines.
    Wait(WaitLine),
    /// a session's snapshot written into Shikumi's cache, in the order they were written, after
    /// the wait lines.
    Publish(PublishLine),
    /// a batch of written snapshots named in the cache and recorded, in the order they landed,
    /// after the publish lines.
    Landing(LandingLine),
}

shikumi_contract::closed_set! {
    /// what a run's warm directory was seeded from.
    Seed {
        Own = "own": "the worktree's own latest session for the key, worked in where it's kept",
        OwnCopy = "own-copy": "a copy of the worktree's own session, for a run that leaves none to keep in its place",
        Snapshot = "snapshot": "the snapshot the state database records for the key",
        Empty = "empty": "nothing: a first build, a new key, or a seed that didn't check out",
    }
}

shikumi_contract::closed_set! {
    /// who wrote a snapshot into Shikumi's cache.
    Publisher {
        Build = "build": "the build whose run left the session, as the run finished",
        Owner = "owner": "the worktree's ingest owner, after the build that handed it the session",
    }
}

/// a session's snapshot written into Shikumi's cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct PublishLine {
    /// the unit whose run left the session.
    pub unit: Text,
    /// what that run was seeded from.
    pub seed: Seed,
    pub by: Publisher,
    /// the snapshot's NAR bytes, written to a file of its own whether or not the cache held it.
    pub bytes: u64,
    /// writing and hashing the NAR into that file, up to its last write.
    pub write: Interval,
    /// syncing the file to its disk.
    pub sync: Interval,
}

/// a batch of written snapshots landed in Shikumi's cache: named for their hashes, the names
/// synced once, then recorded in the state database in one transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct LandingLine {
    pub by: Publisher,
    pub snapshots: u32,
    /// syncing the cache's names; null where the cache held every one already, so none was
    /// named.
    #[serde(deserialize_with = "Option::deserialize")]
    pub names_sync: Option<Interval>,
    /// the state database's transaction that recorded them.
    pub commit: Interval,
}

impl Line {
    /// the wait the line says, as a trace now writes it: a wait line as it is, and a lock wait
    /// line written before 13.8 as the lock wait it was.
    pub fn wait(&self) -> Option<WaitLine> {
        match self {
            Self::Wait(wait) => Some(wait.clone()),
            Self::LockWait(wait) => Some(WaitLine::from(wait.clone())),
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
        Busy = "busy": "a poll of one of the build's tasks that held the runtime thread past the busy bound",
    }
}

/// a wait line: what was waited on and where, and when it was asked, begun and ended, each no
/// earlier than the one before, as reading one checks. only a job's begins after its ask, when a
/// pool thread takes it up; every other wait begins as it's asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawWaitLine", into = "RawWaitLine")]
pub struct WaitLine {
    kind: WaitKind,
    site: Option<WakeSite>,
    what: Option<Text>,
    task: Option<u64>,
    asked_ns: u64,
    began_ns: u64,
    ended_ns: u64,
}

impl WaitLine {
    pub fn new(
        kind: WaitKind,
        site: Option<WakeSite>,
        what: Option<Text>,
        (asked_ns, began_ns, ended_ns): (u64, u64, u64),
    ) -> Result<Self, ContractError> {
        Self::try_from(RawWaitLine {
            on: kind,
            site,
            what,
            task: None,
            asked_ns,
            began_ns,
            ended_ns,
        })
    }

    /// the line, made for the watched task numbered `task`.
    pub fn with_task(self, task: Option<u64>) -> Self {
        Self { task, ..self }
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
        self.what.as_ref()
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

impl From<LockWaitLine> for WaitLine {
    fn from(line: LockWaitLine) -> Self {
        Self {
            kind: WaitKind::Lock,
            site: None,
            what: Some(line.path),
            task: None,
            asked_ns: line.asked_ns,
            began_ns: line.asked_ns,
            ended_ns: line.held_ns,
        }
    }
}

/// a wait line as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawWaitLine {
    /// what was waited on; named apart from the line's own `kind`, which is `wait`.
    on: WaitKind,
    /// the code the wait came from; null where nothing named it.
    #[serde(deserialize_with = "Option::deserialize")]
    site: Option<WakeSite>,
    /// what was waited on, a lock file or a statement; null for a wait with no such name.
    #[serde(deserialize_with = "Option::deserialize")]
    what: Option<Text>,
    /// the watched task the wait was made for, by the number the trace gave it; null where no
    /// watched task ran it.
    #[serde(default)]
    task: Option<u64>,
    /// when it was asked, in nanoseconds after the trace started.
    asked_ns: u64,
    /// when it began, a job's take by a pool thread or every other wait's ask, as asked_ns is.
    began_ns: u64,
    /// when it ended, as asked_ns is.
    ended_ns: u64,
}

impl TryFrom<RawWaitLine> for WaitLine {
    type Error = ContractError;

    fn try_from(raw: RawWaitLine) -> Result<Self, Self::Error> {
        if !(raw.asked_ns <= raw.began_ns && raw.began_ns <= raw.ended_ns) {
            return Err(ContractError::new(format!(
                "a {} wait was asked at {} ns, began at {} ns and ended at {} ns, out of order",
                raw.on, raw.asked_ns, raw.began_ns, raw.ended_ns
            )));
        }
        if raw.on != WaitKind::Job && raw.began_ns != raw.asked_ns {
            return Err(ContractError::new(format!(
                "a {} wait began at {} ns, after its ask at {} ns, which only a job's does",
                raw.on, raw.began_ns, raw.asked_ns
            )));
        }
        Ok(Self {
            kind: raw.on,
            site: raw.site,
            what: raw.what,
            task: raw.task,
            asked_ns: raw.asked_ns,
            began_ns: raw.began_ns,
            ended_ns: raw.ended_ns,
        })
    }
}

impl From<WaitLine> for RawWaitLine {
    fn from(line: WaitLine) -> Self {
        Self {
            on: line.kind,
            site: line.site,
            what: line.what,
            task: line.task,
            asked_ns: line.asked_ns,
            began_ns: line.began_ns,
            ended_ns: line.ended_ns,
        }
    }
}

shikumi_contract::closed_set! {
    /// what a wake line marks: the build's runtime thread parking and coming back, which its
    /// runtime's park and unpark hooks record, and which of the gatherer's inputs it took, which
    /// the gatherer records as it takes one.
    WakeSource {
        Park = "park": "the runtime thread is about to park, with no task it can run",
        Woke = "woke": "the runtime thread came back from a park in which it blocked: the kernel counted a voluntary switch of the thread while it was parked",
        Ready = "ready": "the runtime thread came back from a park without blocking: the runtime had work pending, or its driver had events ready at once",
        Unmeasured = "unmeasured": "the runtime thread came back from a park, on a platform whose kernel doesn't say whether it blocked",
        GathererArrival = "gatherer-arrival": "the gatherer took owned outputs the units sent",
        GathererDone = "gatherer-done": "the gatherer took the units' end: every unit is done, so what it held for after the compilers goes to the cache",
        GathererNeed = "gatherer-need": "the gatherer took a derivation build's ask for the outputs it reads, which it publishes",
        GathererStop = "gatherer-stop": "the gatherer took the build's stop",
    }
}

impl WakeSource {
    /// whether the line marks the runtime thread coming back from a park, which alone says what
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
    /// what ended a park of the build's runtime thread: where a watched task's wake was fired,
    /// marked as it's fired, or, with none, what the unpark hook finds of the rest.
    WokenBy {
        Thread = "thread": "a watched task was woken from a thread outside the runtime and the data-parallel pool, such as one of Shikumi's own, which names where it was started if Shikumi named it",
        Blocking = "blocking": "a watched task was woken from the runtime's blocking pool: a job given to it finished, or fired a wake as it ran",
        Pool = "pool": "a watched task was woken from the data-parallel pool: a batch handed to it finished, or fired a wake as it ran",
        Driver = "driver": "a watched task was woken by the runtime's driver, on the runtime thread while it was parked: an I/O resource turned ready, a signal arrived or a timer fired, which the runtime doesn't say",
        Unwatched = "unwatched": "no watched task was woken, and a task no wrapper watches waited in the runtime's queue for wakes from other threads",
        Unseen = "unseen": "no watched task was woken, and no task waited in the runtime's queue for wakes from other threads: an unwatched task's driver wake, the driver's own wake as a timer or an I/O resource is registered, or a wake whose task had run before the park",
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

/// where the job whose wake ended a park was started: the call that handed it to its pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WakeSite {
    /// the source file as the compiler was given it, from the workspace's root for Shikumi's own
    /// crates.
    pub file: Cow<'static, str>,
    pub line: NonZeroU32,
}

/// a wake line. only an unpark says what woke the thread, and only one woken by a pool's job
/// where that job was started, which reading one checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawWakeLine", into = "RawWakeLine")]
pub struct WakeLine {
    pub source: WakeSource,
    /// when it happened, in nanoseconds after the trace started.
    pub at_ns: u64,
    /// what ended the park an unpark line marks; none for every other line, and for an unpark in
    /// a trace written before unparks said.
    pub by: Option<WokenBy>,
    /// where the job whose wake ended the park was started; none for a wake no job of
    /// shikumi-parallel's fired, and in a trace written before wakes said.
    pub site: Option<WakeSite>,
}

/// a wake line as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawWakeLine {
    source: WakeSource,
    /// when it happened, in nanoseconds after the trace started.
    at_ns: u64,
    /// what ended the park an unpark line marks; null on every other line. a trace from before
    /// unparks said leaves it out.
    #[serde(default)]
    by: Option<WokenBy>,
    /// where the job whose wake ended the park was started, on an unpark woken by the blocking
    /// pool or the data-parallel pool alone; null where no job's start named it. a trace from
    /// before wakes said leaves it out.
    #[serde(default)]
    site: Option<WakeSite>,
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
        }
    }
}

/// a lock wait line: which lock, and how long its taker waited, which ends no earlier than it
/// starts, as reading one checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawLockWaitLine", into = "RawLockWaitLine")]
pub struct LockWaitLine {
    path: Text,
    asked_ns: u64,
    held_ns: u64,
}

impl LockWaitLine {
    pub fn new(path: Text, asked_ns: u64, held_ns: u64) -> Result<Self, ContractError> {
        Self::try_from(RawLockWaitLine {
            path,
            asked_ns,
            held_ns,
        })
    }

    /// the lock file, as its taker named it.
    pub fn path(&self) -> &Text {
        &self.path
    }

    /// when the taker found the lock held.
    pub fn asked_ns(&self) -> u64 {
        self.asked_ns
    }

    /// when the taker held the lock.
    pub fn held_ns(&self) -> u64 {
        self.held_ns
    }
}

/// a lock wait line as written, before its rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawLockWaitLine {
    /// the lock file, as its taker named it.
    path: Text,
    /// when the taker found the lock held, in nanoseconds after the trace started.
    asked_ns: u64,
    /// when the taker held the lock, in nanoseconds after the trace started.
    held_ns: u64,
}

impl TryFrom<RawLockWaitLine> for LockWaitLine {
    type Error = ContractError;

    fn try_from(raw: RawLockWaitLine) -> Result<Self, Self::Error> {
        if raw.held_ns < raw.asked_ns {
            return Err(ContractError::new(format!(
                "a wait for the lock {} was held at {} ns, before it was asked for at {} ns",
                raw.path.as_str(),
                raw.held_ns,
                raw.asked_ns
            )));
        }
        Ok(Self {
            path: raw.path,
            asked_ns: raw.asked_ns,
            held_ns: raw.held_ns,
        })
    }
}

impl From<LockWaitLine> for RawLockWaitLine {
    fn from(line: LockWaitLine) -> Self {
        Self {
            path: line.path,
            asked_ns: line.asked_ns,
            held_ns: line.held_ns,
        }
    }
}

/// where a build's waits are recorded from, on any thread, a blocking job's included, apart from
/// the trace's own lock so a job holds no reference to the trace. a wait recorded after the trace
/// is finished isn't the build's, so it's left out, as a wake is.
#[derive(Debug, Clone)]
pub struct Waits {
    start_ns: u64,
    log: Arc<Mutex<WaitLog>>,
}

#[derive(Debug, Default)]
struct WaitLog {
    waits: Vec<WaitLine>,
    closed: bool,
}

impl Waits {
    fn log(&self) -> std::sync::MutexGuard<'_, WaitLog> {
        self.log.lock().expect("no panic holds a trace's waits")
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
        let began_ns = began_ns.max(asked_ns);
        let ended_ns = ended_ns.max(began_ns);
        let (Some(asked), Some(began), Some(ended)) = (
            asked_ns.checked_sub(self.start_ns),
            began_ns.checked_sub(self.start_ns),
            ended_ns.checked_sub(self.start_ns),
        ) else {
            return;
        };
        let site = site.and_then(|site| {
            Some(WakeSite {
                file: Cow::Borrowed(site.file()),
                line: NonZeroU32::new(site.line())?,
            })
        });
        let what = what.and_then(|what| Text::new(what).ok());
        let Ok(line) = WaitLine::new(kind, site, what, (asked, began, ended)) else {
            return;
        };
        let line = line.with_task(task);
        let mut log = self.log();
        if !log.closed {
            log.waits.push(line);
        }
    }

    /// records a take of the lock file at `path`, between when its taker asked for it and when
    /// it held it, whether another holder had it or not.
    pub fn record_lock(&self, path: &std::path::Path, asked_ns: u64, held_ns: u64) {
        let held_ns = held_ns.max(asked_ns);
        self.record(
            WaitKind::Lock,
            None,
            Some(&path.to_string_lossy()),
            shikumi_parallel::owner(),
            (asked_ns, asked_ns, held_ns),
        );
    }

    /// `shikumi_state::lock::take`'s `on_wait`, which records the take of the lock it's given: it
    /// reads the clock as the take starts, and what it returns reads it again and records the
    /// take once the lock is held. boxed, since a closure can't name the closure it returns.
    pub fn on_wait(
        &self,
    ) -> impl FnOnce(&std::path::Path) -> Box<dyn FnOnce() + Send> + Clone + Send + 'static {
        let waits = self.clone();
        move |path| {
            let (path, asked_ns) = (path.to_owned(), monotonic_ns());
            Box::new(move || waits.record_lock(&path, asked_ns, monotonic_ns()))
        }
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
        })
    }

    /// the span, recorded for the watched task numbered `task`.
    pub fn with_task(self, task: Option<u64>) -> Self {
        Self { task, ..self }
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

    /// the span, with the build's runtime thread's counters at its start and end.
    pub fn with_runtime_thread(self, runtime_thread: Option<Scheduling>) -> Self {
        Self {
            runtime_thread,
            ..self
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }

    /// the unit the run was for; none for a step that serves the whole build, such as opening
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

    /// the build's runtime thread's counters at the run's start and end; none for a run whose
    /// start or end wasn't read on that thread, and in a trace written before spans said.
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
    /// the unit the run was for; null for a step that serves the whole build.
    #[serde(deserialize_with = "Option::deserialize")]
    unit: Option<Text>,
    /// when the run started, in nanoseconds after the trace started.
    start_ns: u64,
    /// when the run ended, in nanoseconds after the trace started.
    end_ns: u64,
    /// what let the run start.
    released: Vec<Release>,
    /// the build's runtime thread's counters, read on it beside the run's start and end; null for
    /// a run whose start or end was read on another thread or in another process. a trace from
    /// before spans said leaves it out.
    #[serde(default)]
    runtime_thread: Option<Scheduling>,
    /// whether the run was stopped before its program's exit was read, as a failed build stops
    /// the units still running, its end then the moment it stopped. a trace from before 13.3
    /// leaves it out.
    #[serde(default)]
    stopped: bool,
    /// the watched task the run was recorded for, by the number the trace gave it; null where
    /// no watched task ran it. a trace from before spans said leaves it out.
    #[serde(default)]
    task: Option<u64>,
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
        Ok(Self {
            step: raw.step,
            unit: raw.unit,
            start_ns: raw.start_ns,
            end_ns: raw.end_ns,
            released: raw.released,
            runtime_thread: raw.runtime_thread,
            stopped: raw.stopped,
            task: raw.task,
        })
    }
}

impl From<Span> for RawSpan {
    fn from(span: Span) -> Self {
        Self {
            step: span.step,
            unit: span.unit,
            start_ns: span.start_ns,
            end_ns: span.end_ns,
            released: span.released,
            runtime_thread: span.runtime_thread,
            stopped: span.stopped,
            task: span.task,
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
    /// said nothing of it, and absent from every trace before a program could say it, which is
    /// why it's additive.
    #[serde(default)]
    pub tool: Option<Interval>,
    /// the parts of the unit's setup and of its program's own work around its tool, each where its
    /// executor or its program timed it, in the order they were recorded. a part sits inside one of
    /// the unit's sandbox-setup, process-start or compile spans, so no bucket counts it twice.
    #[serde(default)]
    pub parts: Vec<Part>,
    /// each bounded resource the unit held, from its grant to its release, in the order they were
    /// given back: what a step queued for the resource waited behind.
    #[serde(default)]
    pub holds: Vec<Hold>,
    /// why the unit ran again on disk after its run in the memory root failed, null for a unit
    /// that didn't: the build's memory filled, and the unit's spans before its run again are
    /// that failed run's.
    #[serde(default)]
    pub ran_out: Option<RanOut>,
    /// why the unit ran on a copy of its session in a directory of its own on disk, though its
    /// worktree's was in the memory root: a run whose session there failed for want of room, or one placed or
    /// stopped as the machine's memory neared its reserve. null for a unit that didn't. absent from
    /// every trace before a run could take its session out of memory, which is why it's additive.
    #[serde(default)]
    pub session_ran_out: Option<RanOut>,
    /// why the unit got no cutoff or cache hit though nothing it reads changed, null for a unit
    /// that ran for what it reads: its derivation gave different bytes from one build to the
    /// next. absent from every trace before 13.4.
    #[serde(default)]
    pub irreproducible: Option<Irreproducible>,
}

shikumi_contract::closed_set! {
    /// how a unit's derivation was found to give different bytes from one build to the next.
    Irreproducible {
        Rebuilt = "rebuilt": "a build of it gave another output than an earlier build's",
        Checked = "checked": "the push's check built it twice and got other bytes",
    }
}

shikumi_contract::closed_set! {
    /// what said a unit's run had no room in the memory root, for its run directory or for its
    /// session, which sends it to run with that one on disk, once.
    RanOut {
        NoSpace = "no-space": "the run's own error named the filesystem as full",
        FreeSpace = "free-space": "the memory filesystem had less free than a run's room when the run failed",
        Memory = "memory": "the machine's available memory neared its reserve, so the run was stopped in memory, or placed with its session on disk",
    }
}

/// what a unit's run can run out of room for in the memory root, each of which a run again puts
/// on disk once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// the run's directory, its output and its program's scratch.
    Run,
    /// the session its program works on.
    Session,
}

shikumi_contract::closed_set! {
    /// where a build's run directories and the copies it handed the cache were, and why.
    Memory {
        Used = "used": "in the user's memory root, the whole build",
        Filled = "filled": "in the user's memory root until it filled, then on disk",
        Drained = "drained": "in the user's memory root until the machine's available memory neared its reserve, then on disk",
        Unread = "unread": "on disk from the first, or from the point the machine's available memory or the memory filesystem's room couldn't be read, since a build that can't read them can't keep the reserve",
        Short = "short": "on disk: the memory filesystem or the machine was under its reserve as the build started, wherever the worktree's sessions are",
        Bound = "bound": "on disk: the worktree's sessions were taken out of memory to keep the user's worktrees within their bound",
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
    /// the data-parallel pool's thread the hold ran on, by its index in the pool; null for a hold
    /// that isn't of one of the pool's threads. a thread's gaps between its holds are the pool
    /// handing out work.
    #[serde(deserialize_with = "Option::deserialize")]
    pub thread: Option<u32>,
}

/// one part of a unit's setup or of its program's work around its tool. only the unmounts part
/// says what it took down and the CPU it spent, which reading a part checks; whether it has to is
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

    /// what the unmounts part took down and the CPU it spent; none for any other part.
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

/// whether a trace's unmounts parts say what they took down: each one does in this version's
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
    /// for the unmounts part, what it took down and the CPU it spent; null for every other part.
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
        OutputDirectory = "output-directory": "making the output's directory on disk",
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    /// what an owner copied into the cache's disk tier, by the NAR bytes of the outputs and of
    /// the session snapshots it landed; null for a build, which copies nothing there.
    #[serde(deserialize_with = "Option::deserialize")]
    pub copied: Option<Copied>,
    /// how the build placed its executables under the worktree's `bin`; null for one that placed
    /// none, and for an owner.
    #[serde(deserialize_with = "Option::deserialize")]
    pub installed: Option<Installed>,
    /// where the build's work was, and why; null for a build that placed no work of its own, such
    /// as one without a worktree.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory: Option<Memory>,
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
    /// whether the user's memory root's filesystem runs programs; null where there's no memory
    /// root or its mount couldn't be read.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory_runs_programs: Option<bool>,
}

/// what an owner landed in the cache's disk tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Copied {
    pub output_bytes: u64,
    pub snapshot_bytes: u64,
    /// the sessions a build handed the owner in its runs' own directories, as a drained build's
    /// runs leave them, that the upkeep lane didn't publish because a build of the user's started
    /// first, each removed unpublished. absent from an owner's line that came before the owner
    /// could be handed one, which reads as none.
    #[serde(default)]
    pub dropped_sessions: u64,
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
/// so the step would vanish, or a span breaks a rule reading it back would refuse it for.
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
/// monotonic clock. recording takes a lock for a push, so it costs a hot path little; nothing is
/// written until the build ends. a step that started before the trace is kept as an error rather
/// than clamped, since clamping it would hide exactly the bookkeeping a trace must not miss.
#[derive(Debug)]
pub struct Trace {
    start_ns: u64,
    started_at_unix_ms: u64,
    recorded: Mutex<Recorded>,
    /// apart from `recorded`, so marking a wake, on whichever thread fires it, takes no lock.
    woken: Arc<wake::Woken>,
    /// apart from `recorded` too: the runtime thread records a wake at every park and unpark, and
    /// a pool thread descheduled while it holds `recorded` for a hold or a span would hold the
    /// runtime thread there with it.
    wakes: Mutex<WakeLog>,
    waits: Waits,
    /// the number the next watched task gets, from 1, so a line names the task it was made for.
    tasks: std::sync::atomic::AtomicU64,
}

#[derive(Debug, Default)]
struct Recorded {
    spans: Vec<Recording>,
    units: Vec<(UnitName, Outcome)>,
    /// when each unit's tool ran, as its program said, its times already offsets.
    tools: Vec<(UnitName, Interval)>,
    /// each unit's setup parts, its times already offsets.
    parts: Vec<(UnitName, Part)>,
    /// each unit's holds of a bounded resource, its times already offsets.
    holds: Vec<(UnitName, Hold)>,
    /// each unit that ran again with its run directory or its session on disk once the memory
    /// root filled, and what said so.
    ran_out: Vec<(UnitName, Room, RanOut)>,
    irreproducible: Vec<(UnitName, Irreproducible)>,
    publishes: Vec<PublishLine>,
    landings: Vec<LandingLine>,
    build: Option<BuildLine>,
    failed: bool,
    added: std::collections::BTreeSet<String>,
    held: std::collections::BTreeSet<String>,
    rooted: std::collections::BTreeSet<String>,
    before_start: Option<Step>,
}

#[derive(Debug, Default)]
struct WakeLog {
    /// each wake, its time already an offset, in the order recorded.
    wakes: Vec<WakeLine>,
    /// set once the trace is finished, after which a wake is no longer recorded: the runtime's hooks
    /// go on firing as the command ends, and the written trace must stay what it was.
    closed: bool,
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
    pub publishes: Vec<PublishLine>,
    pub landings: Vec<LandingLine>,
    /// none for a trace whose recorder had no whole build to say it of, such as an engine's own.
    pub end: Option<End>,
}

/// how a whole build ended, as its trace's last line says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    Built(BuildLine),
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
            Self::Built(build) => Line::Build(build.clone()),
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
        Self {
            start_ns,
            started_at_unix_ms: unix_ms(),
            recorded: Mutex::default(),
            woken: Arc::default(),
            wakes: Mutex::default(),
            waits: Waits {
                start_ns,
                log: Arc::default(),
            },
            tasks: std::sync::atomic::AtomicU64::new(1),
        }
    }

    /// where the build's waits are recorded from.
    pub fn waits(&self) -> &Waits {
        &self.waits
    }

    fn recorded(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.recorded.lock().expect("no panic holds a trace's lock")
    }

    /// the lock, for a record a `drop` makes, as a held resource's is: a drop runs while a panic
    /// unwinds, where a second panic aborts the process with no cause named, so it takes the lines
    /// even when a panic under the lock poisoned it. a line added then is no less whole than what
    /// the panic left.
    fn recorded_in_drop(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.recorded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// records one run of `step` between two readings, [`Trace::now`]'s or bare monotonic-clock
    /// ones, for `unit` or for the whole build, released by `released`, whose queued times are
    /// monotonic-clock readings too. a bare reading can come from another process on this
    /// machine, since the clock is shared. the span keeps the runtime thread's counters where both
    /// its readings were taken on it. its id is what a step its data releases names.
    pub fn record(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        released: &[Release],
        start: impl Into<Moment>,
        end: impl Into<Moment>,
    ) -> SpanId {
        self.push(step, unit, released, start.into(), end.into(), false)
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
    ) -> SpanId {
        self.push(step, unit, released, start.into(), end.into(), true)
    }

    fn push(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        released: &[Release],
        start: Moment,
        end: Moment,
        stopped: bool,
    ) -> SpanId {
        let (start_ns, end_ns) = (start.ns(), end.ns());
        let runtime_thread = Moment::scheduling(start, end);
        // made before the trace's lock is taken, which every step of the build shares.
        let since = |at: u64| at.checked_sub(self.start_ns);
        let released: Option<Vec<Release>> = released
            .iter()
            .map(|release| release.map_times(since))
            .collect();
        let mut recorded = self.recorded();
        let (Some(start), Some(released)) = (since(start_ns), released) else {
            recorded.before_start.get_or_insert(step);
            // never written: a trace with a step before its start finishes as an error.
            return SpanId(u32::MAX);
        };
        let id = SpanId(u32::try_from(recorded.spans.len()).unwrap_or(u32::MAX));
        recorded.spans.push(Recording {
            step,
            unit: unit.cloned(),
            start_ns: start,
            end_ns: end_ns.max(start_ns) - self.start_ns,
            released,
            runtime_thread,
            stopped,
            task: shikumi_parallel::owner(),
        });
        id
    }

    /// a monotonic-clock reading now, with the build's runtime thread's counters read just after
    /// it when this is that thread: what a step on it is timed with. a span read on any other
    /// thread carries no counters rather than its own, since its lateness is a wait of the
    /// runtime thread, which another thread's counters don't measure, and two threads' counters
    /// don't subtract.
    pub fn now(&self) -> Moment {
        let ns = monotonic_ns();
        if wake::is_runtime_thread_of(self) {
            Moment::on_this_thread(ns)
        } else {
            ns.into()
        }
    }

    /// times `run` as one run of `step` for the whole build.
    pub fn time<T>(
        &self,
        step: Step,
        released: &[Release],
        run: impl FnOnce() -> T,
    ) -> (T, SpanId) {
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
    ) -> (T, SpanId) {
        let start = self.now();
        let value = run.await;
        let span = self.record(step, unit, released, start, self.now());
        (value, span)
    }

    /// records a step of `chain`'s sequence between two readings, [`Trace::now`]'s or a bare
    /// monotonic-clock reading's, released by what the chain says, and makes it the data the
    /// chain's next step waits for.
    pub fn step(
        &self,
        chain: &mut Chain,
        step: Step,
        unit: Option<&UnitName>,
        start: impl Into<Moment>,
        end: impl Into<Moment>,
    ) -> SpanId {
        let span = self.record(step, unit, chain.released(), start, end);
        chain.followed(span);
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
        self.recorded().units.push((unit.clone(), outcome));
    }

    /// records when `unit`'s tool ran, between two monotonic-clock readings its program took,
    /// for its unit's line. a reading from before the trace's start isn't one the trace can hold,
    /// so it's left out, and the unit says nothing of its tool.
    pub fn tool(&self, unit: &UnitName, start_ns: u64, end_ns: u64) {
        let (Some(start), Some(end)) = (
            start_ns.checked_sub(self.start_ns),
            end_ns.max(start_ns).checked_sub(self.start_ns),
        ) else {
            return;
        };
        let interval = Interval {
            start_ns: start,
            end_ns: end,
        };
        self.recorded().tools.push((unit.clone(), interval));
    }

    /// records a part of `unit`'s setup or its program's work around its tool, between two
    /// monotonic-clock readings; one from before the trace's start is left out, as a tool's is.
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
        let (Some(start), Some(end)) = (
            start_ns.checked_sub(self.start_ns),
            end_ns.max(start_ns).checked_sub(self.start_ns),
        ) else {
            return;
        };
        self.recorded().parts.push((
            unit.clone(),
            Part {
                part,
                start_ns: start,
                end_ns: end,
                unmounted,
            },
        ));
    }

    /// records that `unit` held `resource` between two monotonic-clock readings, its grant and its
    /// release, with the data-parallel pool's thread it's recorded on, if any, as the pool's work
    /// records its holds; a reading from before the trace's start is left out, as a tool's is. a
    /// held resource records its hold from its `drop`, so this takes the lock as a drop does.
    pub fn hold(&self, unit: &UnitName, resource: Resource, start_ns: u64, end_ns: u64) {
        let (Some(start), Some(end)) = (
            start_ns.checked_sub(self.start_ns),
            end_ns.max(start_ns).checked_sub(self.start_ns),
        ) else {
            return;
        };
        let thread = shikumi_parallel::rayon::current_thread_index()
            .map(|index| u32::try_from(index).unwrap_or(u32::MAX));
        self.recorded_in_drop().holds.push((
            unit.clone(),
            Hold {
                resource,
                start_ns: start,
                end_ns: end,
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
        let Some(at_ns) = monotonic_ns().checked_sub(self.start_ns) else {
            return;
        };
        let mut log = self.wakes.lock().expect("no panic holds a trace's wakes");
        if !log.closed {
            log.wakes.push(WakeLine {
                source,
                at_ns,
                by,
                site,
            });
        }
    }

    /// records on `unit`'s line that its derivation gives different bytes from one build to the
    /// next, found as `why` says.
    pub fn irreproducible(&self, unit: &UnitName, why: Irreproducible) {
        self.recorded().irreproducible.push((unit.clone(), why));
    }

    /// records that `unit` runs again with what `room` names on disk, for its unit's line, since
    /// its run failed for want of room for it in the memory root, as `why` says.
    pub fn ran_out(&self, unit: &UnitName, room: Room, why: RanOut) {
        self.recorded().ran_out.push((unit.clone(), room, why));
    }

    /// records the snapshot of `unit`'s session, seeded from `seed`, that `by` wrote: `bytes` of
    /// NAR, written between the two monotonic-clock readings of `write` and synced between those
    /// of `sync`.
    pub fn publish(
        &self,
        unit: &UnitName,
        (seed, by, bytes): (Seed, Publisher, u64),
        write: (u64, u64),
        sync: (u64, u64),
    ) {
        let (Some(write), Some(sync)) = (self.interval(write), self.interval(sync)) else {
            self.recorded()
                .before_start
                .get_or_insert(Step::IncrementalState);
            return;
        };
        self.recorded().publishes.push(PublishLine {
            unit: Arc::unwrap_or_clone(unit.0.clone()),
            seed,
            by,
            bytes,
            write,
            sync,
        });
    }

    /// records `by`'s landing of `snapshots` written snapshots, the cache's names synced between
    /// the two monotonic-clock readings of `names_sync` where any was named, and recorded between
    /// those of `commit`.
    pub fn landing(
        &self,
        (by, snapshots): (Publisher, u32),
        names_sync: Option<(u64, u64)>,
        commit: (u64, u64),
    ) {
        // none where a reading came before the trace's start; a landing that named nothing has
        // no names' sync to place.
        let names_sync = match names_sync {
            None => Some(None),
            Some(at) => self.interval(at).map(Some),
        };
        let (Some(names_sync), Some(commit)) = (names_sync, self.interval(commit)) else {
            self.recorded().before_start.get_or_insert(Step::State);
            return;
        };
        self.recorded().landings.push(LandingLine {
            by,
            snapshots,
            names_sync,
            commit,
        });
    }

    /// two monotonic-clock readings as an interval of this trace's; none where the first is
    /// before its start, which a trace finishes as an error rather than clamp.
    fn interval(&self, (start, end): (u64, u64)) -> Option<Interval> {
        let start_ns = start.checked_sub(self.start_ns)?;
        Some(Interval {
            start_ns,
            end_ns: end.max(start) - self.start_ns,
        })
    }

    /// records what happened to each of many units, taking the trace's lock once.
    pub fn units(&self, units: impl IntoIterator<Item = (UnitName, Outcome)>) {
        self.recorded().units.extend(units);
    }

    /// records store paths the build added, as absolute paths, for its build line.
    pub fn added(&self, paths: impl IntoIterator<Item = String>) {
        self.recorded().added.extend(paths);
    }

    /// records store paths a hold of the build's own named: the one its walk makes for what it
    /// found and its inputs, which a unit's own hold isn't.
    pub fn held(&self, paths: impl IntoIterator<Item = String>) {
        self.recorded().held.extend(paths);
    }

    /// records store paths a generation write rooted: its store part, whoever writes it.
    pub fn rooted(&self, paths: impl IntoIterator<Item = String>) {
        self.recorded().rooted.extend(paths);
    }

    /// records what the whole build sent and reused.
    pub fn build(&self, build: BuildLine) {
        self.recorded().build = Some(build);
    }

    /// records that the build failed, so its trace ends with what it added rather than a build
    /// line.
    pub fn failed(&self) {
        self.recorded().failed = true;
    }

    /// the trace's lines, or the first step recorded as starting before it. it takes what was
    /// recorded, so a failed build's caller can finish it while a task it stopped still holds a
    /// handle.
    pub fn finish(&self) -> Result<Finished, TraceError> {
        let recorded = std::mem::take(&mut *self.recorded());
        let wakes = {
            let mut log = self.wakes.lock().expect("no panic holds a trace's wakes");
            log.closed = true;
            std::mem::take(&mut log.wakes)
        };
        let waits = {
            let mut log = self.waits.log();
            log.closed = true;
            std::mem::take(&mut log.waits)
        };
        if let Some(step) = recorded.before_start {
            return Err(TraceError::BeforeStart(step));
        }
        let text = |name: UnitName| Arc::unwrap_or_clone(name.0);
        let mut spans = Vec::with_capacity(recorded.spans.len());
        for recording in recorded.spans {
            let span = Span::new(
                recording.step,
                recording.unit.map(text),
                recording.start_ns,
                recording.end_ns,
                recording.released,
            )
            .map_err(TraceError::Span)?
            .with_runtime_thread(recording.runtime_thread)
            .with_stopped(recording.stopped)
            .with_task(recording.task);
            follows(&spans, &span).map_err(TraceError::Span)?;
            spans.push(span);
        }
        partway(&spans.iter().collect::<Vec<_>>()).map_err(TraceError::Span)?;
        let mut tools: std::collections::HashMap<Text, Interval> = recorded
            .tools
            .into_iter()
            .map(|(unit, interval)| (text(unit), interval))
            .collect();
        let mut parts: std::collections::HashMap<Text, Vec<Part>> =
            std::collections::HashMap::new();
        for (unit, part) in recorded.parts {
            let part = Part::try_from(RawPart::from(part)).map_err(TraceError::Part)?;
            part.check(Unmounts::Measured).map_err(TraceError::Part)?;
            parts.entry(text(unit)).or_default().push(part);
        }
        let mut holds: std::collections::HashMap<Text, Vec<Hold>> =
            std::collections::HashMap::new();
        for (unit, hold) in recorded.holds {
            holds.entry(text(unit)).or_default().push(hold);
        }
        let (mut run_out, mut session_out) = (
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        );
        for (unit, room, why) in recorded.ran_out {
            let out = match room {
                Room::Run => &mut run_out,
                Room::Session => &mut session_out,
            };
            out.insert(text(unit), why);
        }
        let mut irreproducible: std::collections::HashMap<Text, Irreproducible> = recorded
            .irreproducible
            .into_iter()
            .map(|(unit, why)| (text(unit), why))
            .collect();
        Ok(Finished {
            header: Header {
                schema_version: TraceVersion,
                started_at_unix_ms: self.started_at_unix_ms,
                started_at_monotonic_ns: self.start_ns,
            },
            spans,
            units: recorded
                .units
                .into_iter()
                .map(|(unit, outcome)| {
                    let unit = text(unit);
                    UnitLine {
                        tool: tools.remove(&unit),
                        parts: parts.remove(&unit).unwrap_or_default(),
                        holds: holds.remove(&unit).unwrap_or_default(),
                        ran_out: run_out.remove(&unit),
                        session_ran_out: session_out.remove(&unit),
                        irreproducible: irreproducible.remove(&unit),
                        unit,
                        outcome,
                    }
                })
                .collect(),
            wakes,
            waits,
            publishes: recorded.publishes,
            landings: recorded.landings,
            end: match (recorded.failed, recorded.build) {
                (true, _) => Some(End::Failed(FailedLine {
                    added: recorded.added.into_iter().collect(),
                })),
                (false, Some(build)) => Some(End::Built(BuildLine {
                    added: recorded.added.into_iter().collect(),
                    held: recorded.held.into_iter().collect(),
                    rooted: recorded.rooted.into_iter().collect(),
                    ..build
                })),
                (false, None) => None,
            },
        })
    }
}

impl Finished {
    /// writes the trace as JSON lines: the header, the spans, the units, the waits, the publishes,
    /// the landings, the wakes, then the build's line, which a reader takes as the last.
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
        for chunk in chunked(&self.publishes, |publish| Line::Publish(publish.clone()))? {
            out.write_all(&chunk)?;
        }
        for chunk in chunked(&self.landings, |landing| Line::Landing(landing.clone()))? {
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

    /// the wall time at least one span covers, in nanoseconds; the rest went to work no span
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

#[cfg(test)]
mod tests {
    use super::*;

    // a hold is recorded from a `drop`, which runs while a panic unwinds, where a second panic
    // aborts with no cause named. so a hold recorded after a panic poisoned the trace's lock is
    // recorded rather than panicking.
    #[test]
    fn a_hold_is_recorded_after_a_panic_poisoned_the_trace() {
        let trace = std::sync::Arc::new(Trace::start());
        let poisoner = std::sync::Arc::clone(&trace);
        let poisoned = std::thread::spawn(move || {
            let _recorded = poisoner.recorded();
            panic!("a panic under the trace's lock, on purpose");
        })
        .join();
        assert!(poisoned.is_err() && trace.recorded.is_poisoned());
        let unit = UnitName::new("held").unwrap();
        let now = monotonic_ns();
        trace.hold(&unit, Resource::Admission, now, now + 1);
        assert_eq!(
            trace
                .recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .holds
                .len(),
            1,
            "a hold recorded after the panic was lost"
        );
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
                        },
                        Schedstat {
                            on_cpu_ns: 3,
                            run_delay_ns: 4,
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
                ran_out: None,
                session_ran_out: None,
                irreproducible: None,
                unit,
                outcome: Outcome::Reused,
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
            }),
            Line::Build(BuildLine {
                memory: None,
                source_bytes_sent: 1,
                output_bytes_sent: 2,
                reused: Some(3),
                added: vec!["/nix/store/00000000000000000000000000000000-a".to_owned()],
                handed: Handed::of(["/nix/store/00000000000000000000000000000000-b".to_owned()]),
                copied: None,
                installed: None,
                held: Vec::new(),
                rooted: Vec::new(),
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
            }),
            Line::LockWait(
                LockWaitLine::new(Text::new("/run/user/1/shikumi/lock").unwrap(), 2, 5).unwrap(),
            ),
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
            Line::Publish(PublishLine {
                unit: Text::new("u0000").unwrap(),
                seed: Seed::Empty,
                by: Publisher::Build,
                bytes: 1,
                write: Interval {
                    start_ns: 2,
                    end_ns: 3,
                },
                sync: Interval {
                    start_ns: 3,
                    end_ns: 4,
                },
            }),
            Line::Landing(LandingLine {
                by: Publisher::Owner,
                snapshots: 1,
                names_sync: None,
                commit: Interval {
                    start_ns: 4,
                    end_ns: 5,
                },
            }),
        ]
    }

    // a publish and a landing recorded through the trace are written after its waits, their
    // monotonic-clock readings made offsets from its start, and a landing that named nothing
    // has no names' sync; one that started before the trace fails its finish rather than clamp.
    #[test]
    fn a_publish_and_a_landing_are_lines_of_their_own_from_the_trace_s_start() {
        let trace = Trace::start();
        let at = trace.start_ns;
        let unit = UnitName::new("u0000").unwrap();
        trace.publish(
            &unit,
            (Seed::Snapshot, Publisher::Owner, 7),
            (at + 10, at + 20),
            (at + 20, at + 35),
        );
        trace.landing((Publisher::Owner, 1), None, (at + 40, at + 41));
        let finished = trace.finish().unwrap();
        assert_eq!(
            finished.publishes,
            [PublishLine {
                unit: Text::new("u0000").unwrap(),
                seed: Seed::Snapshot,
                by: Publisher::Owner,
                bytes: 7,
                write: Interval {
                    start_ns: 10,
                    end_ns: 20
                },
                sync: Interval {
                    start_ns: 20,
                    end_ns: 35
                },
            }]
        );
        assert_eq!(finished.landings.len(), 1);
        assert_eq!(finished.landings[0].names_sync, None);
        let mut bytes = Vec::new();
        finished.write(&mut bytes).unwrap();
        let lines = read(std::str::from_utf8(&bytes).unwrap()).unwrap();
        assert!(matches!(lines[1], Line::Publish(_)), "{lines:?}");
        assert!(matches!(lines[2], Line::Landing(_)), "{lines:?}");
        let early = Trace::start();
        let before = early.start_ns - 1;
        early.publish(
            &unit,
            (Seed::Empty, Publisher::Build, 1),
            (before, early.start_ns),
            (early.start_ns, early.start_ns),
        );
        assert!(
            early.finish().is_err(),
            "a publish before the trace was clamped"
        );
    }

    // a take recorded through `on_wait` names the lock it was given and runs from the hook's call
    // to the lock being held, and reads back as a lock wait; one recorded after the trace is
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
        let waits: Vec<WaitLine> = lines.iter().filter_map(Line::wait).collect();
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
        runtime.block_on(trace.watched(async move {
            let ahead = shikumi_parallel::start_blocking(move || std::thread::sleep(hold));
            let behind = shikumi_parallel::blocking(move || std::thread::sleep(hold / 3));
            let ((), ahead) = tokio::join!(behind, ahead);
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
            .find(|job| job.ended_ns() - job.began_ns() < 25_000_000)
            .expect("the job behind ran 10 ms of its own");
        assert!(
            behind.began_ns() - behind.asked_ns() >= 20_000_000,
            "the job behind waited no hop for the pool's one thread: {behind:?}"
        );
    }

    // a lock wait line a trace before 13.8 wrote reads as the lock wait it was; a wait line's
    // times run in order, and only a job's begins after its ask.
    #[test]
    fn an_older_lock_wait_reads_as_a_wait_and_a_wait_s_times_are_checked() {
        let older = Line::LockWait(LockWaitLine::new(Text::new("/a.lock").unwrap(), 2, 5).unwrap());
        let wait = older.wait().unwrap();
        assert_eq!(
            (
                wait.kind(),
                wait.asked_ns(),
                wait.began_ns(),
                wait.ended_ns()
            ),
            (WaitKind::Lock, 2, 2, 5)
        );
        assert!(WaitLine::new(WaitKind::Job, None, None, (2, 4, 9)).is_ok());
        assert!(WaitLine::new(WaitKind::Job, None, None, (5, 4, 9)).is_err());
        assert!(WaitLine::new(WaitKind::Lock, None, None, (2, 4, 9)).is_err());
        assert!(WaitLine::new(WaitKind::Sleep, None, None, (2, 2, 1)).is_err());
    }

    // a lock wait held before it was asked for is refused, and a 12.2 trace, which says nothing of
    // lock waits, reads.
    #[test]
    fn a_lock_wait_ends_no_earlier_than_it_starts() {
        let header = header();
        let wait = |asked: u64, held: u64| {
            read(&format!(
                r#"{header}
{{"kind":"lock-wait","path":"/a/lock","asked_ns":{asked},"held_ns":{held}}}
"#
            ))
        };
        assert!(wait(3, 3).is_ok());
        let refused = wait(4, 3).unwrap_err().to_string();
        assert!(refused.contains("before it was asked for"), "{refused}");
        let older = header.replace(r#""minor":3"#, r#""minor":2"#);
        assert!(read(&format!("{older}\n")).is_ok());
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

    // only an unpark says what woke the thread; a park or a gatherer's line saying it is refused,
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

    // a site comes only with an unpark a pool's job ended, and names a file and a line; any other
    // wake naming one is refused.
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

    // the runtime thread records a wake at every park and unpark, and a pool thread holding the
    // recorder's lock for a hold or a span, descheduled under a loaded machine, once kept it there
    // 9.487 ms, which the bench then read as the build's own lateness.
    #[test]
    fn a_wake_is_recorded_while_another_thread_holds_the_recorders_lock() {
        let trace = Arc::new(Trace::start());
        let held = trace.recorded();
        let (sent, received) = std::sync::mpsc::channel();
        let waker = std::thread::spawn({
            let trace = Arc::clone(&trace);
            move || {
                trace.wake(WakeSource::Park);
                sent.send(()).unwrap();
            }
        });
        let recorded = received.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        waker.join().unwrap();
        assert!(
            recorded.is_ok(),
            "a wake waited for the lock spans and holds are recorded under"
        );
        let wakes = trace.finish().unwrap().wakes;
        assert_eq!(wakes.len(), 1, "{wakes:?}");
    }

    // wake lines come before the build's line, which every reader takes as the trace's last, and
    // read back as written.
    #[test]
    fn wake_lines_come_before_the_build_line_and_read_back() {
        let trace = Trace::start();
        let ((), _) = trace.time(Step::Connect, &[Release::Start], || ());
        trace.wake(WakeSource::Park);
        trace.wake(WakeSource::Woke);
        trace.build(BuildLine {
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: None,
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
            memory: None,
        });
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

    // the tracked schema is generated from [`Line`]; this fails when it drifts, and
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
            memory: None,
            source_bytes_sent: 5,
            output_bytes_sent: 0,
            reused: None,
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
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

    // a build that fails still says what it added, so whoever ran it can delete that, and says
    // it failed rather than giving a build line, whatever it recorded of one.
    // a large trace's spans are serialized in chunks side by side, and read back in the order
    // they were recorded, each released by the one before.
    #[test]
    fn a_trace_of_many_spans_is_written_in_its_order() {
        let trace = Trace::starting_at(0);
        let mut released = vec![Release::Start];
        for n in 0..5000u64 {
            let span = trace.record(Step::State, None, &released, n * 10 + 1, n * 10 + 5);
            released = vec![Release::After { span }];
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

    #[test]
    fn a_failed_build_s_trace_ends_with_what_it_added() {
        let trace = Trace::start();
        trace.added(["/nix/store/b".to_owned(), "/nix/store/a".to_owned()]);
        trace.build(BuildLine {
            memory: None,
            source_bytes_sent: 1,
            output_bytes_sent: 0,
            reused: None,
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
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

    // a span says the runtime thread's counters at its start and end, which never fall; one that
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

    // a run stopped before its exit was read is recorded as stopped and reads back so, and a span
    // from 13.2, which can't say, reads as a run that wasn't.
    #[test]
    fn a_stopped_run_s_span_says_so_and_an_older_span_was_not_stopped() {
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
        let older = header().replace(
            &format!(r#""minor":{}"#, TraceVersion::MINOR),
            r#""minor":2"#,
        );
        let lines = read(&format!(
            r#"{older}
{{"kind":"span","step":"state","unit":null,"start_ns":1,"end_ns":2,"released":[{{"kind":"start"}}]}}"#
        ))
        .unwrap();
        assert!(matches!(&lines[1], Line::Span(span) if !span.stopped()));
    }

    // a queue says the runtime thread's counters at its ask and its grant; one that says nothing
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
                    run_delay_ns: 2
                }),
                None
            )
        );
        let older = header.clone();
        assert_eq!(readings(&older, ""), (None, None));
    }

    // a step timed on the build's runtime thread carries that thread's counters, from a moment
    // read on it to the next, whether it's recorded on a chain or on its own; one timed on the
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

    // a build that handed nothing over says null; an empty list is refused, as is an unsorted one.
    #[test]
    fn pending_paths_are_null_or_some_in_order() {
        assert_eq!(Handed::of(Vec::new()), None);
        let refused = |text: &str| serde_json::from_str::<Handed>(text).is_err();
        assert!(refused("[]"));
        assert!(refused(r#"["/nix/store/b", "/nix/store/a"]"#));
        let read: Handed = serde_json::from_str(r#"["/nix/store/a", "/nix/store/b"]"#).unwrap();
        assert_eq!(read.paths(), ["/nix/store/a", "/nix/store/b"]);
    }
}
