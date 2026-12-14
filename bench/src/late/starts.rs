//! how a build's run started its units' tasks, read from their lines: how many units each poll of
//! the run's task started, what starting them cost by its parts, and each late ask's stretch from
//! ready to ask split by its unit's start, into waiting to be spawned, waiting to be polled, and
//! its task's own work before it asked.

use std::collections::{BTreeMap, HashMap};

use shikumi_trace::{Late, Lateness, Line, Started};

/// a build's starts, as [`of`] reads them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Starts {
    /// the units whose lines say how they started.
    pub units: usize,
    /// how many units each poll started, the most first.
    pub per_poll: Vec<u32>,
    /// the units started outside a numbered poll, which no poll's count holds.
    pub unpolled: usize,
    /// the run's work for its units, summed over them.
    pub gathering_ns: u64,
    pub wrapping_ns: u64,
    pub spawning_ns: u64,
    /// the units the run asked admission for before making their tasks, and their waits from
    /// that ask to its grant, summed.
    pub asked: usize,
    pub asked_ns: u64,
    /// every late ask of a unit whose start is known, its stretch split.
    pub asks: Asks,
}

/// late asks of units whose start is known, each with its stretch from ready to ask split by
/// where its unit was then, and how many late asks had no start to split by.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Asks {
    /// late asks of units whose lines don't say how they started.
    pub unknown: usize,
    /// each late ask of a unit whose start is known, in the order the trace names them.
    pub each: Vec<LateAsk>,
}

impl Asks {
    /// the asks' stretches summed by `part`.
    fn sum(&self, part: impl Fn(AskParts) -> u64) -> u64 {
        self.each.iter().map(|ask| part(ask.parts)).sum()
    }
}

/// one late ask: its unit, its step, the resource it asked for first, and its stretch's parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LateAsk {
    pub unit: String,
    pub step: shikumi_trace::Step,
    pub resource: Option<shikumi_trace::Resource>,
    pub parts: AskParts,
}

/// a late ask's stretch from ready to ask, by who asked. each case's parts follow each other and
/// add up to the stretch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskParts {
    /// the run asked before the unit had a task: the run's own work in its poll before it asked.
    ByRun { run_ns: u64 },
    /// the unit's task asked: waiting to be spawned, then to be polled, then its own work.
    FromTask {
        to_spawn_ns: u64,
        to_poll_ns: u64,
        own_ns: u64,
    },
}

impl AskParts {
    pub fn total_ns(self) -> u64 {
        match self {
            Self::ByRun { run_ns } => run_ns,
            Self::FromTask {
                to_spawn_ns,
                to_poll_ns,
                own_ns,
            } => to_spawn_ns + to_poll_ns + own_ns,
        }
    }

    fn run_ns(self) -> u64 {
        match self {
            Self::ByRun { run_ns } => run_ns,
            Self::FromTask { .. } => 0,
        }
    }

    /// waiting to be spawned, to be polled and the task's own work; none for an ask the run made.
    fn task_parts(self) -> (u64, u64, u64) {
        match self {
            Self::ByRun { .. } => (0, 0, 0),
            Self::FromTask {
                to_spawn_ns,
                to_poll_ns,
                own_ns,
            } => (to_spawn_ns, to_poll_ns, own_ns),
        }
    }
}

/// `lines`' starts, and `late`'s asks split by them.
pub(super) fn of(lines: &[Line], late: &[Late]) -> Starts {
    let started: HashMap<&str, Started> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some((unit.unit.as_str(), unit.started?)),
            _ => None,
        })
        .collect();
    let mut polls: BTreeMap<u64, u32> = BTreeMap::new();
    let mut starts = Starts {
        units: started.len(),
        ..Starts::default()
    };
    let length =
        |interval: shikumi_trace::Interval| interval.end_ns.saturating_sub(interval.start_ns);
    for start in started.values() {
        match start.poll {
            Some(poll) => *polls.entry(poll).or_default() += 1,
            None => starts.unpolled += 1,
        }
        starts.gathering_ns += length(start.gathering);
        starts.wrapping_ns += length(start.wrapping);
        starts.spawning_ns += length(start.spawning);
        if let Some(asked) = start.asked {
            starts.asked += 1;
            starts.asked_ns += length(asked);
        }
    }
    starts.per_poll = polls.into_values().collect();
    starts.per_poll.sort_unstable_by(|a, b| b.cmp(a));
    let spans = crate::steps::spans(lines);
    // the resource an ask's span queued for first, which its ask was the ask for.
    let resource = |ask: &Late| {
        spans
            .get(ask.span.index())?
            .released()
            .iter()
            .find_map(|release| match *release {
                shikumi_trace::Release::Queued { resource, .. } => Some(resource),
                _ => None,
            })
    };
    for ask in late.iter().filter(|late| late.what == Lateness::Asked) {
        let Some(start) = ask
            .unit
            .as_ref()
            .and_then(|unit| started.get(unit.as_str()))
        else {
            starts.asks.unknown += 1;
            continue;
        };
        // each part runs from the end of the one before to its own end, each end held inside the
        // stretch, so the parts follow each other whatever order the readings came in.
        let (ready, asked) = (ask.allowed_ns, ask.at_ns.max(ask.allowed_ns));
        // an ask the run made itself, before the unit had a task, waited on the run's own work in
        // its poll: there's no task to spawn or poll before it.
        let parts = if start
            .asked
            .is_some_and(|by_run| ask.at_ns <= by_run.start_ns)
        {
            AskParts::ByRun {
                run_ns: asked - ready,
            }
        } else {
            let spawned = start.spawning.end_ns.clamp(ready, asked);
            let polled = start.polled_ns.clamp(spawned, asked);
            AskParts::FromTask {
                to_spawn_ns: spawned - ready,
                to_poll_ns: polled - spawned,
                own_ns: asked - polled,
            }
        };
        starts.asks.each.push(LateAsk {
            unit: ask
                .unit
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            step: ask.step,
            resource: resource(ask),
            parts,
        });
    }
    starts
}

