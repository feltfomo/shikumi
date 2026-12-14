//! the end of each of a job's Shikumi builds: from its last tool's exit, or for a build whose
//! units ran no tool its last unit step's end, to the end of its last span, what each step spent
//! inside that stretch, what no span covers by the wait lines over it, and what neither covers,
//! printed as the remainder. a build that added its outputs in one batch at its end shows it here
//! as an `output-add` stretch after the last tool, where adds made as each unit finished are over
//! by then.

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_trace::{Cause, Line, Step, WaitLine};

use crate::record::Record;

/// what a build's tail is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// the last tool any unit ran exited.
    Tool,
    /// no unit ran a tool, as in a no-op, so the last of its units' steps ended.
    UnitStep,
}

/// one build's stretch after its last tool, or its last unit step where it ran none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    pub after: After,
    /// when the stretch starts, as `after` says.
    pub from_ns: u64,
    /// when the build's last span ended.
    pub end_ns: u64,
    /// each step's time inside the stretch, its own spans' overlaps merged so a step running
    /// twice at once counts once, in step order.
    pub steps: Vec<(Step, u64)>,
    /// the stretch any span covers, every step's merged.
    pub covered_ns: u64,
    /// the stretch no span covers placed on the wait lines over it, as the trace places a late
    /// step's stretch, by cause, the most first; what none covers is the remainder.
    pub waits: Vec<(Cause, u64)>,
}

impl Tail {
    pub fn length_ns(&self) -> u64 {
        self.end_ns.saturating_sub(self.from_ns)
    }

    /// what no span or wait covers.
    pub fn remainder_ns(&self) -> u64 {
        let waited: u64 = self.waits.iter().map(|(_, ns)| ns).sum();
        self.length_ns()
            .saturating_sub(self.covered_ns)
            .saturating_sub(waited)
    }
}

/// one kept build of a job, by the record it belongs to.
#[derive(Debug, Clone)]
pub struct Build {
    pub row: String,
    pub candidate: String,
    pub round: u32,
    /// none for a build none of whose units ran a step.
    pub tail: Option<Tail>,
}

/// the summed length of `intervals` clipped to `[from, to]`, overlaps counted once.
fn merged_within(mut intervals: Vec<(u64, u64)>, from: u64, to: u64) -> u64 {
    intervals.retain_mut(|(start, end)| {
        *start = (*start).max(from);
        *end = (*end).min(to);
        start < end
    });
    crate::perf_data::covered_ns(&intervals)
}

/// `lines`' stretch after the last tool's exit, or after its last unit step's end where no unit
/// said when its tool ran; none when no unit ran a step either.
pub fn of_lines(lines: &[Line]) -> Option<Tail> {
    let mut last_tool_ns = None;
    let mut last_unit_ns = None;
    let mut end_ns = 0;
    let mut spans: BTreeMap<Step, Vec<(u64, u64)>> = BTreeMap::new();
    let mut waits: Vec<WaitLine> = Vec::new();
    for line in lines {
        if let Some(wait) = line.wait() {
            waits.push(wait.clone());
            continue;
        }
        match line {
            Line::Unit(unit) => {
                if let Some(tool) = unit.tool {
                    last_tool_ns =
                        Some(last_tool_ns.map_or(tool.end_ns, |at: u64| at.max(tool.end_ns)));
                }
            }
            Line::Span(span) => {
                end_ns = end_ns.max(span.end_ns());
                if span.unit().is_some() {
                    last_unit_ns =
                        Some(last_unit_ns.map_or(span.end_ns(), |at: u64| at.max(span.end_ns())));
                }
                spans
                    .entry(span.step())
                    .or_default()
                    .push((span.start_ns(), span.end_ns()));
            }
            _ => {}
        }
    }
    let (after, from_ns) = match (last_tool_ns, last_unit_ns) {
        (Some(at), _) => (After::Tool, at),
        (None, Some(at)) => (After::UnitStep, at),
        (None, None) => return None,
    };
    let end_ns = end_ns.max(from_ns);
    let all: Vec<(u64, u64)> = spans.values().flatten().copied().collect();
    let covered_ns = merged_within(all.clone(), from_ns, end_ns);
    let waits = shikumi_trace::place_uncovered(
        &waits,
        &crate::perf_data::uncovered(&all, (from_ns, end_ns)),
    )
    .into_iter()
    .filter(|(cause, _)| *cause != Cause::Unaccounted)
    .collect();
    let steps = spans
        .into_iter()
        .map(|(step, intervals)| (step, merged_within(intervals, from_ns, end_ns)))
        .filter(|(_, ns)| *ns > 0)
        .collect();
    Some(Tail {
        after,
        from_ns,
        end_ns,
        steps,
        covered_ns,
        waits,
    })
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, its tail, in
/// `records`' order. the traces are read on the pool.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    crate::traces::each_kept(records, traces, |record, kept| {
        Ok(Some(Build {
            row: record.scenario().name(),
            tail: of_lines(&kept.lines),
            candidate: kept.candidate,
            round: record.iteration(),
        }))
    })
}

