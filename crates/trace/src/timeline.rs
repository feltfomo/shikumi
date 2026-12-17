//! a build's timeline as its trace records it. each step has its stage, when it was ready to
//! start, when it started and when it ended. each stretch a step waited past the late bound is
//! placed on what the trace says was waited on over it. what nothing covers is unaccounted, so a
//! stretch's parts always add up to it.

use std::fmt;

use shikumi_contract::Text;

use crate::{
    Activity, Late, OnCpu, Span, SpanId, Stage, Step, WaitKind, WaitLine, WakeLine, WakeSite,
    past_bound, quiet_ns, ready_ns, stage,
};

/// one step of a build, as its timeline has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timed {
    pub span: SpanId,
    pub stage: Stage,
    /// when its data existed and every resource it queued for was granted.
    pub ready_ns: u64,
    pub start_ns: u64,
    pub end_ns: u64,
}

/// every step of `spans` in its stage, in the spans' order.
pub fn timeline(spans: &[Span]) -> Vec<Timed> {
    let quiet = quiet_ns(spans);
    spans
        .iter()
        .enumerate()
        .map(|(index, span)| Timed {
            span: SpanId(u32::try_from(index).unwrap_or(u32::MAX)),
            stage: stage(span, quiet),
            ready_ns: ready_ns(spans, span),
            start_ns: span.start_ns(),
            end_ns: span.end_ns(),
        })
        .collect()
}

/// what an instant of a late stretch was spent on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    /// a wait the build recorded: a job's run, a lock's take, the database's retries, a sleep or
    /// a poll that held its worker.
    Wait {
        kind: WaitKind,
        site: Option<WakeSite>,
        what: Option<Text>,
    },
    /// a job handed to its pool and not yet taken up by one of the pool's threads.
    Hop { site: Option<WakeSite> },
    /// the part of a busy poll its own work isn't shown to have run on its CPU: it ran, or it was
    /// off its CPU, and its line's readings can't say which.
    Polled { site: Option<WakeSite> },
    /// another program's work, the daemon's or a compiler's, as a span of `step` times it.
    Program { activity: Activity, step: Step },
    /// what no line of the trace covers.
    Unaccounted,
}

impl Cause {
    /// which cause an instant two lines cover goes to, the lower first.
    ///
    /// - a poll holding its worker held everything waiting to run there.
    /// - a busy poll's own work on its CPU names the watched future that held it. so it says more
    ///   than the held line of the task's whole poll.
    /// - the rest of a busy poll may have been off its CPU, which the held line's wait for a CPU
    ///   says better.
    /// - the database's retries, a lock's take and a sleep are each made inside a job. so they say
    ///   more of its time than the job does.
    /// - a job's run comes before another's wait for a thread.
    /// - every wait of the build's own comes before another program's work, which the build may
    ///   not have been waiting on.
    fn rank(&self) -> u8 {
        match self {
            Self::Wait {
                kind: WaitKind::Busy,
                ..
            } => 0,
            Self::Wait {
                kind: WaitKind::Held,
                ..
            } => 1,
            Self::Polled { .. } => 2,
            Self::Wait {
                kind: WaitKind::Database,
                ..
            } => 3,
            Self::Wait {
                kind: WaitKind::Lock,
                ..
            } => 4,
            Self::Wait {
                kind: WaitKind::Sleep,
                ..
            } => 5,
            Self::Wait {
                kind: WaitKind::Job,
                ..
            } => 6,
            Self::Hop { .. } => 7,
            Self::Program { .. } => 8,
            Self::Unaccounted => 9,
        }
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let site = |site: &Option<WakeSite>| WakeSite::named(site.as_ref());
        match self {
            Self::Wait {
                kind: WaitKind::Busy,
                site: at,
                ..
            } => write!(
                f,
                "busy: a poll of the task from {} working on its CPU",
                site(at)
            ),
            Self::Polled { site: at } => write!(
                f,
                "polled: a poll of the task from {} that ran or was off its CPU",
                site(at)
            ),
            Self::Wait {
                kind: WaitKind::Held,
                site: at,
                ..
            } => write!(
                f,
                "held: a poll of the task spawned at {} held its worker",
                site(at)
            ),
            Self::Wait {
                kind: WaitKind::Job,
                site: at,
                ..
            } => write!(f, "job: running, from {}", site(at)),
            Self::Wait {
                kind,
                site: at,
                what: Some(what),
            } => write!(f, "{kind}: {what}, from {}", site(at)),
            Self::Wait {
                kind,
                site: at,
                what: None,
            } => write!(f, "{kind}: from {}", site(at)),
            Self::Hop { site: at } => {
                write!(f, "job: waiting for a pool thread, from {}", site(at))
            }
            Self::Program {
                activity: Activity::Daemon,
                step,
            } => write!(f, "the daemon's {step}"),
            Self::Program { step, .. } => write!(f, "the {step} program"),
            Self::Unaccounted => f.write_str("unaccounted"),
        }
    }
}

