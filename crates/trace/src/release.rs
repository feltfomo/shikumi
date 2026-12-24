//! what let each step of a build start, the check that holds a build to it, the judging of polls
//! that held their workers, and the critical path. the rule, and why it's checked rather than
//! reviewed, is in docs/architecture/scheduling.md, under No wait without a reason.

use std::collections::HashMap;
use std::num::NonZeroU64;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::Text;

use crate::{Interval, Moment, Schedstat, Span, Step, UnitLine, WaitKind, WaitLine, WakeLine};

/// a span's place among a trace's spans, in the order they're written, which is the order they
/// were recorded. a span is recorded when it ends, so whatever released one was recorded first.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct SpanId(pub(crate) u32);

impl SpanId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

shikumi_contract::closed_set! {
    /// a bounded resource a step can queue for once the data it needs exists. these and data
    /// are the only reasons a step may wait.
    Resource {
        /// a thread of the data-parallel pool or the runtime's blocking pool, or the jobserver's
        /// tokens a unit's program runs on.
        Core = "core",
        /// a pooled connection to the daemon.
        Connection = "connection",
        /// the state database's write lock.
        WriteLock = "write-lock",
        /// one of the engine's build slots, which bound how many units' processes run at once. a
        /// slot is held only for its process's run.
        BuildSlot = "build-slot",
        /// the engine's room for units' work around their processes' runs, outside any build slot.
        /// that's seeding, setting up, waiting for inputs and addressing and queueing outputs.
        UnitWork = "unit-work",
        /// the engine's bound on units set up, or setting up, and not yet in a build slot, which a
        /// unit that runs a process takes before its unit-work place and gives back as its slot
        /// is granted.
        Admission = "admission",
        /// an admission held on one of the lead places, which go only to a unit more urgent than
        /// the least urgent holder of an open place. a step queues for it as for an admission, and
        /// a hold says which kind of place it was.
        LeadAdmission = "lead-admission",
        /// the build's quiet. while any of its units' processes runs, Shikumi does no file work of
        /// its own that can wait, so such work queues for the last one to end.
        Quiet = "quiet",
        /// the lock on one key's warm session in the worktree.
        SessionLock = "session-lock",
        /// the worktree's ingest lock, which one writer of its generations at a time holds. that's
        /// a build writing its own, or an owner writing one a build named for it.
        Ingest = "ingest",
        /// the user's memory root's upkeep, which a build waits for one chunk of before it places
        /// its work.
        MemoryUpkeep = "memory-upkeep",
    }
}

/// one reason a step started when it did.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Release {
    /// the command's start. the step needs nothing another step makes.
    Start,
    /// data another step made, which exists once that step's span ends.
    After { span: SpanId },
    /// data another unit's step wrote part way through its run, as a fused pair's process writes
    /// its metadata. `at_ns` is written as nanoseconds after the trace started. it's inside a span
    /// of that step and unit, which may be written later, since the step is still running.
    Partway { step: Step, unit: Text, at_ns: u64 },
    /// a bounded resource that was full. as written, both times are nanoseconds after the trace
    /// started. [`crate::Trace::record`] takes them as monotonic-clock readings.
    Queued {
        resource: Resource,
        asked_ns: u64,
        granted_ns: u64,
        /// the counters of the runtime worker that asked, read beside the ask, which a late
        /// stretch that ends at the ask is split by. null for an ask made on another thread. a
        /// trace from before queues said leaves it out.
        #[serde(default)]
        asked_runtime_thread: Option<Schedstat>,
        /// the same beside the grant, one of its worker's readings. null for a grant made on
        /// another thread, such as a pool's thread taking up its job.
        #[serde(default)]
        granted_runtime_thread: Option<Schedstat>,
    },
    /// who held `resource` while the step's queue for it, the `queued` release beside this one,
    /// waited. that's the step `span` of the same trace, from `start_ns` to `end_ns`, nanoseconds
    /// after the trace started as written. it's the queue's detail rather than a reason of its
    /// own.
    HeldBy {
        resource: Resource,
        span: SpanId,
        start_ns: u64,
        end_ns: u64,
    },
}

impl Release {
    /// what a step that follows `span` names. that's the span, where the trace kept it, and
    /// otherwise the command's start. a span the trace didn't keep was recorded before its start
    /// or once it was finished, and a step after either is no step the trace keeps.
    pub fn after(span: Option<SpanId>) -> Self {
        span.map_or(Self::Start, |span| Self::After { span })
    }

    /// the release with each of its times, monotonic-clock readings or offsets from a trace's
    /// start, passed through `map`, or `None` if `map` gives none for one.
    pub fn map_times(&self, map: impl Fn(u64) -> Option<u64>) -> Option<Release> {
        Some(match *self {
            Release::Queued {
                resource,
                asked_ns,
                granted_ns,
                asked_runtime_thread,
                granted_runtime_thread,
            } => Release::Queued {
                resource,
                asked_ns: map(asked_ns)?,
                granted_ns: map(granted_ns)?,
                asked_runtime_thread,
                granted_runtime_thread,
            },
            Release::Partway {
                step,
                ref unit,
                at_ns,
            } => Release::Partway {
                step,
                unit: unit.clone(),
                at_ns: map(at_ns)?,
            },
            Release::HeldBy {
                resource,
                span,
                start_ns,
                end_ns,
            } => Release::HeldBy {
                resource,
                span,
                start_ns: map(start_ns)?,
                end_ns: map(end_ns)?,
            },
            Release::Start | Release::After { .. } => self.clone(),
        })
    }
}

/// what releases the next step of a sequence, the data it waits for and any resource it queued
/// for since. recording a step through it, with [`crate::Trace::step`] or
/// [`crate::Trace::time_step`], makes that step the data the next one waits for, so a sequence of
/// steps names each one's reason without restating it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    released: Vec<Release>,
}

impl Chain {
    /// a sequence the command's start releases.
    pub fn start() -> Self {
        Self {
            released: vec![Release::Start],
        }
    }

    /// a sequence `span`'s data releases.
    pub fn after(span: SpanId) -> Self {
        Self {
            released: vec![Release::After { span }],
        }
    }

    /// a sequence released by each of `released`.
    pub fn of(released: Vec<Release>) -> Self {
        Self { released }
    }

    pub fn released(&self) -> &[Release] {
        &self.released
    }

    /// the next step waits for `release` too.
    pub fn wait(&mut self, release: Release) {
        if !self.released.contains(&release) {
            self.released.push(release);
        }
    }

    /// the next step waits for a resource it asked for at `asked` and was granted at `granted`,
    /// [`crate::Trace::now`]'s readings or bare monotonic-clock ones, keeping the worker's
    /// counters of each that has them.
    pub fn queued(
        &mut self,
        resource: Resource,
        asked: impl Into<Moment>,
        granted: impl Into<Moment>,
    ) {
        let (asked, granted) = (asked.into(), granted.into());
        self.wait(Release::Queued {
            resource,
            asked_ns: asked.ns(),
            granted_ns: granted.ns(),
            asked_runtime_thread: asked.counters(),
            granted_runtime_thread: granted.counters(),
        });
    }

    /// the next step waits for a resource it asked for at `asked` and was granted at `granted`,
    /// as [`Chain::queued`] takes them, which the step `holder` held from `held_ns` to
    /// `let_go_ns`, both monotonic-clock readings.
    pub fn queued_behind(
        &mut self,
        resource: Resource,
        (asked, granted): (impl Into<Moment>, impl Into<Moment>),
        (holder, held_ns, let_go_ns): (SpanId, u64, u64),
    ) {
        self.queued(resource, asked, granted);
        self.wait(Release::HeldBy {
            resource,
            span: holder,
            start_ns: held_ns,
            end_ns: let_go_ns,
        });
    }

    /// the next step waits for `span`'s data too.
    pub fn wait_for(&mut self, span: SpanId) {
        self.wait(Release::After { span });
    }

    /// the next step waits for everything `other` waits for too.
    pub fn join(&mut self, other: &Chain) {
        self.join_all([other]);
    }

    /// the next step waits for everything each of `others` waits for too, each reason once, in
    /// one pass. a unit waits for every library below it, so a pairwise check would grow with the
    /// square of its inputs.
    pub fn join_all<'a>(&mut self, others: impl IntoIterator<Item = &'a Chain>) {
        let mut seen: std::collections::HashSet<Release> = self.released.iter().cloned().collect();
        for other in others {
            for release in &other.released {
                if seen.insert(release.clone()) {
                    self.released.push(release.clone());
                }
            }
        }
    }

    /// `span` was just recorded from this chain, so the next step waits for its data alone.
    pub fn followed(&mut self, span: SpanId) {
        self.released.clear();
        self.released.push(Release::After { span });
    }
}

/// how late a step may start after what released it, for the runtime to schedule its task and
/// for the bookkeeping no span names in between, once the time its worker spent waiting for a CPU
/// is taken off. a later start means the step waited for something it didn't record.
pub const SCHEDULING_BOUND_NS: u64 = 5_000_000;

/// whether a step `past_ns` past its recorded reasons is late. it is when what's left once
/// `cpu_wait_ns` is taken off passes [`SCHEDULING_BOUND_NS`]. `cpu_wait_ns` is the time the worker
/// that started it spent runnable and waiting for a CPU across the same stretch. a wait the
/// operating system imposed isn't one the build made, and it moves with the machine's load and
/// its scheduler, so it isn't held against the step. a stretch with no wait recorded, every
/// stretch of a trace written before spans read their thread's counters among them, is judged by
/// its whole. this is the late rule's one definition.
pub fn is_late(past_ns: u64, cpu_wait_ns: Option<u64>) -> bool {
    past_ns.saturating_sub(cpu_wait_ns.unwrap_or(0)) > SCHEDULING_BOUND_NS
}

/// a step that started, or asked for a resource, more than [`SCHEDULING_BOUND_NS`] after its
/// recorded reasons allow, with its worker's counters across that stretch where they were read.
/// [`Late::is_late`] says whether it's late once its wait for a CPU is taken off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Late {
    pub span: SpanId,
    pub step: Step,
    pub unit: Option<Text>,
    pub what: Lateness,
    /// when the reasons let it start, or ask, in nanoseconds after the trace started.
    pub allowed_ns: u64,
    /// when it started, or asked.
    pub at_ns: u64,
    /// the thread that started it, a runtime worker or any other, or the worker that asked. none
    /// where no thread was read, as for an ask made off the workers, and in a trace from before
    /// workers.
    pub worker: Option<u32>,
    pub counters: Counted,
}

/// the counters of the worker that started a late step, or asked, at the stretch's ends. one is
/// its latest reading by the time the stretch began, taken at `start_ns`. the other is its reading
/// where it ended, the step's own start or its ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Counted {
    Read {
        start_ns: u64,
        start: Schedstat,
        end: Schedstat,
    },
    Unread(Unread),
}

/// why a late stretch has no counters at its ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unread {
    /// the worker that ended it had no reading by the time it began. it hadn't timed a step,
    /// queued or parked yet.
    NoReading,
    /// its own start wasn't read on a runtime worker.
    StartElsewhere,
    /// its ask wasn't made on a runtime worker, or its trace is from before queues read the
    /// counters.
    AskElsewhere,
    /// the counters at its end are below those where it began, so they weren't one thread's.
    Fell,
}

impl Late {
    /// how long after its reasons allowed it started, or asked.
    pub fn past_ns(&self) -> u64 {
        self.at_ns - self.allowed_ns
    }

    /// its worker's time runnable and waiting for a CPU across the stretch, as the readings either
    /// side bound it, where its counters were read.
    pub fn cpu_wait(&self) -> Option<crate::CpuWait> {
        match self.counters {
            Counted::Read {
                start_ns,
                start,
                end,
            } => crate::Bound::cpu_wait_across(
                (start_ns, start),
                (self.allowed_ns, self.at_ns),
                (self.at_ns, end),
            ),
            Counted::Unread(_) => None,
        }
    }

    /// the least of its wait for a CPU the readings allow, which is what's taken off. the reading
    /// before the stretch also counts the worker's wait between it and the stretch, which isn't
    /// the stretch's.
    pub fn cpu_wait_ns(&self) -> Option<u64> {
        self.cpu_wait().map(crate::CpuWait::least_ns)
    }

    /// whether the step is late by [`is_late`].
    pub fn is_late(&self) -> bool {
        is_late(self.past_ns(), self.cpu_wait_ns())
    }
}

/// which moment of a step was late.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Lateness {
    /// the step started later than its data and any resource it queued for allow.
    Started,
    /// the step asked for a resource later than its data allows.
    Asked,
}

