//! the build's runtime thread's scheduler counters, read beside the clock where a step starts and
//! ends, so a reader can tell a step that started late because its thread waited for a CPU from
//! one whose thread was parked.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::ContractError;

/// one reading of a thread's scheduler counters, as the kernel's schedstat for it gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct Schedstat {
    /// the thread's time on a CPU so far, in nanoseconds.
    pub on_cpu_ns: u64,
    /// the thread's time runnable and waiting on a run queue for a CPU so far, in nanoseconds.
    pub run_delay_ns: u64,
}

/// the build's runtime thread's counters at a span's start and at its end, read on that thread
/// beside the clock readings the span's times are. a counter only grows, so neither is lower at
/// the end, which reading one checks.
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

/// a monotonic-clock reading and, when it was taken on the build's runtime thread, that thread's
/// counters read just after it. a reading from anywhere else, another process's included, is the
/// clock alone, which is what a bare nanosecond count converts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    ns: u64,
    counters: Option<Counters>,
}

/// counters, with the thread they were read on, so a span's start and end read on two threads
/// never pair up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Counters {
    thread: u32,
    read: Schedstat,
}

impl Moment {
    pub fn ns(self) -> u64 {
        self.ns
    }

    /// the counters read with it, if it was read on the build's runtime thread.
    pub(crate) fn counters(self) -> Option<Schedstat> {
        self.counters.map(|counters| counters.read)
    }

    pub(crate) fn on_this_thread(ns: u64) -> Self {
        Self {
            ns,
            counters: read(),
        }
    }

    /// the counters at `start` and `end`, where both were read on one thread.
    pub(crate) fn scheduling(start: Self, end: Self) -> Option<Scheduling> {
        let (start, end) = (start.counters?, end.counters?);
        if start.thread != end.thread {
            return None;
        }
        Scheduling::new(start.read, end.read).ok()
    }
}

impl From<u64> for Moment {
    fn from(ns: u64) -> Self {
        Self { ns, counters: None }
    }
}

/// this thread's counters, or none where the kernel gives none.
#[cfg(target_os = "linux")]
fn read() -> Option<Counters> {
    use std::os::unix::fs::FileExt;

    // opened once per thread, on that thread, since /proc/thread-self names the thread that opens
    // it; a thread whose open failed doesn't try again.
    struct Reader {
        file: std::fs::File,
        thread: u32,
    }
    thread_local! {
        static READER: std::cell::OnceCell<Option<Reader>> = const { std::cell::OnceCell::new() };
    }
    READER
        .try_with(|reader| {
            let reader = reader
                .get_or_init(|| {
                    let file = std::fs::File::open("/proc/thread-self/schedstat").ok()?;
                    // SAFETY: gettid takes nothing and can't fail.
                    let thread = unsafe { libc::gettid() };
                    Some(Reader {
                        file,
                        thread: u32::try_from(thread).ok()?,
                    })
                })
                .as_ref()?;
            // three counters of at most 20 digits each, their spaces and the newline.
            let mut text = [0u8; 64];
            let length = reader.file.read_at(&mut text, 0).ok()?;
            Some(Counters {
                thread: reader.thread,
                read: parse(text.get(..length)?)?,
            })
        })
        .ok()
        .flatten()
}

#[cfg(not(target_os = "linux"))]
fn read() -> Option<Counters> {
    None
}

/// the first two fields of a schedstat line: time on a CPU, then time waiting on a run queue
/// (Linux, Documentation/scheduler/sched-stats.rst, "/proc/<pid>/schedstat").
fn parse(text: &[u8]) -> Option<Schedstat> {
    let mut fields = text
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let mut number = || -> Option<u64> {
        let field = fields.next()?;
        field.iter().try_fold(0u64, |sum, byte| {
            let digit = byte.checked_sub(b'0').filter(|digit| *digit < 10)?;
            sum.checked_mul(10)?.checked_add(u64::from(digit))
        })
    };
    Some(Schedstat {
        on_cpu_ns: number()?,
        run_delay_ns: number()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schedstat_line_gives_its_first_two_counters() {
        assert_eq!(
            parse(b"1398053 128210 1\n"),
            Some(Schedstat {
                on_cpu_ns: 1_398_053,
                run_delay_ns: 128_210
            })
        );
        assert_eq!(parse(b"12 x 1\n"), None);
        assert_eq!(parse(b"12\n"), None);
        assert_eq!(parse(b"99999999999999999999 1 1\n"), None);
    }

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
    fn counters_that_fall_across_a_span_are_refused() {
        let at = |on_cpu_ns, run_delay_ns| Schedstat {
            on_cpu_ns,
            run_delay_ns,
        };
        assert!(Scheduling::new(at(1, 1), at(1, 1)).is_ok());
        assert!(Scheduling::new(at(2, 1), at(1, 1)).is_err());
        assert!(Scheduling::new(at(1, 2), at(1, 1)).is_err());
    }
}
