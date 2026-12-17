//! a build's workers' parks as the trace's wake lines give them, each with what ended it.

use shikumi_trace::{Line, WakeSite, WakeSource, WokenBy};

/// a park and the wake that ended it, from the trace's wake lines.
#[derive(Debug, Clone, Default)]
pub struct Parks {
    /// each park with an unpark line after it.
    closed: Vec<Park>,
    /// each park no unpark line ends before the next park or the trace's end.
    open: Vec<(u64, u64)>,
}

/// a park an unpark line ended: when, the wake as a part names it, what the line says woke it,
/// and whether it names where the job that woke it was started.
#[derive(Debug, Clone)]
pub(super) struct Park {
    pub(super) from: u64,
    pub(super) to: u64,
    pub(super) named: String,
    pub(super) by: Option<WokenBy>,
    pub(super) sited: bool,
}

/// an unpark as a part names it: its source, what woke it where the trace says, and where the
/// pool's job that woke it was started, where the trace says that. parts are grouped by this name,
/// so two parks woken by one site's jobs are one part.
fn woke_named(source: WakeSource, by: Option<WokenBy>, site: Option<&WakeSite>) -> String {
    match (by, site) {
        (Some(by), Some(site)) => format!(
            "{} by {} from {}:{}",
            source.as_str(),
            by.as_str(),
            site.file,
            site.line
        ),
        (Some(by), None) => format!("{} by {}", source.as_str(), by.as_str()),
        (None, _) => source.as_str().to_owned(),
    }
}

impl Parks {
    /// the parks of the worker whose thread is `worker` in the trace, or none from a trace version
    /// that writes no wake lines. a trace from before workers names no thread on any line, so
    /// `worker` none reads its one runtime thread's.
    pub fn of(lines: &[Line], end_ns: u64, worker: Option<u32>) -> Option<Self> {
        let wakes: Vec<(u64, WakeSource, Option<WokenBy>, Option<&WakeSite>)> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Wake(wake) if wake.counters.and_then(|read| read.thread) == worker => {
                    Some((wake.at_ns, wake.source, wake.by, wake.site.as_ref()))
                }
                _ => None,
            })
            .collect();
        if wakes.is_empty() {
            return None;
        }
        let mut parks = Self::default();
        let mut parked: Option<u64> = None;
        for (index, &(at, source, by, site)) in wakes.iter().enumerate() {
            match source {
                WakeSource::Park => {
                    if let Some(from) = parked.replace(at) {
                        parks.open.push((from, at));
                    }
                }
                WakeSource::Woke | WakeSource::Ready | WakeSource::Unmeasured => {
                    let Some(from) = parked.take() else {
                        continue;
                    };
                    // the gatherer's arm just after names the input the wake let it take.
                    let taken = wakes[index + 1..]
                        .iter()
                        .take_while(|(next, ..)| *next <= at + WAKE_NAMED_NS)
                        .find(|(_, next, ..)| gatherer(*next))
                        .map(|(_, next, ..)| next.as_str());
                    let woke = woke_named(source, by, site);
                    let named = match taken {
                        Some(arm) => format!("{woke}, then {arm}"),
                        None => format!("{woke}, no gatherer arm within 1 ms"),
                    };
                    parks.closed.push(Park {
                        from,
                        to: at,
                        named,
                        by,
                        sited: site.is_some(),
                    });
                }
                _ => {}
            }
        }
        if let Some(from) = parked {
            parks.open.push((from, end_ns.max(from)));
        }
        Some(parks)
    }

    // one worker's parks are made in its wake lines' order and never overlap, so each list is
    // sorted by its start and a time falls in at most the last one starting at or before it.
    pub(super) fn closed_at(&self, ns: u64) -> Option<&Park> {
        let after = self.closed.partition_point(|park| park.from <= ns);
        self.closed[..after].last().filter(|park| ns < park.to)
    }

    pub(super) fn open_at(&self, ns: u64) -> bool {
        let after = self.open.partition_point(|&(from, _)| from <= ns);
        self.open[..after].last().is_some_and(|&(_, to)| ns < to)
    }

    pub(super) fn edges(&self) -> impl Iterator<Item = u64> + '_ {
        self.closed
            .iter()
            .flat_map(|park| [park.from, park.to])
            .chain(self.open.iter().flat_map(|(a, b)| [*a, *b]))
    }
}

/// how soon after an unpark the gatherer has to take an input for the wake to be named by it.
const WAKE_NAMED_NS: u64 = crate::MS;

fn gatherer(source: WakeSource) -> bool {
    match source {
        WakeSource::GathererArrival
        | WakeSource::GathererDone
        | WakeSource::GathererNeed
        | WakeSource::GathererStop => true,
        WakeSource::Park | WakeSource::Woke | WakeSource::Ready | WakeSource::Unmeasured => false,
    }
}

