//! the build slots over each wait for admission on a build's critical path: whether a slot sat
//! free while the unit the path runs through, its data there, waited to be admitted.

use shikumi_trace::{Line, Resource, Span};

/// one wait for admission on the critical path, and the build slots over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmissionWait {
    /// the unit whose step waited, none for a step of the build's own.
    pub unit: Option<String>,
    pub from_ns: u64,
    pub to_ns: u64,
    /// how long at least one slot was free over the wait.
    pub free_ns: u64,
    /// the longest stretch with a slot free: a slot handed from one unit to the next is free for
    /// a moment, and a stretch longer than that is a slot left idle.
    pub longest_free_ns: u64,
    /// the free slots summed over the wait: a slot free for 1 ms is 1 ms.
    pub free_slot_ns: u64,
    /// the fewest slots held at any instant of the wait.
    pub fewest_held: u32,
}

/// a build's critical-path waits for admission, with how many build slots it had: the most its
/// units' holds held at once, since the trace doesn't say how many it was given.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Admission {
    pub slots: u32,
    pub waits: Vec<AdmissionWait>,
}

/// each wait for admission on `lines`' critical path, as [`shikumi_trace::path`] charges it, with
/// the build slots its units held over it.
pub fn admission(lines: &[Line]) -> Admission {
    // the path's walk takes the spans as a trace's reading holds them, side by side.
    let spans: Vec<Span> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.clone()),
            _ => None,
        })
        .collect();
    let mut held: Vec<(u64, u64)> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some(unit),
            _ => None,
        })
        .flat_map(|unit| &unit.holds)
        .filter(|hold| hold.resource == Resource::BuildSlot)
        .map(|hold| (hold.start_ns, hold.end_ns))
        .collect();
    held.sort_unstable();
    let slots = most_at_once(&held);
    let mut waits = Vec::new();
    for leg in shikumi_trace::path(&spans) {
        let span = &spans[leg.span];
        for wait in leg.waits {
            if wait.resource == Resource::Admission {
                waits.push(over(
                    &held,
                    slots,
                    span.unit().map(|unit| unit.as_str().to_owned()),
                    wait.from,
                    wait.to,
                ));
            }
        }
    }
    waits.reverse();
    Admission { slots, waits }
}

/// the most of `held`'s stretches, sorted by start, that overlap at one instant.
fn most_at_once(held: &[(u64, u64)]) -> u32 {
    let mut edges: Vec<(u64, i64)> = held
        .iter()
        .flat_map(|(from, to)| [(*from, 1), (*to, -1)])
        .collect();
    // an end sorts before a start at the same instant: a slot given back and taken again at once
    // was held by one unit at a time.
    edges.sort_unstable();
    let (mut now, mut most) = (0i64, 0i64);
    for (_, step) in edges {
        now += step;
        most = most.max(now);
    }
    u32::try_from(most).unwrap_or(u32::MAX)
}

