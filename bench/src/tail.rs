//! the end of each of a job's Shikumi builds: from its last tool's exit to the end of its last
//! span, what each step spent inside that stretch, and what no span covers, printed as the
//! remainder. a build that added its outputs in one batch at its end shows it here as an
//! `output-add` stretch after the last tool, where adds made as each unit finished are over by
//! then.

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Line, Step};

use crate::record::Record;

/// one build's stretch after its last tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    /// when the last tool any unit ran exited.
    pub last_tool_ns: u64,
    /// when the build's last span ended.
    pub end_ns: u64,
    /// each step's time inside the stretch, its own spans' overlaps merged so a step running
    /// twice at once counts once, in step order.
    pub steps: Vec<(Step, u64)>,
    /// the stretch any span covers, every step's merged.
    pub covered_ns: u64,
}

impl Tail {
    pub fn length_ns(&self) -> u64 {
        self.end_ns.saturating_sub(self.last_tool_ns)
    }

    /// what no span covers.
    pub fn remainder_ns(&self) -> u64 {
        self.length_ns().saturating_sub(self.covered_ns)
    }
}

/// one kept build of a job, by the record it belongs to.
#[derive(Debug, Clone)]
pub struct Build {
    pub row: String,
    pub candidate: String,
    pub round: u32,
    /// none for a build whose units ran no tool.
    pub tail: Option<Tail>,
}

/// the summed length of `intervals` clipped to `[from, to]`, overlaps counted once.
fn merged_within(mut intervals: Vec<(u64, u64)>, from: u64, to: u64) -> u64 {
    intervals.retain_mut(|(start, end)| {
        *start = (*start).max(from);
        *end = (*end).min(to);
        start < end
    });
    intervals.sort_unstable();
    let mut total = 0;
    let mut open: Option<(u64, u64)> = None;
    for (start, end) in intervals {
        open = match open {
            Some((at, until)) if start <= until => Some((at, until.max(end))),
            Some((at, until)) => {
                total += until - at;
                Some((start, end))
            }
            None => Some((start, end)),
        };
    }
    total + open.map_or(0, |(at, until)| until - at)
}

/// `lines`' stretch after the last tool's exit; none when no unit said when its tool ran.
pub fn of_lines(lines: &[Line]) -> Option<Tail> {
    let mut last_tool_ns = None;
    let mut end_ns = 0;
    let mut spans: BTreeMap<Step, Vec<(u64, u64)>> = BTreeMap::new();
    for line in lines {
        match line {
            Line::Unit(unit) => {
                if let Some(tool) = unit.tool {
                    last_tool_ns =
                        Some(last_tool_ns.map_or(tool.end_ns, |at: u64| at.max(tool.end_ns)));
                }
            }
            Line::Span(span) => {
                end_ns = end_ns.max(span.end_ns());
                spans
                    .entry(span.step())
                    .or_default()
                    .push((span.start_ns(), span.end_ns()));
            }
            _ => {}
        }
    }
    let last_tool_ns = last_tool_ns?;
    let end_ns = end_ns.max(last_tool_ns);
    let covered_ns = merged_within(
        spans.values().flatten().copied().collect(),
        last_tool_ns,
        end_ns,
    );
    let steps = spans
        .into_iter()
        .map(|(step, intervals)| (step, merged_within(intervals, last_tool_ns, end_ns)))
        .filter(|(_, ns)| *ns > 0)
        .collect();
    Some(Tail {
        last_tool_ns,
        end_ns,
        steps,
        covered_ns,
    })
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, its tail, in
/// `records`' order. the traces are read on the pool.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    let kept: Vec<Option<Build>> = records
        .par_iter()
        .map(|record| {
            let Some(kept) = crate::traces::kept(record, traces)? else {
                return Ok(None);
            };
            Ok(Some(Build {
                row: record.scenario().name(),
                candidate: kept.candidate,
                round: record.iteration(),
                tail: of_lines(&kept.lines),
            }))
        })
        .collect::<Result<_, String>>()?;
    Ok(kept.into_iter().flatten().collect())
}

/// a line per build: its stretch after the last tool, each step's part of it, and the remainder.
pub fn render(builds: &[Build]) -> String {
    let seconds = |ns: u64| ns as f64 / 1e9;
    let mut out = String::from(
        "round row candidate: from the last tool's exit to the last span's end, s; each step's \
         part of it; what no span covers\n",
    );
    for build in builds {
        let head = format!("{} {} {}", build.round, build.row, build.candidate);
        let Some(tail) = &build.tail else {
            out.push_str(&format!("{head}: no unit said when its tool ran\n"));
            continue;
        };
        let steps: Vec<String> = tail
            .steps
            .iter()
            .map(|(step, ns)| format!("{step} {:.3}", seconds(*ns)))
            .collect();
        out.push_str(&format!(
            "{head}: {:.3} after the last tool at {:.3}; {}; remainder {:.3}\n",
            seconds(tail.length_ns()),
            seconds(tail.last_tool_ns),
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
        serde_json::from_value(serde_json::json!({
            "kind": "span", "step": step, "unit": unit, "start_ns": start, "end_ns": end,
            "released": [{"kind": "start"}], "runtime_thread": null
        }))
        .unwrap()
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
        assert_eq!((tail.last_tool_ns, tail.end_ns), (10 * S, 14 * S));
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

    // a build whose units ran no tool has no stretch to read.
    #[test]
    fn a_build_without_a_tool_has_no_tail() {
        assert_eq!(of_lines(&[span("state", None, 0, S)]), None);
    }
}