/// a line per build: its stretch after the last tool or unit step, each step's part of it, and
/// the remainder.
pub fn render(builds: &[Build]) -> String {
    let seconds = |ns: u64| ns as f64 / 1e9;
    let mut out = String::from(
        "round row candidate: from the last tool's exit, or the last unit step's end where no unit \
         ran a tool, to the last span's end, s; each step's part of it; what no span covers, by \
         the wait lines over it; what neither covers\n",
    );
    for build in builds {
        let head = format!("{} {} {}", build.round, build.row, build.candidate);
        let Some(tail) = &build.tail else {
            out.push_str(&format!("{head}: no unit ran a step\n"));
            continue;
        };
        let steps: Vec<String> = tail
            .steps
            .iter()
            .map(|(step, ns)| format!("{step} {:.3}", seconds(*ns)))
            .collect();
        let after = match tail.after {
            After::Tool => "the last tool",
            After::UnitStep => "the last unit's step",
        };
        let waits: String = tail
            .waits
            .iter()
            .map(|(what, ns)| format!("; {what} {:.3}", seconds(*ns)))
            .collect();
        out.push_str(&format!(
            "{head}: {:.3} after {after} at {:.3}; {}{waits}; remainder {:.3}\n",
            seconds(tail.length_ns()),
            seconds(tail.from_ns),
            if steps.is_empty() {
                "no span".to_owned()
            } else {
                steps.join(", ")
            },
            seconds(tail.remainder_ns())
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::units::tests::{S, derived, unit};

    fn span(step: &str, unit: Option<&str>, start: u64, end: u64) -> Line {
        let step = Step::named(step).expect("a step the trace names");
        crate::trace_text::started(step, unit, (start, end))
    }

    // a planted build whose last tool exits at 10 s and whose spans run to 14 s comes back as a
    // 4 s stretch: two overlapping output adds counted once, a rooting span, and the second no
    // span covers as the remainder, so the parts add up to the stretch.
    #[test]
    fn the_stretch_after_the_last_tool_adds_up_by_step_with_its_remainder() {
        let lines = [
            unit("a-0.1.0-codegen", Some((true, true)), Some((0, 6 * S))),
            derived("b-0.1.0-build-run", (2 * S, 10 * S)),
            span("compile", Some("a-0.1.0-codegen"), 0, 6 * S),
            span("output-add", Some("a-0.1.0-codegen"), 9 * S, 11 * S),
            span("output-add", Some("b-0.1.0-build-run"), 10 * S, 12 * S),
            span("rooting", None, 13 * S, 14 * S),
        ];
        let tail = of_lines(&lines).unwrap();
        assert_eq!(
            (tail.after, tail.from_ns, tail.end_ns),
            (After::Tool, 10 * S, 14 * S)
        );
        assert_eq!(tail.steps, [(Step::OutputAdd, 2 * S), (Step::Rooting, S)]);
        assert_eq!((tail.covered_ns, tail.remainder_ns()), (3 * S, S));
        let rendered = render(&[Build {
            row: "cold".to_owned(),
            candidate: "shikumi".to_owned(),
            round: 0,
            tail: Some(tail),
        }]);
        assert!(
            rendered.contains(
                "0 cold shikumi: 4.000 after the last tool at 10.000; output-add 2.000, rooting \
                 1.000; remainder 1.000"
            ),
            "{rendered}"
        );
    }

    // a planted no-op, whose one unit ran no tool and whose last unit step, its decision, ends at
    // 1 s, is read from there: naming 1 s, install half a second, and the half second between
    // them the remainder.
    #[test]
    fn a_build_without_a_tool_is_read_from_its_last_unit_step() {
        let lines = [
            span("state", None, 0, S / 2),
            span("drv-synthesis", Some("a-0.1.0-codegen"), S / 2, S),
            span("naming", None, S, 2 * S),
            span("install", None, 5 * S / 2, 3 * S),
        ];
        let rendered = render(&[Build {
            row: "no-op".to_owned(),
            candidate: "shikumi".to_owned(),
            round: 0,
            tail: of_lines(&lines),
        }]);
        assert!(
            rendered.contains(
                "0 no-op shikumi: 2.000 after the last unit's step at 1.000; naming 1.000, \
                 install 0.500; remainder 0.500"
            ),
            "{rendered}"
        );
    }

    // the same no-op with a job from x.rs:1 from 2.1 to 2.4 s, between naming and install: the
    // stretch no span covers is that job's where it ran, and the remainder only what neither
    // covers.
    #[test]
    fn a_tail_s_stretch_no_span_covers_is_placed_on_its_waits() {
        let wait: Line = serde_json::from_value(serde_json::json!({
            "kind": "wait", "on": "job", "site": {"file": "x.rs", "line": 1}, "what": null,
            "task": 6, "asked_ns": 21 * S / 10, "began_ns": 21 * S / 10, "ended_ns": 24 * S / 10
        }))
        .unwrap();
        let lines = [
            span("drv-synthesis", Some("a-0.1.0-codegen"), S / 2, S),
            span("naming", None, S, 2 * S),
            wait,
            span("install", None, 5 * S / 2, 3 * S),
        ];
        let rendered = render(&[Build {
            row: "no-op".to_owned(),
            candidate: "shikumi".to_owned(),
            round: 0,
            tail: of_lines(&lines),
        }]);
        assert!(
            rendered.contains(
                "0 no-op shikumi: 2.000 after the last unit's step at 1.000; naming 1.000, \
                 install 0.500; job: running, from x.rs:1 0.300; remainder 0.200"
            ),
            "{rendered}"
        );
    }

    // a build none of whose units ran a step has no stretch to read.
    #[test]
    fn a_build_without_a_unit_step_has_no_tail() {
        assert_eq!(of_lines(&[span("state", None, 0, S)]), None);
    }
}