/// a step's stretch past the late bound, its time placed on what was waited on over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub late: Late,
    pub stage: Stage,
    /// each cause and its time, the most first and unaccounted time last. they add up to the
    /// stretch, [`Late::past_ns`].
    pub parts: Vec<(Cause, u64)>,
}

impl Placed {
    pub fn unaccounted_ns(&self) -> u64 {
        self.parts
            .iter()
            .filter(|(cause, _)| *cause == Cause::Unaccounted)
            .map(|(_, ns)| ns)
            .sum()
    }
}

/// every step of `spans` [`past_bound`] names, its stretch placed on `waits` and on the spans of
/// another program's work for its own unit or the whole build. `spans`, `waits` and `wakes` are
/// one read trace's.
pub fn place(spans: &[Span], waits: &[WaitLine], wakes: &[WakeLine]) -> Vec<Placed> {
    let quiet = quiet_ns(spans);
    let covering = Covering::new(spans, waits);
    past_bound(spans, wakes)
        .into_iter()
        .map(|late| {
            let index = late.span.index();
            let span = &spans[index];
            Placed {
                stage: stage(span, quiet),
                parts: covering.parts(
                    index,
                    (span.unit(), span.task()),
                    late.allowed_ns,
                    late.at_ns,
                ),
                late,
            }
        })
        .collect()
}

/// each span of `spans` that `pick` takes, by its index, with its own run from its start to its
/// end placed as a late step's stretch is: on `waits` and on the spans of another program's work
/// for its own unit or the whole build, the rest unaccounted. what a step was doing while it ran,
/// where the step itself has no parts.
pub fn place_runs(
    spans: &[Span],
    waits: &[WaitLine],
    pick: impl Fn(&Span) -> bool,
) -> Vec<(usize, Vec<(Cause, u64)>)> {
    let covering = Covering::new(spans, waits);
    spans
        .iter()
        .enumerate()
        .filter(|(_, span)| pick(span))
        .map(|(index, span)| {
            let parts = covering.parts(
                index,
                (span.unit(), span.task()),
                span.start_ns(),
                span.end_ns(),
            );
            (index, parts)
        })
        .collect()
}

/// `stretches` no span covers, each from its start to its end, placed on `waits` as a late step's
/// stretch is. it's placed on every wait over it, since it's no step's. each cause's time is
/// summed across them, the most first and unaccounted time last.
pub fn place_uncovered(waits: &[WaitLine], stretches: &[(u64, u64)]) -> Vec<(Cause, u64)> {
    let covering = Covering::new(&[], waits);
    let mut summed: Vec<(Cause, u64)> = Vec::new();
    for &(from_ns, to_ns) in stretches {
        for (cause, ns) in covering.uncovered(from_ns, to_ns) {
            match summed.iter_mut().find(|(seen, _)| *seen == cause) {
                Some((_, sum)) => *sum += ns,
                None => summed.push((cause, ns)),
            }
        }
    }
    summed.sort_by_key(|(cause, ns)| (*cause == Cause::Unaccounted, std::cmp::Reverse(*ns)));
    summed
}

