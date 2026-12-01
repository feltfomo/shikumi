//! a build's timeline as its trace records it: each step in its stage, when it was ready to start,
//! when it started and when it ended, and each stretch a step waited past the late bound placed
//! on what the trace says was waited on over it. one rule places an instant: the wait that says
//! most of what held it, of the step's own task or a poll that held every task, then another
//! program's work, and what nothing covers is unaccounted, so a stretch's parts always add up to
//! it.

use std::fmt;

use shikumi_contract::Text;

use crate::{
    Activity, Late, Span, SpanId, Stage, Step, WaitKind, WaitLine, WakeSite, past_bound, quiet_ns,
    ready_ns, stage,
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
    /// a poll that held the runtime's thread.
    Wait {
        kind: WaitKind,
        site: Option<WakeSite>,
        what: Option<Text>,
    },
    /// a job handed to its pool and not yet taken up by one of the pool's threads.
    Hop { site: Option<WakeSite> },
    /// another program's work, the daemon's or a compiler's, as a span of `step` times it.
    Program { activity: Activity, step: Step },
    /// what no line of the trace covers.
    Unaccounted,
}

impl Cause {
    /// which cause an instant two lines cover goes to, the lower first. a poll holding the
    /// runtime's thread held everything waiting to run there. the database's retries, a lock's
    /// take and a sleep are each made inside a job, so they say more of its time than the job
    /// does. a job's run comes before another's wait for a thread, and every wait of the build's
    /// own before another program's work, which the build may not have been waiting on.
    fn rank(&self) -> u8 {
        match self {
            Self::Wait {
                kind: WaitKind::Busy,
                ..
            } => 0,
            Self::Wait {
                kind: WaitKind::Database,
                ..
            } => 1,
            Self::Wait {
                kind: WaitKind::Lock,
                ..
            } => 2,
            Self::Wait {
                kind: WaitKind::Sleep,
                ..
            } => 3,
            Self::Wait {
                kind: WaitKind::Job,
                ..
            } => 4,
            Self::Hop { .. } => 5,
            Self::Program { .. } => 6,
            Self::Unaccounted => 7,
        }
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let site = |site: &Option<WakeSite>| match site {
            Some(site) => format!("{}:{}", site.file, site.line),
            None => "an unnamed call".to_owned(),
        };
        match self {
            Self::Wait {
                kind: WaitKind::Busy,
                site: at,
                ..
            } => write!(f, "busy: a poll of the task from {}", site(at)),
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
    /// each cause and its time, the most first and unaccounted time last; they add up to the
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
/// another program's work for its own unit or the whole build. `spans` and `waits` are one read
/// trace's.
pub fn place(spans: &[Span], waits: &[WaitLine]) -> Vec<Placed> {
    let quiet = quiet_ns(spans);
    let covering = Covering::new(spans, waits);
    past_bound(spans)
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

/// a stretch some line covers, with its cause.
#[derive(Debug)]
struct Covered {
    start_ns: u64,
    end_ns: u64,
    cause: Cause,
    whose: Whose,
}

/// which late steps a covered stretch can be a part of.
#[derive(Debug)]
enum Whose {
    /// any step's: a poll that held the runtime's thread held every task waiting to run on it.
    Any,
    /// only a step of the same watched task: a job, a sleep, a lock's take or a retry is a wait
    /// of the task it was made for, and of no other, though it runs beside them all.
    Task(Option<u64>),
    /// another program's work, as the span at this index times it, for its unit or the whole
    /// build: a step of that unit, or any step where it's the build's, but never its own span.
    Program(usize, Option<Text>),
}

impl Whose {
    /// whether the late span at `index`, for `unit` and recorded for `task`, can take it.
    fn takes(&self, index: usize, unit: Option<&Text>, task: Option<u64>) -> bool {
        match self {
            Self::Any => true,
            Self::Task(made_for) => made_for.is_some() && *made_for == task,
            Self::Program(span, of) => *span != index && (of.is_none() || of.as_ref() == unit),
        }
    }
}

/// every stretch a trace's lines cover, by its start, with the longest: a late stretch looks only
/// among those starting no earlier than its own start less that, so placing every late step costs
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
                WaitKind::Busy => Whose::Any,
                WaitKind::Job | WaitKind::Lock | WaitKind::Database | WaitKind::Sleep => {
                    Whose::Task(wait.task())
                }
            };
            if wait.kind() == WaitKind::Job && wait.began_ns() > wait.asked_ns() {
                covered.push(Covered {
                    start_ns: wait.asked_ns(),
                    end_ns: wait.began_ns(),
                    cause: Cause::Hop { site: site.clone() },
                    whose: whose(),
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
    /// `task`, cut where any line it can take starts or ends, each piece given to the
    /// lowest-ranked cause covering all of it, the pieces summed by cause.
    pub(crate) fn parts(
        &self,
        index: usize,
        (unit, task): (Option<&Text>, Option<u64>),
        from_ns: u64,
        to_ns: u64,
    ) -> Vec<(Cause, u64)> {
        let first = self
            .covered
            .partition_point(|covered| covered.start_ns < from_ns.saturating_sub(self.longest_ns));
        let over: Vec<&Covered> = self.covered[first..]
            .iter()
            .take_while(|covered| covered.start_ns < to_ns)
            .filter(|covered| covered.end_ns > from_ns)
            .filter(|covered| covered.whose.takes(index, unit, task))
            .collect();
        let mut cuts: Vec<u64> = over
            .iter()
            .flat_map(|covered| [covered.start_ns, covered.end_ns])
            .filter(|ns| (from_ns..to_ns).contains(ns))
            .chain([from_ns, to_ns])
            .collect();
        cuts.sort_unstable();
        cuts.dedup();
        let mut parts: Vec<(Cause, u64)> = Vec::new();
        for piece in cuts.windows(2) {
            let (start, end) = (piece[0], piece[1]);
            let cause = over
                .iter()
                .filter(|covered| covered.start_ns <= start && end <= covered.end_ns)
                .map(|covered| &covered.cause)
                .min_by_key(|cause| cause.rank())
                .unwrap_or(&Cause::Unaccounted);
            match parts.iter_mut().find(|(seen, _)| seen == cause) {
                Some((_, ns)) => *ns += end - start,
                None => parts.push((cause.clone(), end - start)),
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
    /// span ends at 10 ms and releases it, beside `others` and `waits`; the parts add up to the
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
        let placed = place(&spans, waits);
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

    // a session's seeding, ready at 10 ms and started at 40: a poll holds the runtime's thread
    // to 15, then a job runs from 15 to 40, the database's handler retrying in it to 25 and a
    // sleep from 25. the job's run is covered all through by what it did.
    #[test]
    fn a_busy_poll_a_database_retry_and_a_sleep_come_back_over_the_job_they_were_in() {
        let waits = [
            wait(WaitKind::Busy, 2531, None, (10 * MS, 10 * MS, 15 * MS)),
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
                    (format!("busy: a poll of the task from {}", at(2531)), 5),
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
            wait(WaitKind::Busy, 2531, None, (10 * MS, 10 * MS, 15 * MS)).with_task(other),
            wait(WaitKind::Job, 312, None, (20 * MS, 20 * MS, 30 * MS)),
        ];
        assert_eq!(
            placed(late_step(Step::State, None, 40), Vec::new(), &waits),
            (
                Stage::Start,
                vec![
                    (format!("job: running, from {}", at(312)), 10),
                    (format!("busy: a poll of the task from {}", at(2531)), 5),
                    ("unaccounted".to_owned(), 15),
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
            wait(WaitKind::Busy, 2531, None, (20 * MS, 20 * MS, 25 * MS)),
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
                    (format!("busy: a poll of the task from {}", at(2531)), 5),
                    ("unaccounted".to_owned(), 15),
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
