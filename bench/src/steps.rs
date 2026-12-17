//! per-step timing inside one measured build. a record's wall time says how long the build took.
//! its buckets say where that time went, one bucket per kind of step the executor paid for. the
//! spans that fill them are the build's own trace, anchored at the instant the record's timer
//! started, so a step that ran before the timer or after it shows up as a span outside the build
//! instead of vanishing. the same spans say what released each step, and [`late`] names every
//! step that waited for something it didn't record.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub use shikumi_trace::Step;
use shikumi_trace::{Finished, Late, Line, Span, Trace};

use shikumi_contract::ContractError;

/// the time one kind of step took inside a measured build. offsets are from the instant the
/// build's timer started. when steps ran concurrently, `total_ns` sums them and can exceed the
/// span they cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bucket {
    /// a step of a record before 17.0 can be one the trace no longer has.
    pub step: crate::retired::RecordedStep,
    /// how many times the step ran.
    pub count: u32,
    /// the summed duration of every run of the step, in nanoseconds.
    pub total_ns: u64,
    /// when the first run of the step started, in nanoseconds after the timer started.
    pub first_start_ns: u64,
    /// when the last run of the step ended, in nanoseconds after the timer started.
    pub last_end_ns: u64,
}

impl Bucket {
    /// the rules a bucket holds against the build it belongs to. a span outside the build's wall
    /// time is a step the timer didn't cover, and a total that no run count could give is a
    /// bucket that wasn't measured.
    pub fn check(&self, wall_time_ns: u64) -> Result<(), ContractError> {
        let fail = |detail: String| {
            Err(ContractError::new(format!(
                "bucket {:?} {detail}",
                self.step
            )))
        };
        if self.count == 0 {
            return fail("ran zero times".to_owned());
        }
        if self.first_start_ns > self.last_end_ns {
            return fail("ends before it starts".to_owned());
        }
        if self.last_end_ns > wall_time_ns {
            return fail(format!(
                "ends at {} ns, after the build's {wall_time_ns} ns: the step ran outside the timer",
                self.last_end_ns
            ));
        }
        let span = self.last_end_ns - self.first_start_ns;
        if self.total_ns > span.saturating_mul(u64::from(self.count)) {
            return fail(format!(
                "sums to {} ns over {} runs inside a {span} ns span",
                self.total_ns, self.count
            ));
        }
        Ok(())
    }
}

/// a finished build's buckets, and how much of the build at least one of them covered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Steps {
    pub buckets: Vec<Bucket>,
    pub covered_ns: u64,
}

/// finishes a build's trace and sums its spans into one bucket per step, in step order. a step
/// that started before the trace is refused, since the record's timer didn't cover it.
pub fn of(trace: Trace) -> Result<Steps, ContractError> {
    let finished = trace
        .finish()
        .map_err(|e| ContractError::new(e.to_string()))?;
    Ok(of_finished(&finished))
}

/// the buckets of a trace that's already finished, such as one that's also written out.
pub fn of_finished(finished: &Finished) -> Steps {
    let mut buckets: BTreeMap<Step, Bucket> = BTreeMap::new();
    for span in &finished.spans {
        let (start_ns, end_ns) = (span.start_ns(), span.end_ns());
        let bucket = buckets.entry(span.step()).or_insert(Bucket {
            step: span.step().into(),
            count: 0,
            total_ns: 0,
            first_start_ns: start_ns,
            last_end_ns: end_ns,
        });
        bucket.count += 1;
        bucket.total_ns += end_ns - start_ns;
        bucket.first_start_ns = bucket.first_start_ns.min(start_ns);
        bucket.last_end_ns = bucket.last_end_ns.max(end_ns);
    }
    Steps {
        buckets: buckets.into_values().collect(),
        covered_ns: finished.covered_ns(),
    }
}

/// every step of a read trace late by [`shikumi_trace::late`]'s rule: it started, or asked for a
/// resource, more than the bound after its recorded reasons allow once its worker's wait for a CPU
/// across that stretch is taken off. a build with any waited for something it didn't say, which
/// fails its row whatever its wall time.
pub fn late(lines: &[Line]) -> Vec<Late> {
    shikumi_trace::late(&spans(lines), &wakes(lines))
}