/// a stretch some line covers, with its cause.
#[derive(Debug)]
struct Covered {
    start_ns: u64,
    end_ns: u64,
    cause: Cause,
    whose: Whose,
    /// on a busy poll's line, the least its own work ran on its CPU, none where its line doesn't
    /// say. none on every other line.
    own: Option<OnCpu>,
}

impl Covered {
    /// how much of the stretch from `from_ns` to `to_ns` the line's own work surely ran on its
    /// CPU. that's its least, less the line's wall outside the stretch, where all of it may have
    /// run.
    fn own_inside(&self, from_ns: u64, to_ns: u64) -> u64 {
        let inside_ns = self
            .end_ns
            .min(to_ns)
            .saturating_sub(self.start_ns.max(from_ns));
        self.own
            .map_or(0, OnCpu::least_ns)
            .saturating_sub((self.end_ns - self.start_ns).saturating_sub(inside_ns))
    }

    fn is_busy(&self) -> bool {
        matches!(
            self.cause,
            Cause::Wait {
                kind: WaitKind::Busy,
                ..
            }
        )
    }

    /// the line's cause for a piece, with `own_ns` of its own work left to give. a busy line
    /// with none left gives the rest as a poll that ran or was off its CPU.
    fn cause_with(&self, own_ns: u64) -> Cause {
        match &self.cause {
            Cause::Wait {
                kind: WaitKind::Busy,
                site,
                ..
            } if own_ns == 0 => Cause::Polled { site: site.clone() },
            cause => cause.clone(),
        }
    }

    /// the order a piece's covering lines are taken in, by their cause's rank. among busy lines
    /// with own work left, the shortest goes first, since a watched poll inside another is
    /// shorter and its own work isn't the outer one's.
    fn order(&self, own_ns: u64) -> (u8, u64) {
        match (self.is_busy(), own_ns > 0) {
            (true, true) => (self.cause.rank(), self.end_ns - self.start_ns),
            (true, false) => (Cause::Polled { site: None }.rank(), 0),
            (false, _) => (self.cause.rank(), 0),
        }
    }
}

/// which late steps a covered stretch can be a part of.
#[derive(Debug)]
enum Whose {
    /// any step's, since a poll that held its worker held every task waiting to run on it.
    Any,
    /// only a step of the same watched task, or of the task whose poll polled it. a job, a sleep,
    /// a lock's take or a retry is a wait of the task it was made for. it's also one of a task
    /// that awaited that one's future inside its own. it's no other's, though it runs beside them
    /// all.
    Task(Option<u64>, Option<u64>),
    /// another program's work, as the span at this index times it, for its unit or the whole
    /// build. a step of that unit takes it, or any step where it's the build's, but never its own
    /// span.
    Program(usize, Option<Text>),
}

impl Whose {
    /// whether the late span at `index`, for `unit` and recorded for `task`, can take it.
    fn takes(&self, index: usize, unit: Option<&Text>, task: Option<u64>) -> bool {
        match self {
            Self::Any => true,
            Self::Task(made_for, within) => {
                task.is_some() && (*made_for == task || *within == task)
            }
            Self::Program(span, of) => *span != index && (of.is_none() || of.as_ref() == unit),
        }
    }
}

/// every stretch a trace's lines cover, by its start, with the longest. a late stretch looks only
/// among those starting no earlier than its own start less that. so placing every late step costs
/// a search and the few lines near each rather than every line of the build.
pub(crate) struct Covering {
    covered: Vec<Covered>,
    longest_ns: u64,
}

