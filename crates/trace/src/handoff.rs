//! each handoff on a build's critical path, where one unit's output releases the next unit, cut at
//! four moments: the program saying its output is written, the output's release, the dependent's
//! being ready, and its start. each stretch between says what held it, from the trace's lines.

use crate::release::{Activity, Release, Resource, path, ready_ns};
use crate::timeline::{Cause, Covering};
use crate::{SetupPart, Span, Step, UnitLine, WaitLine};
use shikumi_contract::Text;

/// where a handoff's first moment comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    /// the unit's tool exited, as its program read the clock.
    ToolExit,
    /// the builder read rustc's notice that a fused pair's metadata is written, as its release part
    /// says, or for a trace without one, the sandbox read the builder's line that it's released.
    /// what the trace can't see is the time between rustc writing the notice and the read.
    MetadataRead,
    /// the step that released the dependent ended, for a unit whose program said nothing of its tool.
    StepEnd,
}

/// one handoff on the critical path, its moments in monotonic nanoseconds after the trace's start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub from: Text,
    pub to: Text,
    pub written: Written,
    pub written_ns: u64,
    pub released_ns: u64,
    pub ready_ns: u64,
    pub start_ns: u64,
    /// the builder's release of a fused pair's metadata: copying it and what rustc read, from its
    /// read of rustc's notice to its saying so.
    pub release: Option<(u64, u64)>,
    /// the releasing unit's steps over the stretch from written to released, each with its time,
    /// apart from its program's own span, which runs on beside a fused pair's release.
    pub after_written: Vec<(Step, u64)>,
    /// the resources the dependent queued for between its release and its being ready.
    pub queued: Vec<(Resource, u64)>,
    /// what the stretch from ready to start went to, as a late step's parts.
    pub before_start: Vec<(Cause, u64)>,
}

impl Handoff {
    /// from the program saying its output is written to the dependent's start.
    pub fn ns(&self) -> u64 {
        self.start_ns.saturating_sub(self.written_ns)
    }
}