impl std::fmt::Display for Late {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let what = match self.what {
            Lateness::Started => "started",
            Lateness::Asked => "queued",
        };
        write!(f, "span {} ({}", self.span.0, self.step.as_str())?;
        if let Some(unit) = &self.unit {
            write!(f, " of {}", unit.as_str())?;
        }
        write!(
            f,
            ") {what} {:.3} ms after its recorded reasons allowed",
            self.past_ns() as f64 / 1e6
        )?;
        if let Some(wait) = self.cpu_wait() {
            write!(
                f,
                ", {:.3} to {:.3} ms of it waiting for a CPU",
                wait.least_ns() as f64 / 1e6,
                wait.most_ns() as f64 / 1e6
            )?;
        }
        Ok(())
    }
}

/// every step in `spans` late by [`is_late`]. `spans` are a read trace's, whose releases
/// [`crate::read`] has checked name earlier spans, and `wakes` its wake lines.
pub fn late(spans: &[Span], wakes: &[WakeLine]) -> Vec<Late> {
    let mut late = past_bound(spans, wakes);
    late.retain(Late::is_late);
    late
}

/// whether a held poll is past the late bound once its worker's wait for a CPU across it is taken
/// off, as far as its worker's readings either side of it tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Holding {
    /// past the bound even with the most the readings allow taken off.
    Past,
    /// past the bound with the least taken off and not with the most. the readings also cover
    /// time outside the poll, or none was taken before it, so they can't tell the poll's own wait
    /// for a CPU from the rest.
    Unsure,
    /// still under way as its trace ended, and under the bound if its worker was waiting for a CPU
    /// then. nothing tells such a wait from a sleep until it's over.
    Waiting,
}

impl Holding {
    /// whether a build with such a poll fails, as one with a late step does. one that may only have
    /// been waiting for its CPU as the trace ended doesn't.
    pub fn fails(self) -> bool {
        match self {
            Self::Past | Self::Unsure => true,
            Self::Waiting => false,
        }
    }
}

/// whether a poll that held its worker `held_ns` is held past [`SCHEDULING_BOUND_NS`] by
/// [`is_late`]'s rule, with its wait for a CPU anywhere `cpu_wait` allows. none where even the
/// most brings it under. a poll whose worker had no reading before it could have waited for a
/// CPU its whole length. `unfinished_ns` is the most that a wait not over as its trace ended can
/// add, none for a poll that ended or whose worker wasn't waiting.
pub fn holding(
    held_ns: u64,
    cpu_wait: Option<crate::CpuWait>,
    unfinished_ns: Option<NonZeroU64>,
) -> Option<Holding> {
    let unfinished_ns = unfinished_ns.map_or(0, NonZeroU64::get);
    let (least_ns, most_ns) =
        cpu_wait.map_or((0, held_ns), |wait| (wait.least_ns(), wait.most_ns()));
    if !is_late(held_ns, Some(least_ns)) {
        return None;
    }
    let past = |taken_ns: u64| is_late(held_ns, Some(taken_ns));
    Some(if past(most_ns.saturating_add(unfinished_ns)) {
        Holding::Past
    } else if past(most_ns) || !past(least_ns.saturating_add(unfinished_ns)) {
        Holding::Waiting
    } else {
        Holding::Unsure
    })
}

impl crate::Bound {
    /// a thread's wait for a CPU across the stretch from `from_ns` to `to_ns`, from two readings
    /// of it, `before` at or before the stretch and `after` at or after it, each with its clock.
    /// a thread waits for a CPU only as the clock runs, so whatever the two count beyond the time
    /// outside the stretch between them is the stretch's, and the stretch's can't be more than
    /// they count, or than the stretch. none where the readings aren't one thread's, fall, or
    /// don't bracket the stretch.
    pub(crate) fn cpu_wait_across(
        (before_ns, before): (u64, Schedstat),
        (from_ns, to_ns): (u64, u64),
        (after_ns, after): (u64, Schedstat),
    ) -> Option<Self> {
        if before.thread != after.thread || before_ns > from_ns || to_ns > after_ns {
            return None;
        }
        let counted_ns = after.run_delay_ns.checked_sub(before.run_delay_ns)?;
        let outside_ns = (from_ns - before_ns) + (after_ns - to_ns);
        let most_ns = counted_ns.min(to_ns.saturating_sub(from_ns));
        Self::new(counted_ns.saturating_sub(outside_ns).min(most_ns), most_ns)
    }
}

/// a held line, judged. its wait for a CPU comes from the line where its hook read it, and
/// otherwise from its worker's readings either side of it in the trace. `holding` says whether
/// that leaves it past the late bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldLine<'a> {
    pub line: &'a crate::WaitLine,
    pub cpu_wait: Option<crate::CpuWait>,
    pub holding: Holding,
}

/// every poll in `waits` that held its worker past [`SCHEDULING_BOUND_NS`] by [`holding`]. where
/// a line doesn't carry its wait for a CPU, as in a trace written before held lines did, the
/// worker's readings `spans` and `wakes` give bound it. a step queued behind that worker could
/// wait out the poll, so a build with one fails as one with a late step does.
pub fn held<'a>(
    spans: &[Span],
    wakes: &[WakeLine],
    waits: &'a [crate::WaitLine],
) -> Vec<HeldLine<'a>> {
    let mut readings = None;
    waits
        .iter()
        .filter(|wait| wait.kind() == crate::WaitKind::Held)
        .filter_map(|line| {
            let held_ns = line.ended_ns() - line.began_ns();
            let cpu_wait = line.cpu_wait().or_else(|| {
                readings
                    .get_or_insert_with(|| Readings::of(spans, wakes))
                    .around(line.thread()?, (line.began_ns(), line.ended_ns()))
            });
            Some(HeldLine {
                line,
                cpu_wait,
                holding: holding(held_ns, cpu_wait, line.unfinished_wait_ns())?,
            })
        })
        .collect()
}

/// a poll that held its worker past the late bound, as a reader breaks it down. it's the hold, on
/// the worker it held, from where its task was spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldStretch {
    pub worker: u32,
    /// when the poll began and ended, in nanoseconds after the trace started.
    pub began_ns: u64,
    pub ended_ns: u64,
    pub site: Option<crate::WakeSite>,
    /// the first span of the polled task that overlaps the hold, which says what the task was
    /// doing. none where the hold fell between its task's spans, or the line names no task.
    pub under: Option<(SpanId, Step, Option<Text>)>,
    /// what the worker's thread counted, and from when, where its line says.
    pub counts: Option<crate::Counts>,
    /// how long the worker waited for a CPU across the hold, as [`held`] bounds it.
    pub cpu_wait: Option<crate::CpuWait>,
    /// how long the poll ran on its CPU, as its line says.
    pub on_cpu: Option<crate::OnCpu>,
    pub holding: Holding,
}

impl HeldStretch {
    /// what the task was doing over the hold: its step, or that it was between steps.
    pub fn doing(&self) -> String {
        match &self.under {
            Some((_, step, Some(unit))) => format!("{} of {}", step.as_str(), unit.as_str()),
            Some((_, step, None)) => step.as_str().to_owned(),
            None => "between its task's steps".to_owned(),
        }
    }
}

impl std::fmt::Display for HeldStretch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.site {
            Some(site) => write!(f, "a poll of the task spawned at {site}")?,
            None => write!(f, "a poll of a task spawned at an unnamed call")?,
        }
        match &self.under {
            Some((span, ..)) => write!(f, ", on span {} ({})", span.0, self.doing())?,
            None => write!(f, ", {}", self.doing())?,
        }
        let ms = |ns: u64| ns as f64 / 1e6;
        match self.cpu_wait {
            Some(wait) => write!(
                f,
                ", {:.3} to {:.3} ms of its hold waiting for a CPU",
                ms(wait.least_ns()),
                ms(wait.most_ns())
            )?,
            None => write!(
                f,
                ", with no reading from before it to tell its wait for a CPU"
            )?,
        }
        // what's left of the hold off its CPU and not waiting for one is a sleep, and the
        // readings say nothing of what it slept on.
        if let (Some(wait), Some(on_cpu)) = (self.cpu_wait, self.on_cpu) {
            let wall_ns = self.ended_ns - self.began_ns;
            let asleep = |cpu_wait_ns: u64, on_cpu_ns: u64| {
                ms(wall_ns
                    .saturating_sub(cpu_wait_ns)
                    .saturating_sub(on_cpu_ns))
            };
            write!(
                f,
                ", {:.3} to {:.3} ms on its CPU, and {:.3} to {:.3} ms asleep, on what isn't \
                 recorded",
                ms(on_cpu.least_ns()),
                ms(on_cpu.most_ns()),
                asleep(wait.most_ns(), on_cpu.most_ns()),
                asleep(wait.least_ns(), on_cpu.least_ns())
            )?;
        }
        match self.holding {
            Holding::Past => {}
            Holding::Unsure => write!(f, ", unsure whether past the bound")?,
            Holding::Waiting => write!(
                f,
                ", still under way as the trace ended, when its worker may have been waiting for a \
                 CPU"
            )?,
        }
        let Some(counts) = &self.counts else {
            return Ok(());
        };
        let usage = counts.usage;
        // a count from the worker's wake covers every poll since, so only a zero there says this
        // poll's own.
        let since = match counts.since {
            crate::CountedSince::Woke => "since its worker woke",
            crate::CountedSince::Poll => "over the poll",
        };
        write!(
            f,
            ", {since} its thread faulting {} pages, {} from disk, and switched out {} times \
             waiting and {} times preempted",
            usage.minor_faults + usage.major_faults,
            usage.major_faults,
            usage.voluntary_switches,
            usage.involuntary_switches
        )
    }
}

/// each held line of `waits` that names the worker it held, as a stretch a reader breaks down over
/// that worker as it does a late step's, set on the first span of its task that overlaps the
/// hold where one does.
pub fn held_stretches(
    spans: &[Span],
    wakes: &[WakeLine],
    waits: &[crate::WaitLine],
) -> Vec<HeldStretch> {
    held(spans, wakes, waits)
        .into_iter()
        .filter_map(|held| {
            let wait = held.line;
            let worker = wait.thread()?;
            let under = wait.task().and_then(|task| {
                let (index, span) = spans.iter().enumerate().find(|(_, span)| {
                    span.task() == Some(task)
                        && span.start_ns() <= wait.ended_ns()
                        && wait.began_ns() <= span.end_ns()
                })?;
                Some((
                    SpanId(u32::try_from(index).ok()?),
                    span.step(),
                    span.unit().cloned(),
                ))
            });
            Some(HeldStretch {
                worker,
                began_ns: wait.began_ns(),
                ended_ns: wait.ended_ns(),
                site: wait.site().cloned(),
                under,
                counts: wait.counts(),
                cpu_wait: held.cpu_wait,
                on_cpu: wait.on_cpu(),
                holding: held.holding,
            })
        })
        .collect()
}

/// every step in `spans` that started, or asked for a resource, more than
/// [`SCHEDULING_BOUND_NS`] after its recorded reasons allow, before any wait for a CPU is taken
/// off. these are the steps [`late`] judges, which a reader shows beside the late ones. each one's
/// wait for a CPU is read from the worker that started it or asked, `wakes` giving that worker's
/// parks.
pub fn past_bound(spans: &[Span], wakes: &[WakeLine]) -> Vec<Late> {
    let readings = Readings::of(spans, wakes);
    let mut late = Vec::new();
    // each late ask once. several steps of a unit release on the same ask, as its validity query
    // and its sandbox's setup both do on its admission, and the first that names it stands for it.
    let mut asks: std::collections::HashSet<(Option<&Text>, Resource, u64, u64)> =
        std::collections::HashSet::new();
    for (index, span) in spans.iter().enumerate() {
        // resources taken in turn, as a slot and then a token, are released in that order. each
        // is asked for once the data exists and every resource before it was granted.
        let mut allowed = data_ns(spans, span);
        for release in span.released() {
            if let Release::Queued {
                resource,
                asked_ns,
                granted_ns,
                asked_runtime_thread,
                ..
            } = *release
            {
                if is_late(asked_ns.saturating_sub(allowed), None)
                    && asks.insert((span.unit(), resource, asked_ns, granted_ns))
                {
                    let at = asked_runtime_thread.ok_or(Unread::AskElsewhere);
                    late.push(Late {
                        span: SpanId(index as u32),
                        step: span.step(),
                        unit: span.unit().cloned(),
                        what: Lateness::Asked,
                        allowed_ns: allowed,
                        at_ns: asked_ns,
                        worker: asked_runtime_thread.and_then(|at| at.thread),
                        counters: readings.across(allowed, at),
                    });
                }
                allowed = allowed.max(granted_ns);
            }
        }
        if is_late(span.start_ns().saturating_sub(allowed), None) {
            let at = span
                .runtime_thread()
                .map(|counters| counters.start())
                .ok_or(Unread::StartElsewhere);
            late.push(Late {
                span: SpanId(index as u32),
                step: span.step(),
                unit: span.unit().cloned(),
                what: Lateness::Started,
                allowed_ns: allowed,
                at_ns: span.start_ns(),
                // a start read off the workers has no counters, but its thread is still where a
                // capture reads its stretch.
                worker: at.ok().and_then(|at| at.thread).or(span.thread()),
                counters: readings.across(allowed, at),
            });
        }
    }
    late
}