impl Covering {
    pub(crate) fn new(spans: &[Span], waits: &[WaitLine]) -> Self {
        let mut covered = Vec::with_capacity(waits.len() + spans.len());
        for wait in waits {
            let site = wait.site().cloned();
            let whose = || match wait.kind() {
                WaitKind::Busy | WaitKind::Held => Whose::Any,
                WaitKind::Job | WaitKind::Lock | WaitKind::Database | WaitKind::Sleep => {
                    Whose::Task(wait.task(), wait.within())
                }
            };
            if wait.kind() == WaitKind::Job && wait.began_ns() > wait.asked_ns() {
                covered.push(Covered {
                    start_ns: wait.asked_ns(),
                    end_ns: wait.began_ns(),
                    cause: Cause::Hop { site: site.clone() },
                    whose: whose(),
                    own: None,
                });
            }
            covered.push(Covered {
                start_ns: wait.began_ns(),
                end_ns: wait.ended_ns(),
                cause: Cause::Wait {
                    kind: wait.kind(),
                    site,
                    what: wait.what().cloned(),
                },
                whose: whose(),
                own: wait.on_cpu().filter(|_| wait.kind() == WaitKind::Busy),
            });
        }
        for (index, span) in spans.iter().enumerate() {
            let activity = Activity::of(span.step(), span.unit().is_none());
            if matches!(activity, Activity::Program | Activity::Daemon) {
                covered.push(Covered {
                    start_ns: span.start_ns(),
                    end_ns: span.end_ns(),
                    cause: Cause::Program {
                        activity,
                        step: span.step(),
                    },
                    whose: Whose::Program(index, span.unit().cloned()),
                    own: None,
                });
            }
        }
        covered.retain(|covered| covered.end_ns > covered.start_ns);
        covered.sort_by_key(|covered| covered.start_ns);
        let longest_ns = covered
            .iter()
            .map(|covered| covered.end_ns - covered.start_ns)
            .max()
            .unwrap_or(0);
        Self {
            covered,
            longest_ns,
        }
    }

    /// the stretch from `from_ns` to `to_ns` of the span at `index`, for `unit` and recorded for
    /// `task`, placed on the lines it can take, as [`Covering::placed`] places a stretch.
    pub(crate) fn parts(
        &self,
        index: usize,
        (unit, task): (Option<&Text>, Option<u64>),
        from_ns: u64,
        to_ns: u64,
    ) -> Vec<(Cause, u64)> {
        self.placed(from_ns, to_ns, |whose| whose.takes(index, unit, task))
    }

    /// a stretch no span covers, from `from_ns` to `to_ns`, placed on every line over it. it's no
    /// step's, so no line's owner rules it out.
    pub(crate) fn uncovered(&self, from_ns: u64, to_ns: u64) -> Vec<(Cause, u64)> {
        self.placed(from_ns, to_ns, |_| true)
    }