/// the build slots `held`, sorted by start, over the wait from `from` to `to`.
fn over(
    held: &[(u64, u64)],
    slots: u32,
    unit: Option<String>,
    from: u64,
    to: u64,
) -> AdmissionWait {
    let mut edges: Vec<(u64, i64)> = vec![(from, 0)];
    let mut now = 0i64;
    for (start, end) in held.iter().take_while(|(start, _)| *start < to) {
        if *end <= from {
            continue;
        }
        if *start <= from {
            now += 1;
        } else {
            edges.push((*start, 1));
        }
        if *end < to {
            edges.push((*end, -1));
        }
    }
    edges.sort_unstable();
    let mut wait = AdmissionWait {
        unit,
        from_ns: from,
        to_ns: to,
        free_ns: 0,
        longest_free_ns: 0,
        free_slot_ns: 0,
        fewest_held: u32::MAX,
    };
    let mut free_since: Option<u64> = None;
    let mut k = 0;
    let mut at = from;
    while at < to {
        while k < edges.len() && edges[k].0 <= at {
            now += edges[k].1;
            k += 1;
        }
        let next = edges.get(k).map_or(to, |edge| edge.0.min(to));
        let holding = u32::try_from(now.max(0)).unwrap_or(u32::MAX);
        wait.fewest_held = wait.fewest_held.min(holding);
        let free = slots.saturating_sub(holding);
        if free > 0 {
            wait.free_ns += next - at;
            wait.free_slot_ns += u64::from(free) * (next - at);
            let since = *free_since.get_or_insert(at);
            wait.longest_free_ns = wait.longest_free_ns.max(next - since);
        } else {
            free_since = None;
        }
        at = next;
    }
    if wait.fewest_held == u32::MAX {
        wait.fewest_held = 0;
    }
    wait
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    fn lines(text: &str) -> Vec<Line> {
        let header = format!(
            r#"{{"kind":"header","schema_version":{{"major":{},"minor":{}}},"started_at_unix_ms":1,"started_at_monotonic_ns":1}}"#,
            shikumi_trace::TraceVersion::MAJOR,
            shikumi_trace::TraceVersion::MINOR
        );
        shikumi_trace::read(&format!("{header}\n{text}")).unwrap()
    }

    // a chain whose last unit waited for admission from 10 ms to 40 ms, with the build's two
    // slots both held until 20 ms and one from then: the wait had a slot free for its last 20
    // ms, 20 slot-ms in all, and never fewer than one held. a queue off the path, and a wait for
    // another resource on it, aren't admission waits on the path.
    #[test]
    fn a_slot_free_over_an_admission_wait_on_the_path_is_counted() {
        let ms = |n: u64| n * MS;
        let text = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            format_args!(
                r#"{{"kind":"span","step":"compile","unit":"a","start_ns":0,"end_ns":{},"released":[{{"kind":"start"}}]}}"#,
                ms(10)
            ),
            format_args!(
                r#"{{"kind":"span","step":"compile","unit":"b","start_ns":{},"end_ns":{},"released":[{{"kind":"after","span":0}},{{"kind":"queued","resource":"admission","asked_ns":{},"granted_ns":{}}},{{"kind":"queued","resource":"build-slot","asked_ns":{},"granted_ns":{}}}]}}"#,
                ms(45),
                ms(90),
                ms(5),
                ms(40),
                ms(40),
                ms(45)
            ),
            format_args!(
                r#"{{"kind":"span","step":"compile","unit":"c","start_ns":{},"end_ns":{},"released":[{{"kind":"start"}},{{"kind":"queued","resource":"admission","asked_ns":0,"granted_ns":{}}}]}}"#,
                ms(30),
                ms(50),
                ms(30)
            ),
            format_args!(
                r#"{{"kind":"unit","unit":"x","outcome":{{"kind":"written"}},"holds":[{{"resource":"build-slot","start_ns":0,"end_ns":{},"thread":null}}]}}"#,
                ms(20)
            ),
            format_args!(
                r#"{{"kind":"unit","unit":"y","outcome":{{"kind":"written"}},"holds":[{{"resource":"build-slot","start_ns":0,"end_ns":{},"thread":null}}]}}"#,
                ms(60)
            ),
            format_args!(
                r#"{{"kind":"unit","unit":"b","outcome":{{"kind":"written"}},"holds":[{{"resource":"build-slot","start_ns":{},"end_ns":{},"thread":null}}]}}"#,
                ms(60),
                ms(90)
            ),
        );
        let admission = admission(&lines(&text));
        assert_eq!(admission.slots, 2);
        assert_eq!(
            admission.waits,
            [AdmissionWait {
                unit: Some("b".to_owned()),
                from_ns: ms(10),
                to_ns: ms(40),
                free_ns: ms(20),
                longest_free_ns: ms(20),
                free_slot_ns: ms(20),
                fewest_held: 1,
            }]
        );
    }

    // a wait over which every slot stays held has no free time, whatever the holds' edges.
    #[test]
    fn a_wait_with_every_slot_held_has_none_free() {
        let held = [(0, 50), (0, 20), (20, 50)];
        let wait = over(&held, 2, None, 10, 40);
        assert_eq!(
            (
                wait.free_ns,
                wait.longest_free_ns,
                wait.free_slot_ns,
                wait.fewest_held
            ),
            (0, 0, 0, 2)
        );
        // two free moments apart are two stretches, the longer of them the longest.
        let held = [(0, 15), (0, 50), (16, 30), (34, 50)];
        let wait = over(&held, 2, None, 10, 40);
        assert_eq!((wait.free_ns, wait.longest_free_ns), (5, 4));
    }
}