/// when the last of the data `span` needed existed, the latest end, partway write or start its
/// releases name. `spans` are the trace's, whose releases name earlier spans.
fn data_ns(spans: &[Span], span: &Span) -> u64 {
    span.released()
        .iter()
        .filter_map(|release| match release {
            Release::Start => Some(0),
            Release::After { span } => Some(spans[span.index()].end_ns()),
            Release::Partway { at_ns, .. } => Some(*at_ns),
            Release::Queued { .. } | Release::HeldBy { .. } => None,
        })
        .max()
        .unwrap_or(0)
}

/// when `span` was ready to start, once its data existed and every resource it queued for was
/// granted. its lateness is its start less this, as [`past_bound`] judges it.
pub fn ready_ns(spans: &[Span], span: &Span) -> u64 {
    span.released()
        .iter()
        .filter_map(|release| match *release {
            Release::Queued { granted_ns, .. } => Some(granted_ns),
            _ => None,
        })
        .fold(data_ns(spans, span), u64::max)
}

/// every reading of a worker's counters a trace holds, each worker's in time order. they're taken
/// at its spans' starts and ends, its asks and grants, and its parks and returns. a trace from
/// before workers names no thread, and its readings are all the one runtime thread's.
struct Readings {
    by_thread: HashMap<Option<u32>, Vec<(u64, Schedstat)>>,
}

impl Readings {
    fn of(spans: &[Span], wakes: &[WakeLine]) -> Self {
        let mut by_thread: HashMap<Option<u32>, Vec<(u64, Schedstat)>> = HashMap::new();
        let mut add = |at_ns: u64, reading: Schedstat| {
            by_thread
                .entry(reading.thread)
                .or_default()
                .push((at_ns, reading));
        };
        for span in spans {
            if let Some(counters) = span.runtime_thread() {
                add(span.start_ns(), counters.start());
                add(span.end_ns(), counters.end());
            }
            for release in span.released() {
                if let Release::Queued {
                    asked_ns,
                    granted_ns,
                    asked_runtime_thread,
                    granted_runtime_thread,
                    ..
                } = *release
                {
                    asked_runtime_thread
                        .into_iter()
                        .for_each(|at| add(asked_ns, at));
                    granted_runtime_thread
                        .into_iter()
                        .for_each(|at| add(granted_ns, at));
                }
            }
        }
        for wake in wakes {
            if let Some(counters) = wake.counters {
                add(wake.at_ns, counters);
            }
        }
        for readings in by_thread.values_mut() {
            readings.sort_unstable_by_key(|&(at_ns, reading)| (at_ns, reading.run_delay_ns));
        }
        Self { by_thread }
    }

    /// `thread`'s wait for a CPU across the stretch from `from_ns` to `to_ns`, bounded by its
    /// latest reading at or before the stretch and its earliest at or after it. a reading's clock
    /// is taken before its counters, so one after the stretch can count a wait from between the
    /// two as the stretch's. that's at most a read's length, which no trace records.
    fn around(&self, thread: u32, (from_ns, to_ns): (u64, u64)) -> Option<crate::CpuWait> {
        let readings = self.by_thread.get(&Some(thread))?;
        let before = readings
            .partition_point(|&(at_ns, _)| at_ns <= from_ns)
            .checked_sub(1)?;
        let after = readings.partition_point(|&(at_ns, _)| at_ns < to_ns);
        crate::Bound::cpu_wait_across(readings[before], (from_ns, to_ns), *readings.get(after)?)
    }

    /// the counters of the worker that read `end` across a late stretch, from its latest
    /// reading at or before `allowed_ns`, when the stretch began, to `end`, read where it ended,
    /// at the step's start or its ask.
    fn across(&self, allowed_ns: u64, end: Result<Schedstat, Unread>) -> Counted {
        let end = match end {
            Ok(end) => end,
            Err(why) => return Counted::Unread(why),
        };
        let start = self.by_thread.get(&end.thread).and_then(|readings| {
            let after = readings.partition_point(|&(at_ns, _)| at_ns <= allowed_ns);
            after.checked_sub(1).map(|before| readings[before])
        });
        let Some((start_ns, start)) = start else {
            return Counted::Unread(Unread::NoReading);
        };
        if end.on_cpu_ns < start.on_cpu_ns || end.run_delay_ns < start.run_delay_ns {
            return Counted::Unread(Unread::Fell);
        }
        Counted::Read {
            start_ns,
            start,
            end,
        }
    }
}

/// each unit's spans of each step, which a release part way through one names. a release looks
/// among its own unit's few rather than every span of the build.
pub(crate) struct Covering<'a> {
    of: std::collections::HashMap<(Step, &'a str), Vec<(usize, &'a Span)>>,
}

impl<'a> Covering<'a> {
    pub(crate) fn new(spans: impl IntoIterator<Item = &'a Span>) -> Self {
        let mut of: std::collections::HashMap<(Step, &str), Vec<(usize, &Span)>> =
            std::collections::HashMap::new();
        for (index, span) in spans.into_iter().enumerate() {
            if let Some(unit) = span.unit() {
                of.entry((span.step(), unit.as_str()))
                    .or_default()
                    .push((index, span));
            }
        }
        Self { of }
    }

    /// the span of `step` for `unit` that `at_ns` falls in, by its place among the spans. it falls
    /// after its start, since the step had to start before it said anything, and no later than its
    /// end.
    /// a span can't cover a release at its own start, so following releases part way never
    /// comes back to a span.
    pub(crate) fn covering(&self, step: Step, unit: &Text, at_ns: u64) -> Option<usize> {
        self.of
            .get(&(step, unit.as_str()))?
            .iter()
            .find(|(_, span)| span.start_ns() < at_ns && at_ns <= span.end_ns())
            .map(|(index, _)| *index)
    }
}

shikumi_contract::closed_set! {
    /// what a holder of a bounded resource was doing at an instant, which a step queued for the
    /// resource waited behind. a holder doing more than one at once counts as the first of them
    /// in this list's order, so each instant of a holder's is one activity.
    Activity {
        Tool = "tool": "the holder's tool, such as rustc, running",
        Program = "program": "the holder's compile or link program working around its tool",
        Setup = "setup": "setting up the holder's sandbox and starting its process",
        FileWork = "file-work": "Shikumi's own file work: its state, sources, outputs on disk and incremental sessions",
        Daemon = "daemon": "the daemon's work Shikumi waits on",
        Compute = "compute": "Shikumi's own work in memory, and asking a backend's tools what to build",
        Dispatch = "dispatch": "the data-parallel pool handing out work: on a thread, from a group's submit to its first item there, and between its items",
        Idle = "idle": "held with nothing of the holder's running",
    }
}

impl Activity {
    /// what a span of `step` is, for a unit's span or, with `build`, one of the whole build's. a
    /// compile or link counts as its program's here, its tool's run being the unit's apart. a
    /// unit's output-add in the owned sandbox reads its output on disk, while the build's sends
    /// outputs to the daemon.
    pub(crate) fn of(step: Step, build: bool) -> Self {
        match step {
            // `nix-store --load-db` is a program the registry runs, as a compile is a build's.
            Step::Compile | Step::Link | Step::KeyedRegister | Step::EvaluationStore => {
                Self::Program
            }
            Step::ProcessStart | Step::SandboxSetup | Step::RunSetup | Step::OwnerStart => {
                Self::Setup
            }
            Step::State
            | Step::ClientConfiguration
            | Step::SourceScan
            | Step::KeyedStage
            | Step::KeyedPlace
            | Step::TwinMirror
            | Step::Unpack
            | Step::CacheUpkeep
            | Step::MemorySweep
            | Step::Landing
            | Step::CacheSweep
            | Step::Eviction
            | Step::IncrementalState
            | Step::SeedWait
            | Step::KeepWalk
            | Step::KeepHash
            | Step::KeepQueue
            | Step::KeepLock
            | Step::KeepGroup
            | Step::KeepRecord
            | Step::KeepCommit
            | Step::KeepCheckpoint
            | Step::KeepSync
            | Step::Checkpoint
            | Step::KeepWriteback
            | Step::KeepMark
            | Step::SetAside
            | Step::ProjectModel
            | Step::CallerVariables
            | Step::Naming
            | Step::Install
            | Step::DaemonRead
            | Step::RootingFiles => Self::FileWork,
            Step::OutputAdd if build => Self::Daemon,
            Step::OutputAdd => Self::FileWork,
            Step::Connect
            | Step::SourceAdd
            | Step::ValidityQuery
            | Step::Hold
            | Step::DrvWrite
            | Step::Build
            | Step::Readdress
            | Step::Rooting
            | Step::Substitution
            | Step::GarbageCollection => Self::Daemon,
            Step::Evaluation
            | Step::RealLocation
            | Step::Planning
            | Step::DrvSynthesis
            | Step::ReadsKey
            | Step::Results => Self::Compute,
        }
    }

    const COUNT: usize = Self::ALL.len();
}

/// what a stretch of a build's critical path was spent on.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Critical {
    /// before the build's trace started: the command starting up, which no step of its trace
    /// covers.
    Startup,
    /// a step's own run. for a compile or a link whose program said when its tool ran, it's the
    /// program's work around the tool.
    Step { step: Step },
    /// the tool a compile or link runs, such as rustc, from its start to its exit as its program
    /// said. it's the only time on the path nothing Shikumi does around it can make shorter.
    Tool { step: Step },
    /// a compile or link whose program didn't say when its tool ran, so its time can't be told
    /// apart into the tool's and the program's.
    Untimed { step: Step },
    /// a bounded resource that was full, by what its holders were doing. each instant of the wait
    /// is shared evenly among the holders then, and each holder's share goes to its activity.
    Held {
        resource: Resource,
        activity: Activity,
    },
    /// a bounded resource that was full, at instants no holder the trace records accounts for:
    /// the part of a wait [`Critical::Held`] can't attribute.
    Queued { resource: Resource },
    /// after what released a step, or one of its waits for a resource was granted, before it asked
    /// for the next resource it waited on. no queue holds that time, so it isn't any resource's.
    Unasked,
    /// between what released a step and its start, within [`SCHEDULING_BOUND_NS`]: the runtime
    /// getting from one step to the next.
    Between,
    /// between what released a step and its start, past [`SCHEDULING_BOUND_NS`], where a wait line
    /// of the step's task, or of a task it awaited, covers it, or a busy or held line of any. it
    /// counts as the wait the line names.
    Waited { on: WaitKind },
    /// between what released a step and its start, past [`SCHEDULING_BOUND_NS`], where a busy
    /// poll's line covers it past what its readings show its own work ran. its worker ran it or
    /// was off its CPU, and the trace can't say which, so it's never the poll's own work.
    Polled,
    /// between what released a step and its start, past [`SCHEDULING_BOUND_NS`]: a wait its trace
    /// doesn't say.
    Unrecorded,
    /// after the build's last step ended, until the build did, for a build whose trace's writing
    /// wasn't timed.
    Ended,
    /// after the build's last step ended, until its trace was written: the command finishing and
    /// writing its own trace, which it does before it returns.
    Written,
    /// after the build's trace was written, until the command's last output: its report.
    Report,
    /// after the build's last output, or its trace's writing where its output wasn't timed, until
    /// its command ended: its teardown and its process's exit.
    Exit,
}

/// when the end of a build happened, from the build's start as its wall time is, where the
/// harness timing it could tell: its trace's writing and its last output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tail {
    pub written_ns: Option<u64>,
    pub said_ns: Option<u64>,
}

impl Critical {
    /// whether the time is a tool's own, the compiler's, the linker's or a build script's, which
    /// nothing Shikumi does around them can make shorter. that's the floor a build's wall time is
    /// held to. a compile's span counts only for the part its tool ran.
    pub fn floor(self) -> bool {
        matches!(self, Self::Tool { .. })
    }

    /// what a step's run on the path counts as, in the stretch from `from` to `to` of a run of
    /// `step` whose unit's tool ran over `tool`, if its program said. a compile's or a link's is
    /// split into its tool's part and the rest, and any other step's counts whole.
    fn split(step: Step, tool: Option<Interval>, from: u64, to: u64) -> [(Self, u64); 2] {
        let whole = to.saturating_sub(from);
        if !matches!(step, Step::Compile | Step::Link) {
            return [(Self::Step { step }, whole), (Self::Step { step }, 0)];
        }
        match tool {
            Some(tool) => {
                let ran = to.min(tool.end_ns).saturating_sub(from.max(tool.start_ns));
                [
                    (Self::Tool { step }, ran),
                    (Self::Step { step }, whole - ran),
                ]
            }
            None => [(Self::Untimed { step }, whole), (Self::Untimed { step }, 0)],
        }
    }