#[cfg(test)]
mod tests {
    use shikumi_trace::WakeLine;

    use super::*;
    use crate::late::Build;
    use crate::late::breakdown::{Observed, Part, Unobserved, break_down};
    use crate::late::fixtures::{MS, late, switch, thread_of, wake, woken_from};
    use crate::late::render::render;

    // a park is named by what its unpark line says ended it, and one from a trace that doesn't say
    // keeps the wake alone. a blocking-pool job's wake with no site names nothing beyond its kind,
    // so its park is the unnamed remainder, not a part.
    #[test]
    fn a_park_is_named_by_what_woke_it() {
        let woken = |at_ms: u64, by: Option<WokenBy>| {
            Line::Wake(WakeLine {
                source: WakeSource::Woke,
                at_ns: at_ms * MS,
                by,
                site: None,
                counters: None,
            })
        };
        let lines = [
            wake(10, WakeSource::Park),
            woken(30, Some(WokenBy::Blocking)),
            wake(40, WakeSource::Park),
            woken(60, None),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 100 * MS, None),
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 60)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (
                    Part::Parked("woke, no gatherer arm within 1 ms".to_owned()),
                    20 * MS
                ),
                (Part::NotObserved(Unobserved::NotParkedNoCpu), 10 * MS),
            ]
        );
        assert_eq!(broken.unnamed_ns, 20 * MS);
    }

    // with wake lines and no switch records, a park is its wake's part, the time the thread wasn't
    // parked is not observed, and a park no unpark line ends is the remainder.
    #[test]
    fn without_a_capture_the_trace_s_parks_are_the_measured_part() {
        let lines = [
            wake(10, WakeSource::Park),
            wake(30, WakeSource::Ready),
            wake(60, WakeSource::Park),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 100 * MS, None),
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(0, 80)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (
                    Part::Parked("ready, no gatherer arm within 1 ms".to_owned()),
                    20 * MS
                ),
                (Part::NotObserved(Unobserved::NotParkedNoCpu), 40 * MS),
            ]
        );
        assert_eq!(broken.remainder_ns, 20 * MS);
    }

    // a park a pool's job ended is named by where that job was started, so parks woken by one
    // site's jobs are one part and another site's are another.
    #[test]
    fn a_park_a_pool_s_job_ended_is_named_by_where_the_job_started() {
        let ingest = Some(("crates/engine/src/ingest.rs", 312));
        let lines = [
            wake(0, WakeSource::Park),
            woken_from(10, WokenBy::Blocking, ingest),
            wake(20, WakeSource::Park),
            woken_from(30, WokenBy::Blocking, ingest),
            wake(40, WakeSource::Park),
            woken_from(
                50,
                WokenBy::Pool,
                Some(("crates/engine/src/closure.rs", 40)),
            ),
            wake(60, WakeSource::Park),
            woken_from(70, WokenBy::Blocking, None),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 100 * MS, None),
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(0, 70)], &observed)[0];
        let parts: Vec<(String, u64)> = broken
            .parts
            .iter()
            .map(|(part, ns)| (part.to_string(), *ns))
            .collect();
        assert_eq!(
            parts,
            [
                (
                    "parked, woke by blocking from crates/engine/src/ingest.rs:312, no gatherer arm \
                     within 1 ms"
                        .to_owned(),
                    20 * MS
                ),
                (
                    "parked, woke by pool from crates/engine/src/closure.rs:40, no gatherer arm \
                     within 1 ms"
                        .to_owned(),
                    10 * MS
                ),
                (
                    "not observed: not parked, and no switch records of its CPU".to_owned(),
                    30 * MS
                ),
            ]
        );
    }

    // a park a thread's wake ended is named by the site the thread named itself at. one from a
    // thread that named none is a remainder of its own, as a blocking job's unsited wake is.
    #[test]
    fn a_thread_s_park_is_named_by_its_site_or_is_a_remainder() {
        let lines = [
            wake(0, WakeSource::Park),
            woken_from(
                10,
                WokenBy::Thread,
                Some(("crates/engine/src/cache.rs", 511)),
            ),
            wake(10, WakeSource::Park),
            woken_from(30, WokenBy::Thread, None),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 100 * MS, None),
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(0, 30)], &observed)[0];
        let parts: Vec<(String, u64)> = broken
            .parts
            .iter()
            .map(|(part, ns)| (part.to_string(), *ns))
            .collect();
        assert_eq!(
            parts,
            [(
                "parked, woke by thread from crates/engine/src/cache.rs:511, no gatherer arm \
                 within 1 ms"
                    .to_owned(),
                10 * MS
            )]
        );
        assert_eq!(broken.unnamed_ns, 20 * MS);
        assert_eq!(broken.remainder_ns, 0);
    }

    // a park a blocking-pool job's wake ended is named by the site its job started at, or by a
    // lock wait over it. one neither names, in epoll's wait or with no switch records, is a
    // remainder of its own, kept out of every part and out of the remainder no record covers. a
    // wait off its CPU on another kernel path is named by that chain whatever ended the park.
    #[test]
    fn a_blocking_park_nothing_names_is_a_remainder_of_its_own() {
        let lines = [
            wake(0, WakeSource::Park),
            woken_from(
                10,
                WokenBy::Blocking,
                Some(("crates/engine/src/ingest.rs", 312)),
            ),
            wake(10, WakeSource::Park),
            woken_from(30, WokenBy::Blocking, None),
            wake(30, WakeSource::Park),
            woken_from(40, WokenBy::Blocking, None),
            wake(40, WakeSource::Park),
            woken_from(50, WokenBy::Driver, None),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 100 * MS, None),
            thread: None,
            without: Unobserved::NoRecord,
            locks: vec![(30 * MS, 40 * MS, "/state/ingest.lock".to_owned())],
        };
        let broken = break_down(&[late(0, 60)], &observed);
        let parts: Vec<(String, u64)> = broken[0]
            .parts
            .iter()
            .map(|(part, ns)| (part.to_string(), *ns))
            .collect();
        assert_eq!(
            parts,
            [
                (
                    "parked, woke by blocking from crates/engine/src/ingest.rs:312, no gatherer arm \
                     within 1 ms"
                        .to_owned(),
                    10 * MS
                ),
                (
                    "parked, woke by blocking, no gatherer arm within 1 ms, while waiting for the \
                     lock /state/ingest.lock"
                        .to_owned(),
                    10 * MS
                ),
                (
                    "parked, woke by driver, no gatherer arm within 1 ms".to_owned(),
                    10 * MS
                ),
                (
                    "not observed: not parked, and no switch records of its CPU".to_owned(),
                    10 * MS
                ),
            ]
        );
        assert_eq!(broken[0].unnamed_ns, 20 * MS);
        assert_eq!(broken[0].remainder_ns, 0);
        let rendered = render(
            &[Build {
                row: "cold".to_owned(),
                candidate: "c".to_owned(),
                round: 0,
                steps: broken,
                admission: crate::late::Admission::default(),
                timeline: crate::late::Timeline::of(&[], &[]),
                on_cpu: None,
                held: Vec::new(),
                held_on_cpu: None,
                starts: crate::late::Starts::default(),
            }],
            None,
        );
        assert!(
            rendered.contains(
                "| cold c | 1 | 60.000 | remainder: parked until a wake from a blocking-pool job or a \
                 thread no site, lock wait or kernel chain names | 20.000 | 33.3% |\n"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "; remainder 0.000 ms; remainder parked until a wake from a blocking-pool job or a \
                 thread no site, lock wait or kernel chain names 20.000 ms; scheduler: not split: \
                 the worker that started it has no reading from before its lateness began\n"
            ),
            "{rendered}"
        );

        let switches = [
            switch(9, 0, 0, &[]),
            switch(
                7,
                0,
                10,
                &["schedule", "schedule_hrtimeout_range", "do_epoll_wait"],
            ),
            switch(9, 0, 30, &[]),
            switch(
                7,
                0,
                40,
                &[
                    "__schedule",
                    "schedule",
                    "locks_lock_inode_wait",
                    "__se_sys_flock",
                    "do_syscall_64",
                ],
            ),
            switch(9, 0, 60, &[]),
            switch(7, 0, 90, &["schedule", "futex_wait"]),
        ];
        let lines = [
            wake(10, WakeSource::Park),
            woken_from(30, WokenBy::Blocking, None),
            wake(40, WakeSource::Park),
            woken_from(60, WokenBy::Blocking, None),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 100 * MS, None),
            thread: Some(thread_of(&switches, 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 60)], &observed)[0];
        let parts: Vec<(String, u64)> = broken
            .parts
            .iter()
            .map(|(part, ns)| (part.to_string(), *ns))
            .collect();
        assert_eq!(
            parts,
            [
                ("running on its CPU".to_owned(), 10 * MS),
                (
                    "off CPU in locks_lock_inode_wait <- __se_sys_flock <- do_syscall_64"
                        .to_owned(),
                    20 * MS
                ),
            ]
        );
        assert_eq!(broken.unnamed_ns, 20 * MS);
        assert_eq!(broken.remainder_ns, 0);
    }
}
