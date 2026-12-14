//! the build's runtime workers' scheduler counters, read beside the clock where a step starts and
//! ends and where a worker parks and comes back, so a reader can tell a step that started late
//! because its worker waited for a CPU from one whose worker was parked.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, Schedstat};

/// a worker's counters at a span's start and at its end, read on that worker beside the clock
/// readings the span's times are. both are one thread's, and a counter only grows, so neither is
/// lower at the end, which reading one checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawScheduling", into = "RawScheduling")]
pub struct Scheduling {
    start: Schedstat,
    end: Schedstat,
}

impl Scheduling {
    pub fn new(start: Schedstat, end: Schedstat) -> Result<Self, ContractError> {
        Self::try_from(RawScheduling { start, end })
    }

    pub fn start(&self) -> Schedstat {
        self.start
    }

    pub fn end(&self) -> Schedstat {
        self.end
    }
}

/// a span's counters as written, before their rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawScheduling {
    start: Schedstat,
    end: Schedstat,
}

impl TryFrom<RawScheduling> for Scheduling {
    type Error = ContractError;

    fn try_from(raw: RawScheduling) -> Result<Self, Self::Error> {
        if raw.start.thread != raw.end.thread {
            return Err(ContractError::new(format!(
                "a span's counters were read on thread {:?} at its start and {:?} at its end, \
                 which never subtract",
                raw.start.thread, raw.end.thread
            )));
        }
        if raw.end.on_cpu_ns < raw.start.on_cpu_ns || raw.end.run_delay_ns < raw.start.run_delay_ns
        {
            return Err(ContractError::new(format!(
                "a span's runtime thread counters fall from {:?} at its start to {:?} at its end, \
                 which one thread's never do",
                raw.start, raw.end
            )));
        }
        Ok(Self {
            start: raw.start,
            end: raw.end,
        })
    }
}

impl From<Scheduling> for RawScheduling {
    fn from(scheduling: Scheduling) -> Self {
        Self {
            start: scheduling.start,
            end: scheduling.end,
        }
    }
}

/// a monotonic-clock reading and, when it was taken on one of the build's runtime workers, that
/// worker's counters read just after it. a reading from anywhere else, another process's
/// included, is the clock alone, which is what a bare nanosecond count converts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    ns: u64,
    counters: Option<Schedstat>,
    /// the thread it was read on, on any thread; none for a time given without one.
    thread: Option<u32>,
}

impl Moment {
    pub fn ns(self) -> u64 {
        self.ns
    }

    /// the counters read with it, if it was read on one of the build's runtime workers.
    pub(crate) fn counters(self) -> Option<Schedstat> {
        self.counters
    }

    pub(crate) fn thread(self) -> Option<u32> {
        self.thread
    }

    pub(crate) fn on_this_thread(ns: u64) -> Self {
        let counters = read();
        if let Some(counters) = counters {
            let _ = LATEST.try_with(|latest| latest.set(Some((ns, counters))));
        }
        Self {
            ns,
            counters,
            thread: shikumi_parallel::sched::thread_id(),
        }
    }

    /// a reading on a thread that isn't a runtime worker: its thread, and no counters.
    pub(crate) fn off_the_workers(ns: u64) -> Self {
        Self {
            ns,
            counters: None,
            thread: shikumi_parallel::sched::thread_id(),
        }
    }
}

/// the clock and counters of the latest reading [`Moment::on_this_thread`] took on this thread,
/// if it took one: a thread-local copy, no read of the kernel's.
pub(crate) fn latest() -> Option<(u64, Schedstat)> {
    LATEST.try_with(std::cell::Cell::get).ok().flatten()
}

thread_local! {
    /// the clock and counters of the latest reading [`Moment::on_this_thread`] took on this
    /// thread.
    static LATEST: std::cell::Cell<Option<(u64, Schedstat)>> = const { std::cell::Cell::new(None) };
}

impl Moment {
    /// the counters at `start` and `end`, where both were read on one thread.
    pub(crate) fn scheduling(start: Self, end: Self) -> Option<Scheduling> {
        Scheduling::new(start.counters?, end.counters?).ok()
    }
}

impl From<u64> for Moment {
    fn from(ns: u64) -> Self {
        Self {
            ns,
            counters: None,
            thread: None,
        }
    }
}

pub(crate) use shikumi_parallel::sched::thread_counters as read;

#[cfg(test)]
mod tests {
    use super::*;

    // the counters are this thread's: a thread that spins reads its own time on a CPU growing,
    // and a reading taken on another thread never pairs with one taken here.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_thread_reads_its_own_counters_and_never_pairs_them_with_another_s() {
        let before = Moment::on_this_thread(0);
        let spun = std::time::Instant::now();
        while spun.elapsed() < std::time::Duration::from_millis(5) {
            std::hint::spin_loop();
        }
        let after = Moment::on_this_thread(1);
        let scheduling = Moment::scheduling(before, after).expect("both read on this thread");
        assert!(scheduling.end().on_cpu_ns > scheduling.start().on_cpu_ns);
        let elsewhere = std::thread::spawn(|| Moment::on_this_thread(2))
            .join()
            .unwrap();
        assert!(elsewhere.counters.is_some());
        assert_eq!(Moment::scheduling(before, elsewhere), None);
        assert_eq!(Moment::scheduling(before, Moment::from(3)), None);
    }

    #[test]
    fn counters_that_fall_across_a_span_or_change_thread_are_refused() {
        let at = |on_cpu_ns, run_delay_ns| Schedstat {
            on_cpu_ns,
            run_delay_ns,
            thread: Some(1),
        };
        assert!(Scheduling::new(at(1, 1), at(1, 1)).is_ok());
        assert!(Scheduling::new(at(2, 1), at(1, 1)).is_err());
        assert!(Scheduling::new(at(1, 2), at(1, 1)).is_err());
        let elsewhere = Schedstat {
            thread: Some(2),
            ..at(2, 2)
        };
        assert!(Scheduling::new(at(1, 1), elsewhere).is_err());
        // a trace from before workers names no thread on either end, and its two readings pair.
        let unnamed = |n| Schedstat {
            thread: None,
            ..at(n, n)
        };
        assert!(Scheduling::new(unnamed(1), unnamed(2)).is_ok());
    }
}
