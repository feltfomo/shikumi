//! the cores a build kept busy and why the rest sat idle, from a trace's spans and wait lines and
//! the cores the build was given. an idle core while no step was ready is the plan's shape, which
//! Cargo pays too. one while a ready step hadn't started is the build's own overhead. its waiting
//! steps are named with what held each, as [`crate::place`] names a late step's.

use crate::release::{Activity, path};
use crate::timeline::{Cause, Covering, timeline};
use crate::{Span, Step, WaitLine};
use shikumi_contract::Text;

/// how many waiting steps [`idle`] names, the most idle time first.
const NAMED: usize = 10;

/// a build's cores over its wall time, in core-nanoseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idle {
    pub cores: u32,
    /// from the first span's start to the last one's end.
    pub wall_ns: u64,
    /// cores a program ran on, at most `cores` at a time.
    pub busy_ns: u128,
    /// idle cores while no step was ready to start.
    pub shape_ns: u128,
    /// idle cores while some ready step hadn't started.
    pub waiting_ns: u128,
    /// the part of `waiting_ns` while a step on the critical path was among those waiting.
    pub waiting_on_path_ns: u128,
    /// the steps that waited while cores sat idle, the most idle time over their wait first.
    pub waiting: Vec<Waiting>,
}

/// a ready step that hadn't started while cores sat idle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiting {
    pub step: Step,
    pub unit: Option<Text>,
    pub ready_ns: u64,
    pub start_ns: u64,
    /// idle cores over its wait, in core-nanoseconds.
    pub idle_ns: u128,
    pub on_path: bool,
    /// what its wait from ready to start went to, as [`crate::Placed`]'s parts.
    pub parts: Vec<(Cause, u64)>,
}

