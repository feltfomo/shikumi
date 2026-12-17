//! a late stretch's worker parked when its step was ready, from the trace's wake lines: the park,
//! what ended it, and which of the build's other workers weren't parked then and could have taken
//! the step.

use std::collections::{BTreeMap, BTreeSet};

use shikumi_trace::Line;

use super::parks::Parks;

/// a stretch's worker as its step became ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkWait {
    pub worker: u32,
    pub ready_ns: u64,
    /// its park over the ready time, from and to in nanoseconds after the trace started, with what
    /// ended it. none where it wasn't parked then.
    pub parked: Option<(u64, u64, String)>,
    /// the build's other workers not parked at the ready time, and how many others there were.
    pub not_parked: Vec<u32>,
    pub others: usize,
}

/// each worker the wake lines of a build's trace `lines`, ending at `end_ns`, name, with its
/// parks: what every late step of the build is read against.
pub(super) fn workers_parks(lines: &[Line], end_ns: u64) -> BTreeMap<u32, Option<Parks>> {
    let workers: BTreeSet<u32> = lines
        .iter()
        .filter_map(|line| match line {
            Line::Wake(wake) => wake.counters.and_then(|read| read.thread),
            _ => None,
        })
        .collect();
    workers
        .into_iter()
        .map(|worker| (worker, Parks::of(lines, end_ns, Some(worker))))
        .collect()
}

/// `worker`'s state as a step of the build whose workers' parks are `parks` became ready at
/// `ready_ns`. none where the build's wake lines don't name the worker.
pub(super) fn park_wait(
    parks: &BTreeMap<u32, Option<Parks>>,
    ready_ns: u64,
    worker: u32,
) -> Option<ParkWait> {
    if !parks.contains_key(&worker) {
        return None;
    }
    let parked_at = |thread: u32| {
        parks.get(&thread)?.as_ref().map(|parks| {
            let closed = parks
                .closed_at(ready_ns)
                .map(|park| (park.from, park.to, park.named.clone()));
            (closed.clone(), closed.is_some() || parks.open_at(ready_ns))
        })
    };
    let parked = parked_at(worker).and_then(|(closed, _)| closed);
    let others: Vec<u32> = parks
        .keys()
        .copied()
        .filter(|&other| other != worker)
        .collect();
    let not_parked = others
        .iter()
        .copied()
        .filter(|&other| parked_at(other).is_none_or(|(_, parked)| !parked))
        .collect();
    Some(ParkWait {
        worker,
        ready_ns,
        parked,
        not_parked,
        others: others.len(),
    })
}

#[cfg(test)]
mod tests {
    use shikumi_trace::{Schedstat, WakeLine, WakeSource};

    use super::*;
    use crate::late::fixtures::MS;

    fn on(thread: u32, at_ms: u64, source: WakeSource) -> Line {
        Line::Wake(WakeLine {
            source,
            at_ns: at_ms * MS,
            by: None,
            site: None,
            counters: Some(Schedstat {
                on_cpu_ns: 0,
                run_delay_ns: 0,
                thread: Some(thread),
            }),
        })
    }

    // a step is ready at 30 ms. worker 1 parked from 10 to 50 ms and worker 2 from 5 to 60 ms.
    // worker 3 last parked from 0 to 20 ms, so it was up. worker 1's wait names its park, and of
    // the other two only worker 3 could have taken the step. a worker no wake line names has none.
    #[test]
    fn a_ready_step_s_worker_s_park_and_the_others_up_then_are_named() {
        let lines = [
            on(3, 0, WakeSource::Park),
            on(2, 5, WakeSource::Park),
            on(1, 10, WakeSource::Park),
            on(3, 20, WakeSource::Woke),
            on(1, 50, WakeSource::Woke),
            on(2, 60, WakeSource::Woke),
        ];
        let parks = workers_parks(&lines, 100 * MS);
        let wait = park_wait(&parks, 30 * MS, 1).expect("worker 1 is named");
        assert_eq!(
            wait.parked.as_ref().map(|(from, to, _)| (*from, *to)),
            Some((10 * MS, 50 * MS)),
            "{wait:?}"
        );
        assert_eq!(wait.not_parked, [3], "{wait:?}");
        assert_eq!(wait.others, 2);
        assert_eq!(park_wait(&parks, 30 * MS, 4), None);
    }
}