    /// what a placed piece of a gap counts as: a wait line's wait, a busy poll's part past its own
    /// work as polled, a job's wait for a pool thread as its job's, another program's work as its
    /// step, and what nothing covers unrecorded.
    fn placed(cause: crate::Cause) -> Self {
        match cause {
            crate::Cause::Wait { kind, .. } => Self::Waited { on: kind },
            crate::Cause::Polled { .. } => Self::Polled,
            crate::Cause::Hop { .. } => Self::Waited { on: WaitKind::Job },
            crate::Cause::Program { step, .. } => Self::Step { step },
            crate::Cause::Unaccounted => Self::Unrecorded,
        }
    }

    /// whether the time is a finding. it is when it's neither the floor nor a full resource, so
    /// Shikumi added it and can take it away.
    pub fn finding(self) -> bool {
        !self.floor() && !matches!(self, Self::Held { .. } | Self::Queued { .. })
    }
}

/// a build's critical path, summed by what each stretch was spent on, in [`Critical`]'s order.
/// docs/architecture/scheduling.md, under The critical path, says what each stretch counts as.
///
/// - `before_ns` runs from the build's start to its trace's.
/// - the path runs from the span that ended last back through whatever released each span last.
/// - what's left of the build after it runs until `wall_ns`, the build's whole time. with `tail`,
///   it's told apart into the trace's writing, the report and the command's exit.
///
/// a compile or link counts its tool's run, by `units`' lines, apart from the rest. a wait for a
/// full resource counts as what its holders, by `units`' holds and the holds `spans`' queues name,
/// were doing over it. a gap past the late bound before a step's start goes to what `waits` and
/// other programs' spans cover over it, placed as a late step's stretch is. the stretches sum to
/// `wall_ns`, or to the path's end if that's later.
pub fn critical(
    spans: &[Span],
    units: &[UnitLine],
    waits: &[WaitLine],
    before_ns: u64,
    wall_ns: u64,
    tail: Tail,
) -> Vec<(Critical, u64)> {
    let mut spent: std::collections::BTreeMap<Critical, u64> = std::collections::BTreeMap::new();
    let mut add = |on: Critical, ns: u64| {
        if ns > 0 {
            *spent.entry(on).or_default() += ns;
        }
    };
    add(Critical::Startup, before_ns);
    let traced_ns = wall_ns.saturating_sub(before_ns);
    let Some(last) = (0..spans.len()).max_by_key(|&index| spans[index].end_ns()) else {
        add(Critical::Ended, traced_ns);
        return spent.into_iter().collect();
    };
    let last_end = spans[last].end_ns().min(traced_ns);
    // each of the end's moments falls no earlier than the one before it: two clocks' readings
    // can put one out of order, and the stretches still sum to the build's time.
    let at = |ns: u64, from: u64| ns.saturating_sub(before_ns).clamp(from, traced_ns);
    match tail.written_ns {
        Some(written) => {
            let written = at(written, last_end);
            let said = tail.said_ns.map_or(written, |said| at(said, written));
            add(Critical::Written, written - last_end);
            add(Critical::Report, said - written);
            add(Critical::Exit, traced_ns - said);
        }
        None => add(Critical::Ended, traced_ns - last_end),
    }
    let tools: std::collections::HashMap<&str, Interval> = units
        .iter()
        .filter_map(|unit| Some((unit.unit.as_str(), unit.tool?)))
        .collect();
    let covering = crate::timeline::Covering::new(spans, waits);
    // each wait for a full resource on the path, attributed once the walk has found them all.
    let mut waits: Vec<Wait> = Vec::new();
    for leg in path(spans) {
        let span = &spans[leg.span];
        let tool = span
            .unit()
            .and_then(|unit| tools.get(unit.as_str()))
            .copied();
        for (on, ns) in Critical::split(span.step(), tool, span.start_ns(), leg.until_ns) {
            add(on, ns);
        }
        let mut allowed = leg.data_ns;
        for wait in leg.waits {
            add(Critical::Unasked, wait.from - allowed);
            allowed = wait.to;
            waits.push(wait);
        }
        let gap = span.start_ns().saturating_sub(allowed);
        if gap <= SCHEDULING_BOUND_NS {
            add(Critical::Between, gap);
        } else {
            // a gap past the bound goes to what the trace's lines say over it, as a late step's
            // stretch is placed, and only the rest is unrecorded.
            for (cause, ns) in covering.parts(
                leg.span,
                (span.unit(), span.task()),
                allowed,
                span.start_ns(),
            ) {
                add(Critical::placed(cause), ns);
            }
        }
        if leg.last {
            // a release that names no span, such as one part way through a step the trace
            // doesn't have, leaves what came before it unexplained.
            add(Critical::Unrecorded, leg.data_ns);
        }
    }
    Holders::new(spans, units, &tools).attribute(&mut waits, &mut add);
    spent.into_iter().collect()
}

/// one span on a build's critical path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leg {
    /// the span's index in the trace's spans.
    pub span: usize,
    /// where the path leaves the span. that's its end, or the moment the span after it on the path
    /// was released, if that's earlier.
    pub until_ns: u64,
    /// when the data that released the span last came, the start of the waits below.
    pub data_ns: u64,
    /// its waits for full resources, in the order it asked for them.
    pub waits: Vec<Wait>,
    /// whether the path ends here, at a release that names no span.
    pub last: bool,
}

/// a wait on the critical path for a full resource, from when the step asked for it, or its wait
/// before was granted if that's later, until the resource was granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    pub resource: Resource,
    pub from: u64,
    pub to: u64,
}

/// `spans`' critical path, walked back from the span that ended last through whatever released
/// each span last. that's the data that came last, and the span it leads back to, an earlier one
/// or one that started earlier, so the walk ends. a step's queues are each charged as
/// docs/architecture/scheduling.md says, under The critical path. the legs come back from the
/// path's end to its start.
pub fn path(spans: &[Span]) -> Vec<Leg> {
    let Some(last) = (0..spans.len()).max_by_key(|&index| spans[index].end_ns()) else {
        return Vec::new();
    };
    let covering = Covering::new(spans);
    let mut legs = Vec::new();
    let (mut at, mut until) = (last, spans[last].end_ns());
    loop {
        let span = &spans[at];
        let mut data: (u64, Option<usize>) = (0, None);
        let mut queued: Vec<(u64, u64, Resource)> = Vec::new();
        for release in span.released() {
            let (time, next) = match *release {
                Release::Start => (0, None),
                Release::After { span } => (spans[span.index()].end_ns(), Some(span.index())),
                Release::Partway {
                    step,
                    ref unit,
                    at_ns,
                } => (at_ns, covering.covering(step, unit, at_ns)),
                Release::Queued {
                    resource,
                    asked_ns,
                    granted_ns,
                    ..
                } => {
                    queued.push((asked_ns, granted_ns, resource));
                    continue;
                }
                // a holder is attributed apart, by `Holders`. it releases nothing.
                Release::HeldBy { .. } => continue,
            };
            if time > data.0 || data.1.is_none() && next.is_some() && time == data.0 {
                data = (time, next);
            }
        }
        queued.sort_unstable();
        let mut allowed = data.0;
        let mut waits = Vec::new();
        for (asked, granted, resource) in queued {
            if granted <= allowed {
                continue;
            }
            waits.push(Wait {
                resource,
                from: asked.max(allowed),
                to: granted,
            });
            allowed = granted;
        }
        legs.push(Leg {
            span: at,
            until_ns: until.min(span.end_ns()),
            data_ns: data.0,
            waits,
            last: data.1.is_none(),
        });
        match data.1 {
            Some(next) => (at, until) = (next, data.0),
            None => return legs,
        }
    }
}