/// every handoff on the critical path of `spans`, from its start to its end; `units` and `waits`
/// are the same trace's.
pub fn handoffs(spans: &[Span], units: &[UnitLine], waits: &[WaitLine]) -> Vec<Handoff> {
    let legs = path(spans);
    let covering = Covering::new(spans, waits);
    let mut handoffs = Vec::new();
    // the legs run from the path's end back; each leg after another on the list released it.
    for pair in legs.windows(2) {
        let (to_leg, from_leg) = (&pair[0], &pair[1]);
        let (to, from) = (&spans[to_leg.span], &spans[from_leg.span]);
        let (Some(to_unit), Some(from_unit)) = (to.unit(), from.unit()) else {
            continue;
        };
        if to_unit == from_unit {
            continue;
        }
        let partway = to.released().iter().find_map(|release| match release {
            Release::Partway { unit, at_ns, .. } if unit == from_unit => Some(*at_ns),
            _ => None,
        });
        let line = units.iter().find(|line| &line.unit == from_unit);
        let tool = line.and_then(|line| line.tool.as_ref());
        let release = line
            .and_then(|line| {
                line.parts
                    .iter()
                    .find(|part| part.part() == SetupPart::Release)
            })
            .map(|part| (part.start_ns(), part.end_ns()))
            .filter(|_| partway.is_some());
        let (written, written_ns) = match (partway, tool) {
            (Some(at), _) => (
                Written::MetadataRead,
                release.map_or(at, |(read, _)| read.min(at)),
            ),
            (None, Some(tool)) if tool.end_ns <= to_leg.data_ns => (Written::ToolExit, tool.end_ns),
            _ => (Written::StepEnd, from.end_ns()),
        };
        let released_ns = to_leg.data_ns.max(written_ns);
        let ready = ready_ns(spans, to).max(released_ns);
        let start_ns = to.start_ns().max(ready);
        let mut after_written: Vec<(Step, u64)> = Vec::new();
        let program = |span: &&Span| {
            written == Written::MetadataRead
                && Activity::of(span.step(), false) == Activity::Program
        };
        for span in spans
            .iter()
            .filter(|span| span.unit() == Some(from_unit))
            .filter(|span| !program(span))
        {
            let (a, b) = (
                span.start_ns().max(written_ns),
                span.end_ns().min(released_ns),
            );
            if b > a {
                match after_written
                    .iter_mut()
                    .find(|(step, _)| *step == span.step())
                {
                    Some((_, ns)) => *ns += b - a,
                    None => after_written.push((span.step(), b - a)),
                }
            }
        }
        let mut queued: Vec<(Resource, u64)> = Vec::new();
        for wait in &to_leg.waits {
            let ns = wait.to.saturating_sub(wait.from);
            match queued
                .iter_mut()
                .find(|(resource, _)| *resource == wait.resource)
            {
                Some((_, sum)) => *sum += ns,
                None => queued.push((wait.resource, ns)),
            }
        }
        handoffs.push(Handoff {
            from: from_unit.clone(),
            to: to_unit.clone(),
            written,
            written_ns,
            release,
            released_ns,
            ready_ns: ready,
            start_ns,
            after_written,
            queued,
            before_start: covering.parts(to_leg.span, (to.unit(), to.task()), ready, start_ns),
        });
    }
    handoffs.reverse();
    handoffs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Interval, Outcome, SpanId};

    const MS: u64 = 1_000_000;

    fn span(step: Step, unit: &str, (start, end): (u64, u64), released: Vec<Release>) -> Span {
        Span::new(
            step,
            Some(Text::new(unit).unwrap()),
            start * MS,
            end * MS,
            released,
        )
        .unwrap()
    }

    fn unit(name: &str, tool: Option<(u64, u64)>) -> UnitLine {
        UnitLine {
            unit: Text::new(name).unwrap(),
            outcome: Outcome::Reused,
            tool: tool.map(|(start, end)| Interval {
                start_ns: start * MS,
                end_ns: end * MS,
            }),
            parts: Vec::new(),
            holds: Vec::new(),
            ran_out: None,
            session_ran_out: None,
            irreproducible: None,
        }
    }

    // a's tool exits at 8 ms, its output is added by 10, and b starts at 13 though it was ready at
    // 10: the handoff comes back with each stretch where it was planted, the add after the tool
    // and the 3 ms before b's start, which no line covers.
    #[test]
    fn a_handoff_s_stretches_come_back_where_they_were_planted() {
        let spans = [
            span(Step::Compile, "a", (0, 8), vec![Release::Start]),
            span(
                Step::OutputAdd,
                "a",
                (8, 10),
                vec![Release::After { span: SpanId(0) }],
            ),
            span(
                Step::Compile,
                "b",
                (13, 20),
                vec![Release::After { span: SpanId(1) }],
            ),
        ];
        let handoffs = handoffs(&spans, &[unit("a", Some((1, 8)))], &[]);
        let [handoff] = &handoffs[..] else {
            panic!("not one handoff: {handoffs:?}");
        };
        assert_eq!(
            (
                handoff.written,
                handoff.written_ns,
                handoff.released_ns,
                handoff.ready_ns,
                handoff.start_ns
            ),
            (Written::ToolExit, 8 * MS, 10 * MS, 10 * MS, 13 * MS)
        );
        assert_eq!(handoff.after_written, [(Step::OutputAdd, 2 * MS)]);
        assert_eq!(handoff.before_start, [(Cause::Unaccounted, 3 * MS)]);
        assert_eq!(handoff.ns(), 5 * MS);
    }

    // a fused pair's metadata unit is released part way through its codegen unit's run. the
    // builder read rustc's notice at 2 ms and said it had released at 4, and a delay planted
    // between that and the copy's end at 9 comes back: the handoff starts at the builder's read,
    // its release is its own stretch, and the codegen running on beside it isn't the handoff's.
    #[test]
    fn a_fused_pair_s_handoff_starts_at_the_metadata_line_read() {
        let partway = Release::Partway {
            step: Step::Compile,
            unit: Text::new("a").unwrap(),
            at_ns: 4 * MS,
        };
        let spans = [
            span(Step::Compile, "a", (0, 20), vec![Release::Start]),
            span(Step::OutputAdd, "a", (4, 9), vec![partway.clone()]),
            span(
                Step::Compile,
                "b",
                (9, 25),
                vec![partway, Release::After { span: SpanId(1) }],
            ),
        ];
        let mut codegen = unit("a", Some((1, 20)));
        codegen.parts.push(crate::Part {
            part: SetupPart::Release,
            start_ns: 2 * MS,
            end_ns: 4 * MS,
            unmounted: None,
        });
        let handoffs = handoffs(&spans, &[codegen], &[]);
        let handoff = handoffs
            .iter()
            .find(|handoff| handoff.to.as_str() == "b")
            .unwrap_or_else(|| panic!("no handoff to b: {handoffs:?}"));
        assert_eq!(
            (
                handoff.written,
                handoff.written_ns,
                handoff.release,
                handoff.released_ns
            ),
            (
                Written::MetadataRead,
                2 * MS,
                Some((2 * MS, 4 * MS)),
                9 * MS
            )
        );
        assert_eq!(handoff.after_written, [(Step::OutputAdd, 5 * MS)]);
    }
}