/// every poll of a read trace that held its worker past the late bound, by
/// [`shikumi_trace::held`]: a step queued behind that worker could wait it out, so a build with
/// any fails its row as one with a late step does.
pub fn held(lines: &[Line]) -> Vec<crate::record::HeldPoll> {
    let waits: Vec<shikumi_trace::WaitLine> =
        lines.iter().filter_map(Line::wait).cloned().collect();
    shikumi_trace::held(&spans(lines), &wakes(lines), &waits)
        .iter()
        .map(crate::record::HeldPoll::of)
        .collect()
}

/// the wake lines of a read trace, in the order it wrote them.
pub fn wakes(lines: &[Line]) -> Vec<shikumi_trace::WakeLine> {
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Wake(wake) => Some(wake.clone()),
            _ => None,
        })
        .collect()
}

/// the spans of a read trace, in the order it wrote them.
pub fn spans(lines: &[Line]) -> Vec<Span> {
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_of_one_step_merge_into_one_bucket() {
        let trace = Trace::starting_at(1_000);
        trace.record(
            Step::Build,
            None,
            &[shikumi_trace::Release::Start],
            1_100,
            1_400,
        );
        let unit = shikumi_trace::UnitName::new("u0000").unwrap();
        trace.record(
            Step::Build,
            Some(&unit),
            &[shikumi_trace::Release::Start],
            1_200,
            1_300,
        );
        trace.record(
            Step::DrvWrite,
            None,
            &[shikumi_trace::Release::Start],
            1_050,
            1_060,
        );
        let steps = of(trace).unwrap();
        // 1050..1060 and 1100..1400 cover 310 ns. the run inside 1200..1300 adds nothing.
        assert_eq!(steps.covered_ns, 310);
        let buckets = steps.buckets;
        assert_eq!(
            buckets,
            [
                Bucket {
                    step: Step::DrvWrite.into(),
                    count: 1,
                    total_ns: 10,
                    first_start_ns: 50,
                    last_end_ns: 60,
                },
                Bucket {
                    step: Step::Build.into(),
                    count: 2,
                    total_ns: 400,
                    first_start_ns: 100,
                    last_end_ns: 400,
                },
            ]
        );
        assert!(buckets.iter().all(|b| b.check(400).is_ok()));
    }

    // the two ways a step escapes its timer: it ran before the timer started, which the trace
    // refuses, or after it stopped, which the bucket's own check refuses against the wall time.
    #[test]
    fn a_step_outside_the_timer_is_refused_either_side() {
        let trace = Trace::starting_at(1_000);
        trace.record(
            Step::Readdress,
            None,
            &[shikumi_trace::Release::Start],
            900,
            1_100,
        );
        let error = of(trace).unwrap_err().to_string();
        assert!(error.contains("before the trace did"), "{error}");

        let trace = Trace::starting_at(1_000);
        trace.record(
            Step::Readdress,
            None,
            &[shikumi_trace::Release::Start],
            1_100,
            2_500,
        );
        let bucket = of(trace).unwrap().buckets[0];
        let error = bucket.check(1_000).unwrap_err().to_string();
        assert!(error.contains("outside the timer"), "{error}");
    }

    #[test]
    fn a_bucket_no_run_count_could_give_is_refused() {
        let bucket = Bucket {
            step: Step::Compile.into(),
            count: 2,
            total_ns: 500,
            first_start_ns: 0,
            last_end_ns: 100,
        };
        assert!(bucket.check(1_000).is_err());
        assert!(Bucket { count: 0, ..bucket }.check(1_000).is_err());
        assert!(
            Bucket {
                first_start_ns: 200,
                ..bucket
            }
            .check(1_000)
            .is_err()
        );
        assert!(
            Bucket {
                total_ns: 150,
                ..bucket
            }
            .check(1_000)
            .is_ok()
        );
    }
}