/// who held a resource over one of its holds.
#[derive(Clone, Copy)]
enum Holder<'a> {
    /// a unit, by its line's holds, doing whatever its spans and its tool were.
    Unit(&'a str),
    /// one step, by a queue's [`Release::HeldBy`], doing that step.
    Step(&'a Span),
}

/// who held each resource when, and what each holder was doing, for attributing the path's waits.
struct Holders<'a> {
    /// each resource's holds, by when they started: the holder, start and end.
    holds: std::collections::HashMap<Resource, Vec<(Holder<'a>, u64, u64)>>,
    /// each unit's spans.
    spans: std::collections::HashMap<&'a str, Vec<&'a Span>>,
    /// the whole build's spans, by when they started.
    build: Vec<&'a Span>,
    /// each of the data-parallel pool's threads' holds, by when they started, which never overlap.
    threads: std::collections::HashMap<u32, Vec<(u64, u64)>>,
    tools: &'a std::collections::HashMap<&'a str, Interval>,
}

impl<'a> Holders<'a> {
    fn new(
        spans: &'a [Span],
        units: &'a [UnitLine],
        tools: &'a std::collections::HashMap<&'a str, Interval>,
    ) -> Self {
        let mut holds: std::collections::HashMap<Resource, Vec<(Holder, u64, u64)>> =
            std::collections::HashMap::new();
        let mut threads: std::collections::HashMap<u32, Vec<(u64, u64)>> =
            std::collections::HashMap::new();
        for unit in units {
            for hold in &unit.holds {
                holds.entry(hold.resource).or_default().push((
                    Holder::Unit(unit.unit.as_str()),
                    hold.start_ns,
                    hold.end_ns,
                ));
                if let (Resource::Core, Some(thread)) = (hold.resource, hold.thread) {
                    threads
                        .entry(thread)
                        .or_default()
                        .push((hold.start_ns, hold.end_ns));
                }
            }
        }
        // a hold is a fact about its resource, so it accounts for every wait over it, not only the
        // queue that named it. a waiter's own holder may cover only the end of its wait. several
        // queues can name one hold, so each is counted once.
        let mut named = std::collections::HashSet::new();
        for span in spans {
            for release in span.released() {
                if let Release::HeldBy {
                    resource,
                    span: by,
                    start_ns,
                    end_ns,
                } = *release
                    && let Some(holder) = spans.get(by.index())
                    && named.insert((resource, by, start_ns, end_ns))
                {
                    holds.entry(resource).or_default().push((
                        Holder::Step(holder),
                        start_ns,
                        end_ns,
                    ));
                }
            }
        }
        for held in holds.values_mut() {
            held.sort_unstable_by_key(|&(_, start, _)| start);
        }
        for held in threads.values_mut() {
            held.sort_unstable();
        }
        let mut of: std::collections::HashMap<&str, Vec<&Span>> = std::collections::HashMap::new();
        let mut build = Vec::new();
        for span in spans {
            match span.unit() {
                Some(unit) => of.entry(unit.as_str()).or_default().push(span),
                None => build.push(span),
            }
        }
        build.sort_unstable_by_key(|span| span.start_ns());
        Self {
            holds,
            spans: of,
            build,
            threads,
            tools,
        }
    }

    /// adds each of `waits`' time to what its resource's holders were doing over it, each instant
    /// shared evenly among the holders then, and what no holder accounts for to the resource's
    /// [`Critical::Queued`]. the path's waits never overlap, so taking them in time order lets
    /// each resource's holds be walked once.
    fn attribute(&self, waits: &mut [Wait], add: &mut impl FnMut(Critical, u64)) {
        waits.sort_unstable_by_key(|wait| wait.from);
        let mut next: std::collections::HashMap<Resource, usize> = std::collections::HashMap::new();
        let mut active: std::collections::HashMap<Resource, Vec<(Holder, u64, u64)>> =
            std::collections::HashMap::new();
        let none = Vec::new();
        for wait in waits.iter() {
            let held = self.holds.get(&wait.resource).unwrap_or(&none);
            let from = next.entry(wait.resource).or_default();
            let active = active.entry(wait.resource).or_default();
            while *from < held.len() && held[*from].1 < wait.to {
                active.push(held[*from]);
                *from += 1;
            }
            active.retain(|&(_, _, end)| end > wait.from);
            // when each holder starts and stops each activity over the wait.
            let mut changes: Vec<(u64, Activity, i32)> = Vec::new();
            for &(holder, start, end) in active.iter() {
                let (start, end) = (start.max(wait.from), end.min(wait.to));
                if start >= end {
                    continue;
                }
                match holder {
                    Holder::Unit(unit) => {
                        let spans = self.spans.get(unit).map_or(&[][..], Vec::as_slice);
                        let tool = self.tools.get(unit).copied();
                        timeline(spans, tool, false, start, end, &mut changes);
                    }
                    Holder::Step(span) => {
                        let tool = span
                            .unit()
                            .and_then(|unit| self.tools.get(unit.as_str()))
                            .copied();
                        let build = span.unit().is_none();
                        timeline(&[span], tool, build, start, end, &mut changes);
                    }
                }
            }
            // the build's quiet is held by its own steps as well as its units. whatever of the
            // build's work still runs once its units are done is what a step queued for it waits
            // behind, and the build holds it only while one of them runs.
            if wait.resource == Resource::Quiet {
                let end = self.build.partition_point(|span| span.start_ns() < wait.to);
                let running: Vec<&Span> = self.build[..end]
                    .iter()
                    .filter(|span| span.end_ns() > wait.from)
                    .copied()
                    .collect();
                timeline(&running, None, true, wait.from, wait.to, &mut changes);
            }
            // a thread of the pool between its items, or before its first since the group was
            // submitted, is the pool handing work out. the thread is the pool's, though no unit
            // holds it then.
            if wait.resource == Resource::Core {
                for held in self.threads.values() {
                    let first = held.partition_point(|&(_, end)| end <= wait.from);
                    let mut free = wait.from;
                    // after its last item over the wait, a thread is handing out work only if
                    // its next item is the waiter's, which starts on the reading that granted
                    // the wait. any other thread's time after its last item may be free, so it
                    // stays the remainder.
                    for &(start, end) in &held[first..] {
                        if start > wait.to {
                            break;
                        }
                        let to = start.min(wait.to);
                        if to > free {
                            changes.push((free, Activity::Dispatch, 1));
                            changes.push((to, Activity::Dispatch, -1));
                        }
                        if start >= wait.to {
                            break;
                        }
                        free = free.max(end);
                    }
                }
            }
            share(*wait, &mut changes, add);
        }
    }
}

/// pushes onto `changes` when a holder starts and stops each activity between `from` and `to`, by
/// `spans`, the holder's, and `tool`, its tool's run. a unit's instant with none of them running
/// is idle, while the whole build, with `build`, holds nothing then.
fn timeline(
    spans: &[&Span],
    tool: Option<Interval>,
    build: bool,
    from: u64,
    to: u64,
    changes: &mut Vec<(u64, Activity, i32)>,
) {
    // each activity's running count as its spans start and end.
    let mut edges: Vec<(u64, Activity, i32)> = Vec::new();
    for span in spans {
        let (start, end) = (span.start_ns().max(from), span.end_ns().min(to));
        if start < end {
            let activity = Activity::of(span.step(), build);
            edges.push((start, activity, 1));
            edges.push((end, activity, -1));
        }
    }
    if let Some(tool) = tool {
        let (start, end) = (tool.start_ns.max(from), tool.end_ns.min(to));
        if start < end {
            edges.push((start, Activity::Tool, 1));
            edges.push((end, Activity::Tool, -1));
        }
    }
    edges.sort_unstable_by_key(|&(at, _, _)| at);
    let mut running = [0i32; Activity::COUNT];
    let first = |running: &[i32; Activity::COUNT]| {
        Activity::ALL
            .iter()
            .copied()
            .find(|activity| running[activity.index()] > 0)
            .or((!build).then_some(Activity::Idle))
    };
    let mut doing = (!build).then_some(Activity::Idle);
    let mut since = from;
    let mut index = 0;
    while index < edges.len() {
        let at = edges[index].0;
        while index < edges.len() && edges[index].0 == at {
            running[edges[index].1.index()] += edges[index].2;
            index += 1;
        }
        let now = first(&running);
        if now != doing {
            if let Some(doing) = doing
                && at > since
            {
                changes.push((since, doing, 1));
                changes.push((at, doing, -1));
            }
            (doing, since) = (now, at);
        }
    }
    if let Some(doing) = doing
        && to > since
    {
        changes.push((since, doing, 1));
        changes.push((to, doing, -1));
    }
}

/// adds `wait`'s time, by `changes` to what its holders were doing, to each activity. an instant
/// with holders is shared evenly among them, rounded to whole nanoseconds so the parts of each
/// stretch between changes sum to it. an instant with none is the resource's remainder.
fn share(wait: Wait, changes: &mut [(u64, Activity, i32)], add: &mut impl FnMut(Critical, u64)) {
    changes.sort_unstable_by_key(|&(at, _, _)| at);
    let mut doing = [0i32; Activity::COUNT];
    let mut held = [0u64; Activity::COUNT];
    let mut unheld = 0;
    let mut since = wait.from;
    let mut index = 0;
    loop {
        let at = changes.get(index).map_or(wait.to, |&(at, _, _)| at);
        let ns = at - since;
        let holders: u64 = doing.iter().map(|&count| count as u64).sum();
        if ns > 0 {
            if holders == 0 {
                unheld += ns;
            } else {
                // whole shares first, then the nanoseconds left over, one each, to the
                // activities whose shares lost the most to rounding, in the list's order on a tie.
                let mut parts = [0u64; Activity::COUNT];
                let mut lost = [0u64; Activity::COUNT];
                for activity in Activity::ALL {
                    let whole = u128::from(ns) * doing[activity.index()] as u128;
                    parts[activity.index()] = (whole / u128::from(holders)) as u64;
                    lost[activity.index()] = (whole % u128::from(holders)) as u64;
                }
                let mut left = ns - parts.iter().sum::<u64>();
                let mut order: Vec<usize> = (0..Activity::COUNT).collect();
                order.sort_by_key(|&index| std::cmp::Reverse(lost[index]));
                for index in order {
                    if left == 0 {
                        break;
                    }
                    if lost[index] > 0 {
                        parts[index] += 1;
                        left -= 1;
                    }
                }
                for (total, part) in held.iter_mut().zip(parts) {
                    *total += part;
                }
            }
        }
        if index == changes.len() {
            break;
        }
        while index < changes.len() && changes[index].0 == at {
            doing[changes[index].1.index()] += changes[index].2;
            index += 1;
        }
        since = at;
    }
    for activity in Activity::ALL {
        add(
            Critical::Held {
                resource: wait.resource,
                activity: *activity,
            },
            held[activity.index()],
        );
    }
    add(
        Critical::Queued {
            resource: wait.resource,
        },
        unheld,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(start: u64, end: u64, released: Vec<Release>) -> Span {
        Span::new(Step::Compile, None, start, end, released).unwrap()
    }

    const MS: u64 = 1_000_000;

    /// a unit's line, with its tool's run and its holds, in milliseconds for the holds.
    fn line(name: &str, tool: Option<Interval>, holds: Vec<(Resource, u64, u64)>) -> UnitLine {
        UnitLine {
            tool,
            holds: holds
                .into_iter()
                .map(|(resource, start, end)| crate::Hold {
                    resource,
                    start_ns: start * MS,
                    end_ns: end * MS,
                    thread: None,
                })
                .collect(),
            ..UnitLine::of(Text::new(name).unwrap(), crate::Outcome::Reused)
        }
    }

    fn of(step: Step, unit: Option<&str>, start: u64, end: u64, released: Vec<Release>) -> Span {
        Span::new(
            step,
            unit.map(|unit| Text::new(unit).unwrap()),
            start * MS,
            end * MS,
            released,
        )
        .unwrap()
    }

    fn ran(start: u64, end: u64) -> Option<Interval> {
        Some(Interval {
            start_ns: start * MS,
            end_ns: end * MS,
        })
    }

    fn queued(resource: Resource, asked: u64, granted: u64) -> Release {
        Release::Queued {
            resource,
            asked_ns: asked * MS,
            granted_ns: granted * MS,
            asked_runtime_thread: None,
            granted_runtime_thread: None,
        }
    }

    fn spent(path: &[(Critical, u64)], on: Critical) -> u64 {
        path.iter()
            .find(|(found, _)| *found == on)
            .map_or(0, |(_, ns)| *ns)
    }

    fn held(resource: Resource, activity: Activity) -> Critical {
        Critical::Held { resource, activity }
    }

    /// the path's sum, which is the build's whole time.
    fn sum(path: &[(Critical, u64)]) -> u64 {
        path.iter().map(|(_, ns)| ns).sum()
    }

    // a unit waiting for a build slot while another unit's compile held it waited behind that
    // compile: its tool's run where rustc ran, and its program's work around it the rest.
    #[test]
    fn a_wait_for_a_slot_a_compiling_unit_held_is_its_tool_s_time() {
        let spans = [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::Compile,
                Some("a"),
                10,
                100,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::Compile,
                Some("b"),
                100,
                120,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(Resource::BuildSlot, 10, 100),
                ],
            ),
        ];
        let units = [
            line("a", ran(20, 95), vec![(Resource::BuildSlot, 10, 100)]),
            line("b", None, vec![(Resource::BuildSlot, 100, 120)]),
        ];
        let path = critical(&spans, &units, &[], 0, 120 * MS, Tail::default());
        let slot = |activity| spent(&path, held(Resource::BuildSlot, activity));
        assert_eq!(slot(Activity::Tool), 75 * MS);
        assert_eq!(slot(Activity::Program), 15 * MS);
        assert_eq!(
            spent(
                &path,
                Critical::Queued {
                    resource: Resource::BuildSlot
                }
            ),
            0
        );
        assert_eq!(sum(&path), 120 * MS);
    }

    // a slot held while its unit's sandbox is set up, or after its process ended with nothing of
    // its unit's running, holds no core: the wait behind it is that setup, and that idle time,
    // not a compiler's.
    #[test]
    fn a_wait_for_a_slot_held_without_a_compiler_is_what_its_holder_did() {
        let spans = [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::SandboxSetup,
                Some("a"),
                10,
                60,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::Compile,
                Some("a"),
                60,
                100,
                vec![Release::After { span: SpanId(1) }],
            ),
            of(
                Step::Compile,
                Some("b"),
                110,
                120,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(Resource::BuildSlot, 10, 110),
                ],
            ),
        ];
        let units = [line(
            "a",
            ran(60, 100),
            vec![(Resource::BuildSlot, 10, 110)],
        )];
        let path = critical(&spans, &units, &[], 0, 120 * MS, Tail::default());
        let slot = |activity| spent(&path, held(Resource::BuildSlot, activity));
        assert_eq!(slot(Activity::Setup), 50 * MS);
        assert_eq!(slot(Activity::Tool), 40 * MS);
        assert_eq!(slot(Activity::Idle), 10 * MS);
        assert_eq!(sum(&path), 120 * MS);
    }

    // a step that starts 20 ms after what released it, while a job its task started ran for 16
    // ms of that gap, spent those 16 on the job. only the 4 no wait line covers are unrecorded.
    #[test]
    fn a_gap_a_job_covers_is_the_job_s_not_unrecorded() {
        let spans = [
            span(0, 10 * MS, vec![Release::Start]).with_task(Some(1)),
            span(30 * MS, 40 * MS, vec![Release::After { span: SpanId(0) }]).with_task(Some(1)),
        ];
        let job = crate::WaitLine::new(WaitKind::Job, None, None, (12 * MS, 12 * MS, 28 * MS))
            .unwrap()
            .with_task(Some(1));
        let path = critical(&spans, &[], &[job], 0, 40 * MS, Tail::default());
        assert_eq!(
            spent(&path, Critical::Waited { on: WaitKind::Job }),
            16 * MS
        );
        assert_eq!(spent(&path, Critical::Unrecorded), 4 * MS);
        assert_eq!(sum(&path), 40 * MS);
    }

    // a step that starts 20 ms after what released it, while a busy poll covered 16 ms of that
    // gap and its readings show its own work ran 6 of them. those 6 are the poll's own work, and
    // the other 10, which it ran or spent off its CPU, come back under their own name, never as
    // its work.
    #[test]
    fn a_gap_a_busy_poll_covers_past_its_own_work_is_polled_not_its_work() {
        let spans = [
            span(0, 10 * MS, vec![Release::Start]).with_task(Some(1)),
            span(30 * MS, 40 * MS, vec![Release::After { span: SpanId(0) }]).with_task(Some(1)),
        ];
        let busy = crate::WaitLine::new(WaitKind::Busy, None, None, (12 * MS, 12 * MS, 28 * MS))
            .unwrap()
            .with_task(Some(2))
            .with_on_cpu(crate::OnCpu::new(6 * MS, 16 * MS))
            .unwrap();
        let path = critical(&spans, &[], &[busy], 0, 40 * MS, Tail::default());
        assert_eq!(
            spent(&path, Critical::Waited { on: WaitKind::Busy }),
            6 * MS
        );
        assert_eq!(spent(&path, Critical::Polled), 10 * MS);
        assert_eq!(spent(&path, Critical::Unrecorded), 4 * MS);
        assert_eq!(sum(&path), 40 * MS);
    }

    // a unit takes admission, then its unit-work place, so one span's releases queue for both.
    // each queue is charged from its own ask to its grant, never the whole wait to the one
    // granted last.
    #[test]
    fn each_queued_release_of_a_span_is_charged_from_its_own_ask() {
        let spans = planted_asks();
        let path = critical(&spans, &[], &[], 0, 90 * MS, Tail::default());
        let queued = |resource| spent(&path, Critical::Queued { resource });
        assert_eq!(queued(Resource::Admission), 30 * MS);
        assert_eq!(queued(Resource::UnitWork), 10 * MS);
        assert_eq!(queued(Resource::BuildSlot), 15 * MS);
        assert_eq!(sum(&path), 90 * MS);
    }

    // a step released before it asks for a resource spends that time in no queue, so the time
    // goes to neither the resource asked for next nor the one granted before.
    #[test]
    fn the_time_before_a_step_s_ask_is_unasked() {
        let spans = planted_asks();
        let path = critical(&spans, &[], &[], 0, 90 * MS, Tail::default());
        assert_eq!(spent(&path, Critical::Unasked), 5 * MS);
        assert_eq!(sum(&path), 90 * MS);
    }

    /// a planning span, a unit's setup that asked for admission at its release and for its
    /// unit-work place once admitted, and its compile, released by the setup's end, that asked for
    /// a build slot 5 ms after it. no unit holds anything, so each wait is its queue's remainder.
    fn planted_asks() -> [Span; 3] {
        [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::SandboxSetup,
                Some("u"),
                50,
                60,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(Resource::Admission, 10, 40),
                    queued(Resource::UnitWork, 40, 50),
                ],
            ),
            of(
                Step::Compile,
                Some("u"),
                80,
                90,
                vec![
                    Release::After { span: SpanId(1) },
                    queued(Resource::BuildSlot, 65, 80),
                ],
            ),
        ]
    }

    // two holders at once share each instant evenly, and an instant no hold covers is the
    // resource's remainder. the parts still sum to the wait, and the path to the build's time.
    #[test]
    fn holders_at_once_share_the_wait_and_what_none_holds_is_the_remainder() {
        let spans = [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::Compile,
                Some("a"),
                10,
                50,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::SandboxSetup,
                Some("b"),
                10,
                40,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::Compile,
                Some("c"),
                61,
                70,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(Resource::UnitWork, 10, 61),
                ],
            ),
        ];
        let units = [
            line("a", ran(10, 50), vec![(Resource::UnitWork, 10, 50)]),
            line("b", None, vec![(Resource::UnitWork, 10, 40)]),
        ];
        let path = critical(&spans, &units, &[], 0, 70 * MS, Tail::default());
        let room = |activity| spent(&path, held(Resource::UnitWork, activity));
        // 10-40 ms shared by a's rustc and b's setup, 40-50 ms a's rustc alone, 50-61 ms nobody's.
        assert_eq!(room(Activity::Tool), 25 * MS);
        assert_eq!(room(Activity::Setup), 15 * MS);
        assert_eq!(
            spent(
                &path,
                Critical::Queued {
                    resource: Resource::UnitWork
                }
            ),
            11 * MS
        );
        assert_eq!(sum(&path), 70 * MS);
    }

    fn held_by(resource: Resource, span: u32, start: u64, end: u64) -> Release {
        Release::HeldBy {
            resource,
            span: SpanId(span),
            start_ns: start * MS,
            end_ns: end * MS,
        }
    }

    /// the build's record writes, each queued for the write lock behind the one before. the last
    /// asks at 20 ms and waits until 70 ms, behind its own holder from 40 ms and, before that,
    /// behind the hold its holder waited for, which ends at 35 ms.
    fn queued_writes() -> Vec<Span> {
        let lock = Resource::WriteLock;
        vec![
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::State,
                None,
                10,
                35,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::State,
                None,
                40,
                70,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(lock, 10, 40),
                    held_by(lock, 1, 10, 35),
                ],
            ),
            of(
                Step::State,
                None,
                70,
                80,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(lock, 20, 70),
                    held_by(lock, 2, 40, 70),
                ],
            ),
        ]
    }

    // a queue whose holder its trace names waited behind what that holder did, and behind the
    // holds its holder waited for in turn. only the instants no named hold covers stay the
    // resource's remainder.
    #[test]
    fn a_wait_behind_a_named_holder_is_what_the_holder_did() {
        let path = critical(&queued_writes(), &[], &[], 0, 80 * MS, Tail::default());
        let lock = Resource::WriteLock;
        assert_eq!(spent(&path, held(lock, Activity::FileWork)), 45 * MS);
        assert_eq!(spent(&path, Critical::Queued { resource: lock }), 5 * MS);
        assert_eq!(spent(&path, Critical::Unasked), 10 * MS);
        assert_eq!(sum(&path), 80 * MS);
    }

    // queues behind one hold all name it, and it's still one holder. a unit compiling while it
    // holds the lock beside it shares the instants evenly with it, not a third to two.
    #[test]
    fn a_hold_several_queues_name_is_one_holder() {
        let lock = Resource::WriteLock;
        let mut spans = queued_writes();
        spans.push(of(
            Step::State,
            None,
            75,
            80,
            vec![
                Release::After { span: SpanId(0) },
                queued(lock, 30, 75),
                held_by(lock, 2, 40, 70),
            ],
        ));
        let units = [line("a", ran(40, 70), vec![(lock, 40, 70)])];
        let path = critical(&spans, &units, &[], 0, 80 * MS, Tail::default());
        // 30-35 ms the first write's alone, 40-70 ms shared by the second write and a's rustc.
        assert_eq!(spent(&path, held(lock, Activity::Tool)), 15 * MS);
        assert_eq!(spent(&path, held(lock, Activity::FileWork)), 20 * MS);
        assert_eq!(sum(&path), 80 * MS);
    }

    // a share that isn't a whole nanosecond is rounded so the wait's parts still sum to it.
    #[test]
    fn shares_of_an_odd_wait_sum_to_it() {
        let spans = [
            Span::new(Step::Planning, None, 0, 10, vec![Release::Start]).unwrap(),
            Span::new(
                Step::Compile,
                Some(Text::new("d").unwrap()),
                17,
                20,
                vec![
                    Release::After { span: SpanId(0) },
                    Release::Queued {
                        resource: Resource::Core,
                        asked_ns: 10,
                        granted_ns: 17,
                        asked_runtime_thread: None,
                        granted_runtime_thread: None,
                    },
                ],
            )
            .unwrap(),
        ];
        let hold = |name: &str, tool| UnitLine {
            tool,
            holds: vec![crate::Hold {
                resource: Resource::Core,
                start_ns: 10,
                end_ns: 17,
                thread: None,
            }],
            ..UnitLine::of(Text::new(name).unwrap(), crate::Outcome::Reused)
        };
        let units = [
            hold(
                "a",
                Some(Interval {
                    start_ns: 0,
                    end_ns: 30,
                }),
            ),
            hold("b", None),
            hold("c", None),
        ];
        let path = critical(&spans, &units, &[], 0, 20, Tail::default());
        let core = |activity| spent(&path, held(Resource::Core, activity));
        assert_eq!(core(Activity::Tool) + core(Activity::Idle), 7);
        assert!(core(Activity::Tool).abs_diff(7 / 3) <= 1);
        assert_eq!(sum(&path), 20);
    }

    // a wait for the pool's threads with no unit's work on one of them is the pool handing work
    // out: from the group's submit to a thread's first item, between its items, and on the
    // waiter's own thread until the waiter starts. a thread whose next item comes after the wait
    // may have been free since its last, so that time isn't the pool's.
    #[test]
    fn a_pool_thread_between_its_items_is_the_pool_dispatching() {
        let spans = [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::DrvSynthesis,
                Some("a"),
                12,
                20,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::DrvSynthesis,
                Some("b"),
                23,
                30,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::DrvSynthesis,
                Some("c"),
                32,
                40,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(Resource::Core, 10, 32),
                ],
            ),
            of(
                Step::DrvSynthesis,
                Some("d"),
                12,
                15,
                vec![Release::After { span: SpanId(0) }],
            ),
        ];
        let on = |name: &str, thread: u32, start: u64, end: u64| UnitLine {
            holds: vec![crate::Hold {
                resource: Resource::Core,
                start_ns: start * MS,
                end_ns: end * MS,
                thread: Some(thread),
            }],
            ..line(name, None, Vec::new())
        };
        let units = [
            on("a", 0, 12, 20),
            on("b", 0, 23, 30),
            on("c", 0, 32, 40),
            on("d", 1, 12, 15),
            on("e", 1, 50, 60),
        ];
        let path = critical(&spans, &units, &[], 0, 40 * MS, Tail::default());
        let core = |activity| spent(&path, held(Resource::Core, activity));
        // 10-12 ms before a and d on both threads, shared; 20-23 ms between a and b, and 30-32 ms
        // between b and c, the waiter: dispatch. after d, its thread's next item is e, after the
        // wait, so 15-32 ms on it is no one's.
        assert_eq!(core(Activity::Dispatch), 7 * MS);
        assert_eq!(core(Activity::Compute), 15 * MS);
        assert_eq!(
            spent(
                &path,
                Critical::Queued {
                    resource: Resource::Core
                }
            ),
            0
        );
        assert_eq!(sum(&path), 40 * MS);
    }

    // the build's quiet is held by its units until each is done, and by the build's own steps
    // that still run once they are. a wait for it is what each did, and only what neither holds
    // is the remainder.
    #[test]
    fn a_wait_for_quiet_is_what_the_units_and_the_build_s_own_steps_did() {
        let spans = [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::Compile,
                Some("a"),
                10,
                50,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::Hold,
                None,
                40,
                70,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::IncrementalState,
                Some("b"),
                75,
                80,
                vec![
                    Release::After { span: SpanId(0) },
                    queued(Resource::Quiet, 10, 75),
                ],
            ),
        ];
        let units = [line("a", ran(10, 50), vec![(Resource::Quiet, 10, 50)])];
        let path = critical(&spans, &units, &[], 0, 80 * MS, Tail::default());
        let quiet = |activity| spent(&path, held(Resource::Quiet, activity));
        // 10-40 ms a's rustc, 40-50 ms shared with the build's hold, 50-70 ms the hold alone.
        assert_eq!(quiet(Activity::Tool), 35 * MS);
        assert_eq!(quiet(Activity::Daemon), 25 * MS);
        assert_eq!(quiet(Activity::Idle), 0);
        assert_eq!(
            spent(
                &path,
                Critical::Queued {
                    resource: Resource::Quiet
                }
            ),
            5 * MS
        );
        assert_eq!(sum(&path), 80 * MS);
    }

    // a unit joins the chain of every library below it, which overlap. each reason is kept once,
    // in the order it was first given, whatever chain gave it.
    #[test]
    fn joining_many_chains_keeps_each_reason_once_in_order() {
        let after = |index| Release::After {
            span: SpanId(index),
        };
        let mut chain = Chain::of(vec![after(0)]);
        let inputs = [
            Chain::of(vec![after(1), after(0)]),
            Chain::of(vec![after(2), after(1)]),
            Chain::start(),
        ];
        chain.join_all(&inputs);
        assert_eq!(
            chain.released(),
            &[after(0), after(1), after(2), Release::Start]
        );
    }

    // the planted wait. a step that needs nothing but the command's start, joined behind an
    // unrelated one, is caught. a step that started when its data and its slot allowed isn't.
    #[test]
    fn a_step_held_by_something_it_didnt_record_is_late() {
        let ms = 1_000_000;
        let unrelated = span(0, 40 * ms, vec![Release::Start]);
        let joined = span(40 * ms, 41 * ms, vec![Release::Start]);
        let found = late(&[unrelated.clone(), joined], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].span, SpanId(1));
        assert_eq!(found[0].what, Lateness::Started);
        let after = span(40 * ms, 41 * ms, vec![Release::After { span: SpanId(0) }]);
        let queued = span(
            50 * ms,
            51 * ms,
            vec![
                Release::After { span: SpanId(0) },
                Release::Queued {
                    resource: Resource::BuildSlot,
                    asked_ns: 40 * ms,
                    granted_ns: 50 * ms,
                    asked_runtime_thread: None,
                    granted_runtime_thread: None,
                },
            ],
        );
        assert_eq!(late(&[unrelated, after, queued], &[]), Vec::new());
    }

    #[test]
    fn a_step_that_asked_for_a_resource_late_is_late() {
        let ms = 1_000_000;
        let data = span(0, ms, vec![Release::Start]);
        let asked_late = span(
            30 * ms,
            31 * ms,
            vec![
                Release::After { span: SpanId(0) },
                Release::Queued {
                    resource: Resource::Connection,
                    asked_ns: 29 * ms,
                    granted_ns: 30 * ms,
                    asked_runtime_thread: None,
                    granted_runtime_thread: None,
                },
            ],
        );
        let found = late(&[data, asked_late], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].what, Lateness::Asked);
    }

    // two steps of a unit that name the same ask, as a unit's validity query and its sandbox's
    // setup both release on its admission, are one late ask, not two.
    #[test]
    fn a_late_ask_two_steps_name_is_one_late_ask() {
        let ms = 1_000_000;
        let data = span(0, ms, vec![Release::Start]);
        let asked = Release::Queued {
            resource: Resource::Connection,
            asked_ns: 29 * ms,
            granted_ns: 30 * ms,
            asked_runtime_thread: None,
            granted_runtime_thread: None,
        };
        let first = span(
            30 * ms,
            31 * ms,
            vec![Release::After { span: SpanId(0) }, asked.clone()],
        );
        let second = span(
            30 * ms,
            32 * ms,
            vec![Release::After { span: SpanId(0) }, asked],
        );
        let found = late(&[data, first, second], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].what, Lateness::Asked);
    }

    // a step that takes two resources in turn, as a run takes its slot and then its token, asks
    // for the second once the first is granted, which isn't late. asking for it later than that
    // is.
    #[test]
    fn a_resource_taken_after_another_is_asked_for_once_the_first_is_granted() {
        let ms = 1_000_000;
        let data = span(0, ms, vec![Release::Start]);
        let queued = |token_asked_ns| {
            span(
                50 * ms,
                51 * ms,
                vec![
                    Release::After { span: SpanId(0) },
                    Release::Queued {
                        resource: Resource::BuildSlot,
                        asked_ns: ms,
                        granted_ns: 20 * ms,
                        asked_runtime_thread: None,
                        granted_runtime_thread: None,
                    },
                    Release::Queued {
                        resource: Resource::Core,
                        asked_ns: token_asked_ns,
                        granted_ns: 50 * ms,
                        asked_runtime_thread: None,
                        granted_runtime_thread: None,
                    },
                ],
            )
        };
        assert_eq!(late(&[data.clone(), queued(20 * ms)], &[]), Vec::new());
        let found = late(&[data, queued(45 * ms)], &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].what, Lateness::Asked);
    }

    // a trace whose spans release each other part way at one instant, or a span itself, is one
    // the reader refuses, and the walk ends on it anyway. each part-way step goes to a span that
    // started strictly earlier. the walk is bounded, so one that cycles fails here rather than
    // hanging.
    #[test]
    fn a_part_way_release_at_its_own_start_neither_reads_nor_cycles() {
        let unit = |name: &str| Some(Text::new(name).unwrap());
        let partway = |name: &str, at_ns| Release::Partway {
            step: Step::Compile,
            unit: Text::new(name).unwrap(),
            at_ns,
        };
        let itself =
            vec![Span::new(Step::Compile, unit("a"), 10, 20, vec![partway("a", 10)]).unwrap()];
        let each_other = vec![
            Span::new(Step::Compile, unit("a"), 10, 20, vec![partway("b", 10)]).unwrap(),
            Span::new(Step::Compile, unit("b"), 10, 20, vec![partway("a", 10)]).unwrap(),
        ];
        for spans in [itself, each_other] {
            let read = crate::partway(&spans.iter().collect::<Vec<_>>());
            let (walked, walking) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                walked
                    .send(critical(&spans, &[], &[], 0, 30, Tail::default()))
                    .unwrap()
            });
            let path = walking
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("the critical path's walk didn't end");
            assert_eq!(path.iter().map(|(_, ns)| ns).sum::<u64>(), 30);
            assert!(read.is_err(), "a release at its own span's start was read");
        }
    }

    // the path runs back from the span that ended last through whatever released each span
    // last. a compile released part way through another unit's, a slot queued for, and time no
    // release accounts for, each named, and the build's end after its last step.
    #[test]
    fn the_critical_path_follows_what_released_each_step_last() {
        let ms = 1_000_000;
        let unit = |name: &str| Some(Text::new(name).unwrap());
        let spans = [
            Span::new(Step::Planning, None, 0, 10 * ms, vec![Release::Start]).unwrap(),
            Span::new(
                Step::Compile,
                unit("a"),
                10 * ms,
                50 * ms,
                vec![Release::After { span: SpanId(0) }],
            )
            .unwrap(),
            // released at 30 ms, part way through a's compile. it queued for a slot until 32 ms
            // and started at 40 ms.
            Span::new(
                Step::Compile,
                unit("b"),
                40 * ms,
                60 * ms,
                vec![
                    Release::Partway {
                        step: Step::Compile,
                        unit: Text::new("a").unwrap(),
                        at_ns: 30 * ms,
                    },
                    Release::Queued {
                        resource: Resource::BuildSlot,
                        asked_ns: 30 * ms,
                        granted_ns: 32 * ms,
                        asked_runtime_thread: None,
                        granted_runtime_thread: None,
                    },
                ],
            )
            .unwrap(),
            // beside the path, ending before b does.
            Span::new(Step::State, None, 20 * ms, 55 * ms, vec![Release::Start]).unwrap(),
        ];
        let step = |step| Critical::Step { step };
        assert_eq!(
            critical(&spans, &[], &[], 0, 65 * ms, Tail::default()),
            [
                (step(Step::Planning), 10 * ms),
                (
                    Critical::Untimed {
                        step: Step::Compile
                    },
                    40 * ms
                ),
                (
                    Critical::Queued {
                        resource: Resource::BuildSlot
                    },
                    2 * ms
                ),
                (Critical::Unrecorded, 8 * ms),
                (Critical::Ended, 5 * ms),
            ]
        );
    }

    // once the bench says when the build's trace was written, the time after its last step is
    // the trace's writing up to then and the command's exit after it. a write timed outside that
    // stretch, as two clocks' readings can put one, is held to it, so the path still sums to the
    // build's time.
    #[test]
    fn the_time_after_the_last_step_is_the_trace_s_writing_then_the_exit() {
        let spans = [of(Step::Planning, None, 0, 50, vec![Release::Start])];
        // the trace started 2 ms into the build, its last step ended 52 ms in, and the build 60.
        let written = |written_ns| Tail {
            written_ns: Some(written_ns),
            said_ns: None,
        };
        let path = critical(&spans, &[], &[], 2 * MS, 60 * MS, written(55 * MS));
        assert_eq!(spent(&path, Critical::Written), 3 * MS);
        assert_eq!(spent(&path, Critical::Exit), 5 * MS);
        assert_eq!(spent(&path, Critical::Ended), 0);
        assert_eq!(sum(&path), 60 * MS);
        let early = critical(&spans, &[], &[], 2 * MS, 60 * MS, written(MS));
        assert_eq!(spent(&early, Critical::Written), 0);
        assert_eq!(spent(&early, Critical::Exit), 8 * MS);
        assert_eq!(sum(&early), 60 * MS);
        let untimed = critical(&spans, &[], &[], 2 * MS, 60 * MS, Tail::default());
        assert_eq!(spent(&untimed, Critical::Ended), 8 * MS);
        // the command's last output, at 57 ms, tells its report from its teardown.
        let said = Tail {
            written_ns: Some(55 * MS),
            said_ns: Some(57 * MS),
        };
        let path = critical(&spans, &[], &[], 2 * MS, 60 * MS, said);
        assert_eq!(spent(&path, Critical::Written), 3 * MS);
        assert_eq!(spent(&path, Critical::Report), 2 * MS);
        assert_eq!(spent(&path, Critical::Exit), 3 * MS);
        assert_eq!(sum(&path), 60 * MS);
    }

    // a step that starts within the scheduling bound of what released it waited for the runtime
    // to get to it, which has a row of its own. one that starts later waited for something its
    // trace doesn't say.
    #[test]
    fn a_start_within_the_scheduling_bound_is_the_runtime_between_steps() {
        let spans = [
            of(Step::Planning, None, 0, 10, vec![Release::Start]),
            of(
                Step::State,
                None,
                11,
                20,
                vec![Release::After { span: SpanId(0) }],
            ),
            of(
                Step::Hold,
                None,
                30,
                40,
                vec![Release::After { span: SpanId(1) }],
            ),
        ];
        let path = critical(&spans, &[], &[], 0, 40 * MS, Tail::default());
        assert_eq!(spent(&path, Critical::Between), MS);
        assert_eq!(spent(&path, Critical::Unrecorded), 10 * MS);
        assert_eq!(sum(&path), 40 * MS);
    }

    // a compile on the path counts its tool's run apart from the program's work around it, as far
    // as the path takes the span, and only the tool's part is the floor. a compile whose program
    // said nothing of its tool can't be counted as the compiler's, so it's neither.
    #[test]
    fn a_compile_counts_its_tool_s_run_as_the_floor_and_only_that() {
        let ms = 1_000_000;
        let compile = |name: &str, start, end, released| {
            Span::new(
                Step::Compile,
                Some(Text::new(name).unwrap()),
                start,
                end,
                released,
            )
            .unwrap()
        };
        let spans = [
            compile("a", 10 * ms, 50 * ms, vec![Release::Start]),
            compile(
                "b",
                40 * ms,
                60 * ms,
                vec![Release::Partway {
                    step: Step::Compile,
                    unit: Text::new("a").unwrap(),
                    at_ns: 30 * ms,
                }],
            ),
        ];
        let interval = |start: u64, end: u64| Interval {
            start_ns: start * ms,
            end_ns: end * ms,
        };
        let units = [
            line("a", Some(interval(15, 45)), Vec::new()),
            line("b", Some(interval(42, 58)), Vec::new()),
        ];
        let path = critical(&spans, &units, &[], 0, 60 * ms, Tail::default());
        let spent = |on: Critical| {
            path.iter()
                .find(|(found, _)| *found == on)
                .map_or(0, |(_, ns)| *ns)
        };
        // b's whole span, 16 ms of it rustc's. a's span up to the release, 15 ms of it rustc's.
        assert_eq!(
            spent(Critical::Tool {
                step: Step::Compile
            }),
            31 * ms
        );
        assert_eq!(
            spent(Critical::Step {
                step: Step::Compile
            }),
            9 * ms
        );
        let floor: u64 = path
            .iter()
            .filter(|(on, _)| on.floor())
            .map(|(_, ns)| *ns)
            .sum();
        assert_eq!(floor, 31 * ms);
        let untimed = critical(&spans, &[], &[], 0, 60 * ms, Tail::default());
        assert!(
            untimed.iter().all(|(on, _)| !on.floor()),
            "a compile with no tool's run counted as the floor"
        );
        assert!(untimed.contains(&(
            Critical::Untimed {
                step: Step::Compile
            },
            40 * ms
        )));
    }

    #[test]
    fn a_start_within_the_bound_is_on_time() {
        let data = span(0, 10, vec![Release::Start]);
        let next = span(
            10 + SCHEDULING_BOUND_NS,
            20 + SCHEDULING_BOUND_NS,
            vec![Release::After { span: SpanId(0) }],
        );
        assert_eq!(late(&[data.clone(), next], &[]), Vec::new());
        let past = span(
            11 + SCHEDULING_BOUND_NS,
            20 + SCHEDULING_BOUND_NS,
            vec![Release::After { span: SpanId(0) }],
        );
        assert_eq!(late(&[data, past], &[]).len(), 1);
    }

    /// a span from `start` to `end` released by `released`, its runtime thread's run delay
    /// `delay_ms` at its start and its end, its time on a CPU 1 ms at both.
    fn counted(start: u64, end: u64, released: Vec<Release>, delay_ms: (u64, u64)) -> Span {
        let at = |run_delay_ms: u64| Schedstat {
            on_cpu_ns: 1_000_000,
            run_delay_ns: run_delay_ms * 1_000_000,
            thread: None,
        };
        span(start, end, released).with_runtime_thread(Some(
            crate::Scheduling::new(at(delay_ms.0), at(delay_ms.1)).unwrap(),
        ))
    }

    // the late rule takes the runtime thread's wait for a CPU off the stretch past a step's
    // reasons. a step 20 ms late that spent all of it waiting for a CPU isn't late, one that
    // spent it all parked is, and one that spent 12 ms waiting and 8 ms parked is late only
    // because its park alone passes the bound, which 3 ms of park doesn't.
    #[test]
    fn a_step_is_late_by_its_park_and_not_by_its_wait_for_a_cpu() {
        let ms = 1_000_000;
        let judged = |waited_ms: u64, late_ms: u64| {
            let data = counted(0, 10 * ms, vec![Release::Start], (0, 100));
            let next = counted(
                (10 + late_ms) * ms,
                (11 + late_ms) * ms,
                vec![Release::After { span: SpanId(0) }],
                (100 + waited_ms, 100 + waited_ms),
            );
            let spans = [data, next];
            let [past] = past_bound(&spans, &[])
                .try_into()
                .expect("one step past the bound");
            assert_eq!(past.cpu_wait_ns(), Some(waited_ms * ms));
            (past.is_late(), late(&spans, &[]).len())
        };
        assert_eq!(judged(20, 20), (false, 0), "all of it a wait for a CPU");
        assert_eq!(judged(0, 20), (true, 1), "all of it parked");
        assert_eq!(judged(12, 20), (true, 1), "8 ms parked passes the bound");
        assert_eq!(judged(12, 15), (false, 0), "3 ms parked doesn't");
    }

    /// a runtime thread's counters with its run delay `run_delay_ms`, its time on a CPU 1 ms.
    fn reading(run_delay_ms: u64) -> Schedstat {
        Schedstat {
            on_cpu_ns: 1_000_000,
            run_delay_ns: run_delay_ms * 1_000_000,
            thread: None,
        }
    }

    // a step late in asking for a resource is split by the counters at its release's end and at
    // its ask, so it's judged by its park alone, as a late start is.
    #[test]
    fn a_step_late_in_asking_is_late_by_its_park_and_not_by_its_wait_for_a_cpu() {
        let ms = 1_000_000;
        let judged = |waited_ms: u64, late_ms: u64| {
            let data = counted(0, 10 * ms, vec![Release::Start], (0, 100));
            let asked = (10 + late_ms) * ms;
            let next = counted(
                asked + 2 * ms,
                asked + 3 * ms,
                vec![
                    Release::After { span: SpanId(0) },
                    Release::Queued {
                        resource: Resource::BuildSlot,
                        asked_ns: asked,
                        granted_ns: asked + ms,
                        asked_runtime_thread: Some(reading(100 + waited_ms)),
                        granted_runtime_thread: None,
                    },
                ],
                (100 + waited_ms, 100 + waited_ms),
            );
            let spans = [data, next];
            let [past] = past_bound(&spans, &[])
                .try_into()
                .expect("one step past the bound");
            assert_eq!(past.what, Lateness::Asked);
            assert_eq!(past.cpu_wait_ns(), Some(waited_ms * ms));
            (past.is_late(), late(&spans, &[]).len())
        };
        assert_eq!(judged(20, 20), (false, 0), "all of it a wait for a CPU");
        assert_eq!(judged(0, 20), (true, 1), "all of it parked");
        assert_eq!(judged(12, 20), (true, 1), "8 ms parked passes the bound");
        assert_eq!(judged(12, 15), (false, 0), "3 ms parked doesn't");
    }

    // a stretch a grant released is split by the counters at the grant and at the step's start.
    #[test]
    fn a_step_late_after_its_grant_is_late_by_its_park_and_not_by_its_wait_for_a_cpu() {
        let ms = 1_000_000;
        let judged = |waited_ms: u64, late_ms: u64| {
            let data = counted(0, 10 * ms, vec![Release::Start], (0, 50));
            let granted = 12 * ms;
            let next = counted(
                granted + late_ms * ms,
                granted + (late_ms + 1) * ms,
                vec![
                    Release::After { span: SpanId(0) },
                    Release::Queued {
                        resource: Resource::BuildSlot,
                        asked_ns: 10 * ms,
                        granted_ns: granted,
                        asked_runtime_thread: Some(reading(50)),
                        granted_runtime_thread: Some(reading(100)),
                    },
                ],
                (100 + waited_ms, 100 + waited_ms),
            );
            let spans = [data, next];
            let [past] = past_bound(&spans, &[])
                .try_into()
                .expect("one step past the bound");
            assert_eq!((past.what, past.allowed_ns), (Lateness::Started, granted));
            assert_eq!(past.cpu_wait_ns(), Some(waited_ms * ms));
            (past.is_late(), late(&spans, &[]).len())
        };
        assert_eq!(judged(20, 20), (false, 0), "all of it a wait for a CPU");
        assert_eq!(judged(0, 20), (true, 1), "all of it parked");
        assert_eq!(judged(12, 20), (true, 1), "8 ms parked passes the bound");
        assert_eq!(judged(12, 15), (false, 0), "3 ms parked doesn't");
    }

    // a stretch with no counters at both its ends is judged whole, as a trace that records none
    // is, and says why it has none.
    #[test]
    fn a_stretch_without_counters_is_judged_whole() {
        let past = 2 * SCHEDULING_BOUND_NS;
        let data = span(0, 10, vec![Release::Start]);
        let after = span(
            10 + past,
            20 + past,
            vec![Release::After { span: SpanId(0) }],
        );
        let found = late(&[data.clone(), after], &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].counters, Counted::Unread(Unread::StartElsewhere));
        let granted = counted(
            12 + past,
            20 + past,
            vec![
                Release::After { span: SpanId(0) },
                Release::Queued {
                    resource: Resource::BuildSlot,
                    asked_ns: 10,
                    granted_ns: 11,
                    asked_runtime_thread: None,
                    granted_runtime_thread: None,
                },
            ],
            (0, 0),
        );
        // a grant made off the worker carries no reading, so the stretch begins at the worker's
        // last reading before it, the data's end.
        let found = late(
            &[counted(0, 10, vec![Release::Start], (0, 0)), granted],
            &[],
        );
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].allowed_ns, found[0].counters),
            (
                11,
                Counted::Read {
                    start_ns: 10,
                    start: reading(0),
                    end: reading(0)
                }
            )
        );
        let asked = counted(
            12 + past,
            20 + past,
            vec![
                Release::After { span: SpanId(0) },
                Release::Queued {
                    resource: Resource::BuildSlot,
                    asked_ns: 11 + past,
                    granted_ns: 12 + past,
                    asked_runtime_thread: None,
                    granted_runtime_thread: None,
                },
            ],
            (0, 0),
        );
        let found = late(&[counted(0, 10, vec![Release::Start], (0, 0)), asked], &[]);
        assert_eq!(
            (found[0].what, found[0].counters),
            (Lateness::Asked, Counted::Unread(Unread::AskElsewhere))
        );
        let started = late(&[span(past, past + 1, vec![Release::Start])], &[]);
        assert_eq!(started[0].counters, Counted::Unread(Unread::StartElsewhere));
        // a worker whose first reading is the step's own start has none from before the stretch.
        let first = late(
            &[counted(past, past + 1, vec![Release::Start], (0, 0))],
            &[],
        );
        assert_eq!(first[0].counters, Counted::Unread(Unread::NoReading));
        assert!(is_late(SCHEDULING_BOUND_NS + 1, None));
        assert!(!is_late(SCHEDULING_BOUND_NS, None));
    }

    // a step released on one worker and started on another is judged by the wait of the worker
    // that started it. that's from that worker's last reading by the time its data existed, its
    // park here, as the data came, to its start. the releasing worker's counters, which grew by far
    // more, say nothing of it.
    #[test]
    fn a_late_step_s_wait_for_a_cpu_is_its_own_worker_s() {
        let ms = 1_000_000;
        let on = |thread: u32, run_delay_ms: u64| Schedstat {
            on_cpu_ns: ms,
            run_delay_ns: run_delay_ms * ms,
            thread: Some(thread),
        };
        let data = span(0, 10 * ms, vec![Release::Start])
            .with_runtime_thread(Some(crate::Scheduling::new(on(1, 0), on(1, 500)).unwrap()));
        let next = span(30 * ms, 31 * ms, vec![Release::After { span: SpanId(0) }])
            .with_runtime_thread(Some(
                crate::Scheduling::new(on(2, 118), on(2, 118)).unwrap(),
            ));
        let park = WakeLine {
            source: crate::WakeSource::Park,
            at_ns: 10 * ms,
            by: None,
            site: None,
            counters: Some(on(2, 100)),
        };
        let spans = [data, next];
        let [past] = past_bound(&spans, &[park])
            .try_into()
            .expect("one step past the bound");
        assert_eq!(past.worker, Some(2));
        assert_eq!(past.cpu_wait_ns(), Some(18 * ms));
        assert!(!past.is_late(), "18 ms of its 20 waited for a CPU");
        // without the park, worker 2 has no reading from before the stretch.
        let [unread] = past_bound(&spans, &[])
            .try_into()
            .expect("one step past the bound");
        assert_eq!(unread.counters, Counted::Unread(Unread::NoReading));
    }

    // a worker's reading from before a late step's stretch counts its wait for a CPU since then
    // too. here worker 2 came back at 5 ms and waited 5 ms for a CPU before the step's data was
    // there at 10 ms, then 13 ms of the 20 after. the 7 ms the stretch didn't wait out passes the
    // bound, so the step is late. taking off all 18 ms the readings count would call it on time.
    #[test]
    fn a_wait_for_a_cpu_before_a_late_step_s_stretch_isn_t_taken_off_it() {
        let ms = 1_000_000;
        let on = |thread: u32, run_delay_ms: u64| Schedstat {
            on_cpu_ns: ms,
            run_delay_ns: run_delay_ms * ms,
            thread: Some(thread),
        };
        let data = span(0, 10 * ms, vec![Release::Start])
            .with_runtime_thread(Some(crate::Scheduling::new(on(1, 0), on(1, 500)).unwrap()));
        let next = span(30 * ms, 31 * ms, vec![Release::After { span: SpanId(0) }])
            .with_runtime_thread(Some(
                crate::Scheduling::new(on(2, 118), on(2, 118)).unwrap(),
            ));
        let woke = || WakeLine {
            source: crate::WakeSource::Woke,
            at_ns: 5 * ms,
            by: None,
            site: None,
            counters: Some(on(2, 100)),
        };
        let spans = [data, next];
        let [past] = past_bound(&spans, &[woke()])
            .try_into()
            .expect("one step past the bound");
        assert!(past.is_late(), "{past:?}");
        assert_eq!(late(&spans, &[woke()]).len(), 1);
    }

    // readings either side of a poll give its wait for a CPU exactly where they're at its ends.
    // the further out they are, the more of what they count could be another poll's, down to
    // none once the time outside covers it all, and never more than the poll's length.
    #[test]
    fn a_poll_s_wait_for_a_cpu_is_bounded_by_its_readings_either_side() {
        let ms = 1_000_000;
        let at = |thread, run_delay_ms| Schedstat {
            on_cpu_ns: 0,
            run_delay_ns: run_delay_ms * ms,
            thread: Some(thread),
        };
        let poll = (10 * ms, 20 * ms);
        let wait = |before, after| crate::Bound::cpu_wait_across(before, poll, after);
        let bounds = |found: Option<crate::CpuWait>| found.map(|w| (w.least_ns(), w.most_ns()));
        assert_eq!(
            bounds(wait((10 * ms, at(1, 5)), (20 * ms, at(1, 12)))),
            Some((7 * ms, 7 * ms))
        );
        assert_eq!(
            bounds(wait((8 * ms, at(1, 5)), (21 * ms, at(1, 12)))),
            Some((4 * ms, 7 * ms))
        );
        assert_eq!(
            bounds(wait((0, at(1, 0)), (30 * ms, at(1, 15)))),
            Some((0, 10 * ms))
        );
        assert_eq!(wait((10 * ms, at(1, 5)), (20 * ms, at(2, 12))), None);
        assert_eq!(wait((10 * ms, at(1, 5)), (20 * ms, at(1, 4))), None);
        assert_eq!(wait((11 * ms, at(1, 5)), (20 * ms, at(1, 12))), None);
    }

    // a held poll is past the bound when it is even with the most of its wait for a CPU off,
    // unsure when it is only with the least off, and not held when the least brings it under.
    // with no reading before it, it could have waited its whole length.
    #[test]
    fn a_held_poll_is_past_the_bound_only_as_far_as_its_readings_tell() {
        let ms = 1_000_000;
        let range = |least, most| crate::CpuWait::new(least * ms, most * ms);
        assert_eq!(holding(12 * ms, range(1, 2), None), Some(Holding::Past));
        assert_eq!(holding(12 * ms, range(1, 8), None), Some(Holding::Unsure));
        assert_eq!(holding(12 * ms, range(7, 8), None), None);
        assert_eq!(holding(12 * ms, None, None), Some(Holding::Unsure));
        assert_eq!(holding(5 * ms, None, None), None);
        // an unfinished wait excuses only a poll it could bring under the bound. it changes nothing
        // of one past the bound with all of it off, or already under without it, or unsure by its
        // finished waits alone.
        let unfinished = |n: u64| NonZeroU64::new(n * ms);
        assert_eq!(
            holding(12 * ms, range(1, 2), unfinished(4)),
            Some(Holding::Past)
        );
        assert_eq!(
            holding(12 * ms, range(1, 2), unfinished(6)),
            Some(Holding::Waiting)
        );
        assert_eq!(
            holding(12 * ms, range(1, 8), unfinished(1)),
            Some(Holding::Unsure)
        );
        assert_eq!(holding(12 * ms, range(7, 8), unfinished(1)), None);
        assert_eq!(
            holding(12 * ms, None, unfinished(12)),
            Some(Holding::Waiting)
        );
        assert!(Holding::Past.fails() && Holding::Unsure.fails() && !Holding::Waiting.fails());
    }

    // a held line a trace wrote before held lines carried their wait for a CPU, a poll of 11 ms,
    // is judged from its worker's parks and returns either side of it. one whose worker waited 8
    // ms of it is no held poll, and one with nothing to tell it by stays held, unsure.
    #[test]
    fn a_held_line_without_its_wait_is_judged_from_its_worker_s_readings() {
        let ms = 1_000_000;
        let line = |thread| {
            crate::WaitLine::new(
                crate::WaitKind::Held,
                None,
                None,
                (10 * ms, 10 * ms, 21 * ms),
            )
            .unwrap()
            .with_thread(Some(thread))
        };
        let wake = |source, at_ns, run_delay_ms| WakeLine {
            source,
            at_ns,
            by: None,
            site: None,
            counters: Some(Schedstat {
                on_cpu_ns: 0,
                run_delay_ns: run_delay_ms * ms,
                thread: Some(1),
            }),
        };
        let wakes = [
            wake(crate::WakeSource::Woke, 10 * ms, 2),
            wake(crate::WakeSource::Park, 21 * ms, 10),
        ];
        let waits = [line(1), line(2)];
        let held = super::held(&[], &wakes, &waits);
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(held[0].line.thread(), Some(2));
        assert_eq!((held[0].cpu_wait, held[0].holding), (None, Holding::Unsure));
    }
}