/// a build's starts as lines of the report.
pub(super) fn render(starts: &Starts) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let asks = &starts.asks;
    let each: String = asks
        .each
        .iter()
        .map(|ask| {
            let head = format!(
                "      {} of {} for {}",
                ask.step.as_str(),
                ask.unit,
                ask.resource
                    .map_or("no resource", |resource| resource.as_str()),
            );
            match ask.parts {
                AskParts::ByRun { run_ns } => format!(
                    "{head}, asked for by the run: the run's own work {:.3} ms\n",
                    ms(run_ns)
                ),
                AskParts::FromTask {
                    to_spawn_ns,
                    to_poll_ns,
                    own_ns,
                } => format!(
                    "{head}, asked from its task: waiting to be spawned {:.3} ms, to be polled \
                     {:.3} ms, its task's own work {:.3} ms\n",
                    ms(to_spawn_ns),
                    ms(to_poll_ns),
                    ms(own_ns)
                ),
            }
        })
        .collect();
    let line = format!(
        "    units started: {} by their lines, in {} polls of the run's task, at most {} in one, \
         and {} outside a numbered poll; starting them, gathering {:.3} ms, wrapping {:.3} ms, \
         spawning {:.3} ms; {} asked for by the run before their tasks, waiting {:.3} ms for \
         their grants\n    late asks by \
         their unit's start: {} asks, {:.3} ms from ready to ask: the run's own work before it \
         asked {:.3} ms, waiting to be spawned {:.3} ms, \
         waiting to be polled {:.3} ms, the task's own work before it asked {:.3} ms; {} late \
         asks of units with no start\n",
        starts.units,
        starts.per_poll.len(),
        starts.per_poll.first().copied().unwrap_or(0),
        starts.unpolled,
        ms(starts.gathering_ns),
        ms(starts.wrapping_ns),
        ms(starts.spawning_ns),
        starts.asked,
        ms(starts.asked_ns),
        asks.each.len(),
        ms(asks.sum(AskParts::total_ns)),
        ms(asks.sum(AskParts::run_ns)),
        ms(asks.sum(|parts| parts.task_parts().0)),
        ms(asks.sum(|parts| parts.task_parts().1)),
        ms(asks.sum(|parts| parts.task_parts().2)),
        asks.unknown
    );
    line + &each
}

#[cfg(test)]
mod tests {
    use super::*;
    use shikumi_trace::Step;

    const MS: u64 = 1_000_000;