    /// the stretch from `from_ns` to `to_ns`, cut where any line `takes` passes starts or ends,
    /// each piece given to the lowest-ranked cause covering all of it, the pieces summed by
    /// cause. a busy line's own work takes no more of the stretch than it surely ran on its CPU
    /// inside it, and a piece is split where that runs out. the readings don't say when in the
    /// poll it ran, so only the sum is placed.
    fn placed(
        &self,
        from_ns: u64,
        to_ns: u64,
        takes: impl Fn(&Whose) -> bool,
    ) -> Vec<(Cause, u64)> {
        let first = self
            .covered
            .partition_point(|covered| covered.start_ns < from_ns.saturating_sub(self.longest_ns));
        let over: Vec<&Covered> = self.covered[first..]
            .iter()
            .take_while(|covered| covered.start_ns < to_ns)
            .filter(|covered| covered.end_ns > from_ns)
            .filter(|covered| takes(&covered.whose))
            .collect();
        let mut cuts: Vec<u64> = over
            .iter()
            .flat_map(|covered| [covered.start_ns, covered.end_ns])
            .filter(|ns| (from_ns..to_ns).contains(ns))
            .chain([from_ns, to_ns])
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut own: Vec<u64> = over
            .iter()
            .map(|covered| covered.own_inside(from_ns, to_ns))
            .collect();
        let mut parts: Vec<(Cause, u64)> = Vec::new();
        for piece in cuts.windows(2) {
            let (mut start, end) = (piece[0], piece[1]);
            while start < end {
                let picked = over
                    .iter()
                    .enumerate()
                    .filter(|(_, covered)| covered.start_ns <= start && end <= covered.end_ns)
                    .min_by_key(|(at, covered)| covered.order(own[*at]));
                let (cause, ns) = match picked {
                    Some((at, covered)) if covered.is_busy() && own[at] > 0 => {
                        let ns = own[at].min(end - start);
                        own[at] -= ns;
                        (covered.cause.clone(), ns)
                    }
                    Some((at, covered)) => (covered.cause_with(own[at]), end - start),
                    None => (Cause::Unaccounted, end - start),
                };
                match parts.iter_mut().find(|(seen, _)| *seen == cause) {
                    Some((_, summed)) => *summed += ns,
                    None => parts.push((cause, ns)),
                }
                start += ns;
            }
        }
        parts.sort_by_key(|(cause, ns)| (*cause == Cause::Unaccounted, std::cmp::Reverse(*ns)));
        parts
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::{Release, Resource};

    const MS: u64 = 1_000_000;

    fn site(line: u32) -> Option<WakeSite> {
        Some(WakeSite {
            file: "crates/engine/src/schedule.rs".into(),
            line: NonZeroU32::new(line).unwrap(),
        })
    }

    /// the task every late step here is recorded for, and every wait of its own.
    const OWN: Option<u64> = Some(1);

    fn wait(kind: WaitKind, line: u32, what: Option<&str>, times: (u64, u64, u64)) -> WaitLine {
        WaitLine::new(
            kind,
            site(line),
            what.map(|what| Text::new(what).unwrap()),
            times,
        )
        .unwrap()
        .with_task(OWN)
    }

    /// a busy poll's line from `line` over `times`, its own work on its CPU at least `least_ms`
    /// of it.
    fn busy(line: u32, least_ms: u64, (from, to): (u64, u64)) -> WaitLine {
        wait(WaitKind::Busy, line, None, (from * MS, from * MS, to * MS))
            .with_on_cpu(OnCpu::new(least_ms * MS, (to - from) * MS))
            .unwrap()
    }

    fn span(
        step: Step,
        unit: Option<&str>,
        (start, end): (u64, u64),
        released: Vec<Release>,
    ) -> Span {
        Span::new(
            step,
            unit.map(|unit| Text::new(unit).unwrap()),
            start,
            end,
            released,
        )
        .unwrap()
    }

    /// a step of `unit` released by span 0's end at 10 ms and started at `start` ms, late, recorded
    /// for the task [`OWN`].
    fn late_step(step: Step, unit: Option<&str>, start: u64) -> Span {
        span(
            step,
            unit,
            (start * MS, start * MS + MS),
            vec![Release::After { span: SpanId(0) }],
        )
        .with_task(OWN)
    }

    /// the stage and parts, in whole milliseconds, of the late step `late` in a trace whose first
    /// span ends at 10 ms and releases it, beside `others` and `waits`. the parts add up to the
    /// step's stretch.
    fn placed(late: Span, others: Vec<Span>, waits: &[WaitLine]) -> (Stage, Vec<(String, u64)>) {
        let step = late.step();
        let spans: Vec<Span> = [
            span(Step::Planning, None, (0, 10 * MS), vec![Release::Start]),
            late,
        ]
        .into_iter()
        .chain(others)
        .collect();
        let placed = place(&spans, waits, &[]);
        let [placed] = placed
            .iter()
            .filter(|placed| placed.late.span == SpanId(1))
            .collect::<Vec<_>>()[..]
        else {
            panic!("the {step} step isn't late once: {placed:?}");
        };
        assert_eq!(
            placed.parts.iter().map(|(_, ns)| ns).sum::<u64>(),
            placed.late.past_ns(),
            "the parts don't add up to the stretch"
        );
        let parts = placed
            .parts
            .iter()
            .map(|(cause, ns)| (cause.to_string(), ns / MS))
            .collect();
        (placed.stage, parts)
    }

    fn at(line: u32) -> String {
        format!("crates/engine/src/schedule.rs:{line}")
    }

    // a step of the start stage, ready at 10 ms and started at 50: a job asked for at 10 waits
    // for a pool thread until 20 and runs to 45, taking a lock from 25 to 40, and nothing covers
    // the last 5 ms. the lock says more of the job's time than its run does.
    #[test]
    fn a_job_s_hop_its_run_and_its_lock_come_back_with_the_unaccounted_rest() {
        let waits = [
            wait(WaitKind::Job, 312, None, (10 * MS, 20 * MS, 45 * MS)),
            wait(
                WaitKind::Lock,
                320,
                Some("/state/ingest.lock"),
                (25 * MS, 25 * MS, 40 * MS),
            ),
        ];
        assert_eq!(
            placed(late_step(Step::State, None, 50), Vec::new(), &waits),
            (
                Stage::Start,
                vec![
                    (format!("lock: /state/ingest.lock, from {}", at(320)), 15),
                    (
                        format!("job: waiting for a pool thread, from {}", at(312)),
                        10
                    ),
                    (format!("job: running, from {}", at(312)), 10),
                    ("unaccounted".to_owned(), 5),
                ]
            )
        );
    }

    // a state step that runs from 10 to 50 ms: its job runs from 10 to 45, taking a lock from 15
    // to 35, and nothing covers its last 5 ms. its run comes back as the lock's, the job's around
    // the lock, and the unaccounted rest. a span the pick passes over isn't placed.
    #[test]
    fn a_step_s_own_run_comes_back_by_what_it_waited_on() {
        let waits = [
            wait(WaitKind::Job, 312, None, (10 * MS, 10 * MS, 45 * MS)),
            wait(
                WaitKind::Lock,
                320,
                Some("/worktree/roots.lock"),
                (15 * MS, 15 * MS, 35 * MS),
            ),
        ];
        let spans = [
            span(Step::Planning, None, (0, 10 * MS), vec![Release::Start]),
            span(
                Step::State,
                None,
                (10 * MS, 50 * MS),
                vec![Release::After { span: SpanId(0) }],
            )
            .with_task(OWN),
        ];
        let placed: Vec<(usize, Vec<(String, u64)>)> =
            place_runs(&spans, &waits, |span| span.step() == Step::State)
                .into_iter()
                .map(|(index, parts)| {
                    let parts = parts
                        .iter()
                        .map(|(cause, ns)| (cause.to_string(), ns / MS))
                        .collect();
                    (index, parts)
                })
                .collect();
        assert_eq!(
            placed,
            [(
                1,
                vec![
                    (format!("lock: /worktree/roots.lock, from {}", at(320)), 20),
                    (format!("job: running, from {}", at(312)), 15),
                    ("unaccounted".to_owned(), 5),
                ]
            )]
        );
    }

    // a session's seeding, ready at 10 ms and started at 40: a poll works on its CPU, holding
    // its worker to 15, then a job runs from 15 to 40, the database's handler retrying in it to 25
    // and a sleep from 25. the job's run is covered all through by what it did.
    #[test]
    fn a_busy_poll_a_database_retry_and_a_sleep_come_back_over_the_job_they_were_in() {
        let waits = [
            busy(2531, 5, (10, 15)),
            wait(WaitKind::Job, 312, None, (15 * MS, 15 * MS, 40 * MS)),
            wait(
                WaitKind::Database,
                172,
                Some("a write"),
                (15 * MS, 15 * MS, 25 * MS),
            ),
            wait(WaitKind::Sleep, 119, None, (25 * MS, 25 * MS, 40 * MS)),
        ];
        assert_eq!(
            placed(
                late_step(Step::IncrementalState, Some("u"), 40),
                Vec::new(),
                &waits
            ),
            (
                Stage::Sessions,
                vec![
                    (format!("sleep: from {}", at(119)), 15),
                    (format!("database: a write, from {}", at(172)), 10),
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2531)
                        ),
                        5
                    ),
                ]
            )
        );
    }

    // a unit's sandbox, ready at 10 ms and started at 30, behind its own unit's daemon build to
    // 25 and its compile from 25 to 28: another program's work, named as that program's. another
    // unit's compile over the whole stretch isn't this one's, and the last 2 ms are unaccounted.
    #[test]
    fn another_program_s_span_comes_back_as_that_program_s_and_another_unit_s_does_not() {
        let others = vec![
            span(
                Step::Build,
                Some("v"),
                (10 * MS, 25 * MS),
                vec![Release::Start],
            ),
            span(
                Step::Compile,
                Some("v"),
                (25 * MS, 28 * MS),
                vec![Release::Start],
            ),
            span(
                Step::Compile,
                Some("w"),
                (10 * MS, 30 * MS),
                vec![Release::Start],
            ),
        ];
        assert_eq!(
            placed(late_step(Step::SandboxSetup, Some("v"), 30), others, &[]),
            (
                Stage::Units,
                vec![
                    ("the daemon's build".to_owned(), 15),
                    ("the compile program".to_owned(), 3),
                    ("unaccounted".to_owned(), 2),
                ]
            )
        );
    }

    // a step ready at 10 ms and started at 40 waits on a job of its own task from 20 to 30, while
    // another task sleeps through the whole stretch, as the reserve's watch does, and polls past
    // the busy bound from 10 to 15: the other task's sleep is none of the step's, and its busy poll
    // is, since it held the thread every task runs on. the rest is unaccounted.
    #[test]
    fn another_task_s_sleep_is_not_a_late_step_s_but_its_busy_poll_is() {
        let other = Some(2);
        let waits = [
            wait(WaitKind::Sleep, 191, None, (0, 0, 100 * MS)).with_task(other),
            busy(2531, 5, (10, 15)).with_task(other),
            wait(WaitKind::Job, 312, None, (20 * MS, 20 * MS, 30 * MS)),
        ];
        assert_eq!(
            placed(late_step(Step::State, None, 40), Vec::new(), &waits),
            (
                Stage::Start,
                vec![
                    (format!("job: running, from {}", at(312)), 10),
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2531)
                        ),
                        5
                    ),
                    ("unaccounted".to_owned(), 15),
                ]
            )
        );
    }

    // a step of the task OWN, ready at 10 ms and started at 40: a job from 15 to 35 ran for task
    // 6, a future OWN's own future awaited inside its poll, as a build's rooted build is awaited
    // inside the command's task. the job is OWN's wait too, and only the rest is unaccounted.
    #[test]
    fn a_job_of_a_future_awaited_inside_a_step_s_task_is_that_step_s() {
        let own = OWN.unwrap();
        let line = format!(
            r#"{{"on":"job","site":{{"file":"crates/engine/src/schedule.rs","line":317}},"what":null,"task":6,"asked_ns":{},"began_ns":{},"ended_ns":{},"within":{own}}}"#,
            15 * MS,
            15 * MS,
            35 * MS
        );
        let job: WaitLine = serde_json::from_str(&line).unwrap();
        assert_eq!(
            placed(late_step(Step::State, None, 40), Vec::new(), &[job]),
            (
                Stage::Start,
                vec![
                    (format!("job: running, from {}", at(317)), 20),
                    ("unaccounted".to_owned(), 10),
                ]
            )
        );
    }

    // a step no watched task recorded takes no task's waits but busy polls: none of them can be
    // said to be its own.
    #[test]
    fn a_step_of_no_task_takes_only_busy_polls() {
        let waits = [
            wait(WaitKind::Job, 312, None, (10 * MS, 10 * MS, 20 * MS)),
            busy(2531, 5, (20, 25)),
        ];
        assert_eq!(
            placed(
                late_step(Step::State, None, 30).with_task(None),
                Vec::new(),
                &waits
            ),
            (
                Stage::Start,
                vec![
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2531)
                        ),
                        5
                    ),
                    ("unaccounted".to_owned(), 15),
                ]
            )
        );
    }

    // a step ready at 10 ms and started at 40 behind a held poll of its worker over the whole
    // stretch, inside which a watched poll from 10 to 20 ran on its CPU at least 4 ms of its
    // 10: its own work takes those 4 ms and no more, and the rest of the busy poll goes to the
    // held line, whose wait for a CPU may be where it was.
    #[test]
    fn a_busy_poll_s_own_work_takes_only_what_it_ran_and_the_held_poll_the_rest() {
        let waits = [
            wait(WaitKind::Held, 88, None, (10 * MS, 10 * MS, 40 * MS)),
            busy(2531, 4, (10, 20)),
        ];
        assert_eq!(
            placed(late_step(Step::State, None, 40), Vec::new(), &waits),
            (
                Stage::Start,
                vec![
                    (
                        format!(
                            "held: a poll of the task spawned at {} held its worker",
                            at(88)
                        ),
                        26
                    ),
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2531)
                        ),
                        4
                    ),
                ]
            )
        );
    }

    // a step ready at 10 ms and started at 40, beside two busy polls. one, from 0 to 20, ran on
    // its CPU at least 15 ms of its 20, so at least 5 of them inside the stretch, since 10 of its
    // wall are before it. the other, from 25 to 30, has a line that says nothing of its CPU, as a
    // trace from before lines said. no time off its CPU reads as either one's work.
    #[test]
    fn a_busy_poll_s_own_work_inside_a_stretch_is_only_what_its_readings_prove_there() {
        let unread = wait(WaitKind::Busy, 2600, None, (25 * MS, 25 * MS, 30 * MS));
        let waits = [busy(2531, 15, (0, 20)), unread];
        assert_eq!(
            placed(late_step(Step::State, None, 40), Vec::new(), &waits),
            (
                Stage::Start,
                vec![
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2531)
                        ),
                        5
                    ),
                    (
                        format!(
                            "polled: a poll of the task from {} that ran or was off its CPU",
                            at(2531)
                        ),
                        5
                    ),
                    (
                        format!(
                            "polled: a poll of the task from {} that ran or was off its CPU",
                            at(2600)
                        ),
                        5
                    ),
                    ("unaccounted".to_owned(), 15),
                ]
            )
        );
    }

    // a watched poll from 10 to 30 with one inside it from 15 to 25: the inner one ran 10 ms on
    // its CPU, the outer's own work at least 5 of its own 10. the inner's own work is the inner
    // one's, though the outer's line covers it too.
    #[test]
    fn a_busy_poll_inside_another_keeps_its_own_work() {
        let waits = [busy(2531, 5, (10, 30)), busy(2600, 10, (15, 25))];
        assert_eq!(
            placed(late_step(Step::State, None, 40), Vec::new(), &waits),
            (
                Stage::Start,
                vec![
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2600)
                        ),
                        10
                    ),
                    (
                        format!(
                            "busy: a poll of the task from {} working on its CPU",
                            at(2531)
                        ),
                        5
                    ),
                    (
                        format!(
                            "polled: a poll of the task from {} that ran or was off its CPU",
                            at(2531)
                        ),
                        5
                    ),
                    ("unaccounted".to_owned(), 10),
                ]
            )
        );
    }

    // a step at the build's end, after its quiet's grant, is the end stage's, and its stretch
    // with no line over it is unaccounted whole.
    #[test]
    fn a_stretch_no_line_covers_is_unaccounted_whole() {
        let quiet = Release::Queued {
            resource: Resource::Quiet,
            asked_ns: 5 * MS,
            granted_ns: 5 * MS,
            asked_runtime_thread: None,
            granted_runtime_thread: None,
        };
        let others = vec![span(
            Step::Results,
            None,
            (6 * MS, 7 * MS),
            vec![Release::Start, quiet],
        )];
        assert_eq!(
            placed(late_step(Step::State, None, 30), others, &[]),
            (Stage::End, vec![("unaccounted".to_owned(), 20)])
        );
    }

    // every span has its stage and ready time in the timeline, in the spans' order.
    #[test]
    fn the_timeline_has_every_step_ready_when_its_data_was() {
        let spans = [
            span(Step::Planning, None, (0, 10 * MS), vec![Release::Start]),
            late_step(Step::State, None, 30),
        ];
        let timed = timeline(&spans);
        assert_eq!(
            timed
                .iter()
                .map(|timed| (timed.stage, timed.ready_ns, timed.start_ns))
                .collect::<Vec<_>>(),
            [(Stage::Start, 0, 0), (Stage::Start, 10 * MS, 30 * MS)]
        );
    }
}
