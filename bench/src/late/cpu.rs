//! a late step's lateness split by its runtime thread's scheduler counters: the growth of its time
//! on a CPU and of its run delay from the reading where the lateness began, its release's end or
//! a grant after it, to the one where it ended, its own start or its ask.

use std::fmt;

use shikumi_trace::{Counted, Late, Unread};

/// what the counters say of one late step's lateness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cpu {
    Split(Split),
    NotRecorded(Unsplit),
}

/// a lateness split by the counters' growth across it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Split {
    /// the growth of the thread's time on a CPU.
    pub on_cpu_ns: u64,
    /// the growth of its run delay: runnable, waiting on a run queue for a CPU.
    pub waiting_ns: u64,
    /// the rest of the lateness, off its CPU and not waiting for one.
    pub parked_ns: u64,
    /// how far the two counters' growth passed the lateness, which the readings' own distance
    /// from their clock readings makes; it's the split's remainder, and parked is none then.
    pub over_ns: u64,
}

/// why a late step's lateness has no split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unsplit {
    /// the trace's version records no counters.
    Version,
    /// the trace's own reason its stretch has none.
    Unread(Unread),
}

impl fmt::Display for Unsplit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Version => "its trace's version records no scheduler counters",
            Self::Unread(Unread::NoSpan) => {
                "its lateness began at a release part way through a step or the command's start, \
                 which carry no reading"
            }
            Self::Unread(Unread::ReleaseElsewhere) => {
                "the span it waited for wasn't timed on the runtime thread"
            }
            Self::Unread(Unread::GrantElsewhere) => {
                "the grant it waited for carries no reading of the runtime thread"
            }
            Self::Unread(Unread::StartElsewhere) => "its start wasn't read on the runtime thread",
            Self::Unread(Unread::AskElsewhere) => {
                "its ask carries no reading of the runtime thread"
            }
            Self::Unread(Unread::Fell) => {
                "its counters fall from where its lateness began to its end"
            }
        })
    }
}

/// `late` split by its counters, in a trace whose version records them where `counts` says so.
pub(super) fn split(late: &Late, counts: bool) -> Cpu {
    if !counts {
        return Cpu::NotRecorded(Unsplit::Version);
    }
    let (start, end) = match late.counters {
        Counted::Read { start, end } => (start, end),
        Counted::Unread(why) => return Cpu::NotRecorded(Unsplit::Unread(why)),
    };
    let on_cpu_ns = end.on_cpu_ns - start.on_cpu_ns;
    let waiting_ns = late.cpu_wait_ns().unwrap_or(0);
    let lateness = late.past_ns();
    let counted = on_cpu_ns + waiting_ns;
    Cpu::Split(Split {
        on_cpu_ns,
        waiting_ns,
        parked_ns: lateness.saturating_sub(counted),
        over_ns: counted.saturating_sub(lateness),
    })
}