    // a unit the run asked admission for before making its task: ready at 10 ms, gathered from 28
    // to its ask at 30, granted at 90, and its task made and spawned from 90 to 92. its late ask's
    // 20 ms is the run's own work before it asked, none of it a wait to be spawned; its gathering
    // is 2 ms, not the 62 ms to its wrapping; and its 60 ms from ask to grant is its own part.
    #[test]
    fn an_ask_the_run_makes_is_a_part_of_its_own() {
        let line: Line = serde_json::from_value(serde_json::json!({
            "kind": "unit", "unit": "a", "outcome": {"kind": "written"},
            "started": {
                "poll": 7, "before": 0,
                "gathering": {"start_ns": 28 * MS, "end_ns": 30 * MS},
                "asked": {"start_ns": 30 * MS, "end_ns": 90 * MS},
                "wrapping": {"start_ns": 90 * MS, "end_ns": 91 * MS},
                "spawning": {"start_ns": 91 * MS, "end_ns": 92 * MS},
                "polled_ns": 93 * MS
            }
        }))
        .unwrap();
        let spans = [
            shikumi_trace::Span::new(
                shikumi_trace::Step::Planning,
                None,
                0,
                10 * MS,
                vec![shikumi_trace::Release::Start],
            )
            .unwrap(),
            shikumi_trace::Span::new(
                shikumi_trace::Step::Hold,
                Some(shikumi_contract::Text::new("a").unwrap()),
                95 * MS,
                96 * MS,
                serde_json::from_value(serde_json::json!([
                    {"kind": "after", "span": 0},
                    {"kind": "queued", "resource": "admission", "asked_ns": 30 * MS,
                     "granted_ns": 90 * MS, "asked_runtime_thread": null,
                     "granted_runtime_thread": null}
                ]))
                .unwrap(),
            )
            .unwrap(),
        ];
        let lines: Vec<Line> = std::iter::once(line)
            .chain(spans.iter().cloned().map(Line::Span))
            .collect();
        let starts = of(&lines, &shikumi_trace::past_bound(&spans, &[]));
        assert_eq!(
            (starts.gathering_ns, starts.asked, starts.asked_ns),
            (2 * MS, 1, 60 * MS)
        );
        assert_eq!(
            starts.asks.each,
            [LateAsk {
                unit: "a".to_owned(),
                step: Step::Hold,
                resource: Some(shikumi_trace::Resource::Admission),
                parts: AskParts::ByRun { run_ns: 20 * MS },
            }]
        );
    }

    // a's validity query was ready at 10 ms and asked for its admission at 30: a was spawned at 15
    // and its task first polled at 22, so the ask waited 5 ms to be spawned, 7 to be polled and 8
    // on the task's own work. a and b were started in one poll, c in the next.
    #[test]
    fn a_late_ask_is_split_by_its_unit_s_start() {
        let started = |poll: u64, before: u32, spawned: u64, polled: u64| {
            serde_json::json!({
                "poll": poll, "before": before,
                "gathering": {"start_ns": spawned * MS - 3 * MS, "end_ns": spawned * MS - 2 * MS},
                "wrapping": {"start_ns": spawned * MS - 2 * MS, "end_ns": spawned * MS - MS},
                "spawning": {"start_ns": spawned * MS - MS, "end_ns": spawned * MS},
                "polled_ns": polled * MS
            })
        };
        let unit = |name: &str, started: serde_json::Value| -> Line {
            serde_json::from_value(serde_json::json!({
                "kind": "unit", "unit": name, "outcome": {"kind": "written"}, "started": started
            }))
            .unwrap()
        };
        let span = |step: &str, unit: Option<&str>, start: u64, released: serde_json::Value| {
            shikumi_trace::Span::new(
                shikumi_trace::Step::named(step).unwrap(),
                unit.map(|unit| shikumi_contract::Text::new(unit).unwrap()),
                start * MS,
                start * MS + MS,
                serde_json::from_value(released).unwrap(),
            )
            .unwrap()
        };
        let spans = [
            shikumi_trace::Span::new(
                shikumi_trace::Step::Planning,
                None,
                0,
                10 * MS,
                vec![shikumi_trace::Release::Start],
            )
            .unwrap(),
            span(
                "validity-query",
                Some("a"),
                30,
                serde_json::json!([
                    {"kind": "after", "span": 0},
                    {"kind": "queued", "resource": "admission", "asked_ns": 30 * MS,
                     "granted_ns": 30 * MS, "asked_runtime_thread": null,
                     "granted_runtime_thread": null}
                ]),
            ),
        ];
        let late = shikumi_trace::past_bound(&spans, &[]);
        let lines = [
            unit("a", started(7, 0, 15, 22)),
            unit("b", started(7, 1, 16, 23)),
            unit("c", started(9, 0, 40, 41)),
        ];
        let lines: Vec<Line> = lines
            .into_iter()
            .chain(spans.iter().cloned().map(Line::Span))
            .collect();
        let starts = of(&lines, &late);
        assert_eq!(starts.per_poll, [2, 1]);
        assert_eq!(starts.spawning_ns, 3 * MS);
        assert_eq!(
            starts.asks,
            Asks {
                unknown: 0,
                each: vec![LateAsk {
                    unit: "a".to_owned(),
                    step: Step::ValidityQuery,
                    resource: Some(shikumi_trace::Resource::Admission),
                    parts: AskParts::FromTask {
                        to_spawn_ns: 5 * MS,
                        to_poll_ns: 7 * MS,
                        own_ns: 8 * MS,
                    },
                }],
            }
        );
        assert_eq!(starts.asks.sum(AskParts::total_ns), 20 * MS);
    }
}