/// `spans` and `waits`, one read trace's, for a build given `cores`.
pub fn idle(spans: &[Span], waits: &[WaitLine], cores: u32) -> Idle {
    let (Some(first), Some(last)) = (
        spans.iter().map(Span::start_ns).min(),
        spans.iter().map(Span::end_ns).max(),
    ) else {
        return Idle {
            cores,
            wall_ns: 0,
            busy_ns: 0,
            shape_ns: 0,
            waiting_ns: 0,
            waiting_on_path_ns: 0,
            waiting: Vec::new(),
        };
    };
    let on_path: std::collections::BTreeSet<usize> =
        path(spans).into_iter().map(|leg| leg.span).collect();
    let running: Vec<(u64, u64)> = spans
        .iter()
        .filter(|span| Activity::of(span.step(), span.unit().is_none()) == Activity::Program)
        .map(|span| (span.start_ns(), span.end_ns()))
        .collect();
    let waited: Vec<(usize, u64, u64)> = timeline(spans)
        .into_iter()
        .filter(|timed| timed.start_ns > timed.ready_ns)
        .map(|timed| (timed.span.index(), timed.ready_ns, timed.start_ns))
        .collect();
    // every instant the counts change, so each piece between two has one count of each.
    let mut cuts: Vec<u64> = running
        .iter()
        .flat_map(|&(from, to)| [from, to])
        .chain(waited.iter().flat_map(|&(_, from, to)| [from, to]))
        .chain([first, last])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    let changes = |intervals: &mut dyn Iterator<Item = (u64, u64, i64)>| {
        let mut at: Vec<(u64, i64)> = intervals
            .flat_map(|(from, to, by)| [(from, by), (to, -by)])
            .collect();
        at.sort_unstable();
        at
    };
    let ran = changes(&mut running.iter().map(|&(from, to)| (from, to, 1)));
    let wait = changes(&mut waited.iter().map(|&(_, from, to)| (from, to, 1)));
    let path_wait = changes(
        &mut waited
            .iter()
            .filter(|(index, ..)| on_path.contains(index))
            .map(|&(_, from, to)| (from, to, 1)),
    );
    let mut idle = Idle {
        cores,
        wall_ns: last - first,
        busy_ns: 0,
        shape_ns: 0,
        waiting_ns: 0,
        waiting_on_path_ns: 0,
        waiting: Vec::new(),
    };
    // the idle core-time before each cut, so a step's share of it over its wait is a difference.
    let mut idle_before: Vec<u128> = Vec::with_capacity(cuts.len());
    let (mut r, mut w, mut p) = (0usize, 0usize, 0usize);
    let (mut counts, mut sum) = ((0i64, 0i64, 0i64), 0u128);
    for (piece, &at) in cuts.iter().enumerate() {
        idle_before.push(sum);
        while r < ran.len() && ran[r].0 <= at {
            counts.0 += ran[r].1;
            r += 1;
        }
        while w < wait.len() && wait[w].0 <= at {
            counts.1 += wait[w].1;
            w += 1;
        }
        while p < path_wait.len() && path_wait[p].0 <= at {
            counts.2 += path_wait[p].1;
            p += 1;
        }
        let Some(&next) = cuts.get(piece + 1) else {
            break;
        };
        let length = u128::from(next - at);
        let busy = u32::try_from(counts.0.max(0))
            .unwrap_or(u32::MAX)
            .min(cores);
        let free = u128::from(cores - busy) * length;
        idle.busy_ns += u128::from(busy) * length;
        sum += free;
        match (counts.1 > 0, counts.2 > 0) {
            (false, _) => idle.shape_ns += free,
            (true, on) => {
                idle.waiting_ns += free;
                if on {
                    idle.waiting_on_path_ns += free;
                }
            }
        }
    }
    let at = |ns: u64| idle_before[cuts.partition_point(|&cut| cut < ns)];
    let mut waiting: Vec<(u128, usize, u64, u64)> = waited
        .iter()
        .map(|&(index, from, to)| (at(to) - at(from), index, from, to))
        .filter(|(over, ..)| *over > 0)
        .collect();
    waiting.sort_by_key(|&(over, index, ..)| (std::cmp::Reverse(over), index));
    waiting.truncate(NAMED);
    let covering = Covering::new(spans, waits);
    idle.waiting = waiting
        .into_iter()
        .map(|(over, index, from, to)| {
            let span = &spans[index];
            Waiting {
                step: span.step(),
                unit: span.unit().cloned(),
                ready_ns: from,
                start_ns: to,
                idle_ns: over,
                on_path: on_path.contains(&index),
                parts: covering.parts(index, (span.unit(), span.task()), from, to),
            }
        })
        .collect();
    idle
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Release;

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

    // two cores and one compile at a time, each released by the one before as it ends: every idle
    // core-second is the plan's shape, a chain no tool could run wider.
    #[test]
    fn a_chain_on_two_cores_is_idle_for_its_shape_alone() {
        let spans = [
            span(Step::Compile, "a", (0, 10), vec![Release::Start]),
            span(
                Step::Compile,
                "b",
                (10, 20),
                vec![Release::After {
                    span: crate::SpanId(0),
                }],
            ),
        ];
        let idle = idle(&spans, &[], 2);
        assert_eq!(idle.wall_ns, 20 * MS);
        assert_eq!(idle.busy_ns, u128::from(20 * MS));
        assert_eq!(idle.shape_ns, u128::from(20 * MS));
        assert_eq!(idle.waiting_ns, 0);
        assert!(idle.waiting.is_empty(), "{:?}", idle.waiting);
    }

    // two compiles ready at once on two cores, the second started 6 ms late: its 6 ms with a core
    // idle are the build's overhead, named with the step, its wait unaccounted since no line
    // covers it, and on the path, since it ends the build.
    #[test]
    fn a_ready_step_that_starts_late_is_idle_waiting_and_named() {
        let spans = [
            span(Step::Compile, "a", (0, 10), vec![Release::Start]),
            span(Step::Compile, "b", (6, 16), vec![Release::Start]),
        ];
        let idle = idle(&spans, &[], 2);
        assert_eq!(idle.waiting_ns, u128::from(6 * MS), "{idle:?}");
        assert_eq!(idle.waiting_on_path_ns, u128::from(6 * MS), "{idle:?}");
        assert_eq!(idle.shape_ns, u128::from(6 * MS), "{idle:?}");
        let [named] = &idle.waiting[..] else {
            panic!("the late step isn't the one named: {:?}", idle.waiting);
        };
        assert_eq!(
            (named.unit.as_ref().map(Text::as_str), named.idle_ns),
            (Some("b"), u128::from(6 * MS))
        );
        assert!(named.on_path);
        assert_eq!(named.parts, [(Cause::Unaccounted, 6 * MS)]);
    }
}
