//! a late step's lateness cut at every record's edge, each piece given to the one part its record
//! says, and the parts a breakdown names.

use std::collections::BTreeMap;
use std::fmt;

use shikumi_trace::{HeldStretch, Late, WokenBy};

use super::cpu::{Cpu, Unsplit, split};
use super::parks::Parks;
use super::thread::{State, Thread, Wakeup};

/// why no record covers a stretch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Unobserved {
    /// the build's trace writes no wake lines, and no switch records of its workers were
    /// given.
    NoRecord,
    /// the trace's wake lines say the thread wasn't parked, and no switch records say where it was.
    NotParkedNoCpu,
    /// switch records were given, but they don't reach this far: before the capture first saw the
    /// thread, or after it last did.
    OutsideCapture,
    /// the system-wide capture couldn't be read, for the reason the breakdown prints.
    SwitchesUnreadable,
}

/// what a stretch of a late step's lateness went on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// on its CPU: what it ran there is the timeline's to name, by its busy and job waits.
    Running,
    /// off its CPU in a kernel path other than epoll's wait, by its switch-out's kernel chain.
    Off(String),
    /// parked: off its CPU in epoll's wait, or between a park and an unpark line, with the wake
    /// that ended it.
    Parked(String),
    /// woken, by what a wakeup capture names, and waiting for its CPU back.
    Runnable(String),
    /// no record was there to cover it.
    NotObserved(Unobserved),
}

impl fmt::Display for Part {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => write!(f, "running on its CPU"),
            Self::Off(chain) => write!(f, "off CPU in {chain}"),
            Self::Parked(wake) => write!(f, "parked, {wake}"),
            Self::Runnable(waker) => {
                write!(f, "woken by {waker}, waiting for its CPU back")
            }
            Self::NotObserved(why) => write!(
                f,
                "not observed: {}",
                match why {
                    Unobserved::NoRecord =>
                        "no wake lines in its trace's version and no switch records",
                    Unobserved::NotParkedNoCpu => "not parked, and no switch records of its CPU",
                    Unobserved::OutsideCapture =>
                        "outside its switch records, its build read to its ends",
                    Unobserved::SwitchesUnreadable => "the system-wide capture couldn't be read",
                }
            ),
        }
    }
}

/// a kernel chain as a part names it: past the scheduler's own frames, every frame to where the
/// thread entered the kernel, since that entry, a syscall or a fault, says what it blocked in.
fn chain(kernel: &[String]) -> String {
    chain_to(kernel, usize::MAX)
}

/// how many of a switch-out's innermost user frames name where it was called from: a lock's own
/// frames in the standard library come first, so enough to reach the code that took it.
const USER_FRAMES: usize = 8;

/// a switch-out's user frames as a part names them, innermost first.
pub(super) fn called_from(user: &[String]) -> String {
    user.iter()
        .take(USER_FRAMES)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" <- ")
}

/// a kernel chain past the scheduler's own frames, to at most `depth` frames.
pub(super) fn chain_to(kernel: &[String], depth: usize) -> String {
    const SCHEDULER: &[&str] = &[
        "schedule",
        "__schedule",
        "schedule_timeout",
        "schedule_hrtimeout_range",
        "schedule_hrtimeout_range_clock",
        "schedule_preempt_disabled",
        "io_schedule",
    ];
    let named: Vec<&str> = kernel
        .iter()
        .map(|frame| frame.split('+').next().unwrap_or(frame).trim())
        .skip_while(|frame| SCHEDULER.contains(frame))
        .take(depth)
        .collect();
    if named.is_empty() {
        "an unnamed kernel path".to_owned()
    } else {
        named.join(" <- ")
    }
}

fn in_epoll(kernel: &[String]) -> bool {
    kernel
        .iter()
        .any(|frame| frame.starts_with("ep_poll") || frame.starts_with("do_epoll_wait"))
}

/// what's known of one build's workers: their parks, its switch records, or why there are
/// none.
#[derive(Debug, Clone)]
pub struct Observed {
    pub parks: Option<Parks>,
    pub thread: Option<Thread>,
    /// why there are no switch records, where there are none.
    pub without: Unobserved,
    /// the trace's lock waits: from, to, and the lock's path, in no order.
    pub locks: Vec<(u64, u64, String)>,
}

impl Observed {
    /// the paths of the locks a wait was on at `ns`, sorted, each once.
    fn locks_at(&self, ns: u64) -> Vec<&str> {
        let mut paths: Vec<&str> = self
            .locks
            .iter()
            .filter(|(from, to, _)| *from <= ns && ns < *to)
            .map(|(_, _, path)| path.as_str())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        paths
    }

    /// what covers a parked stretch at `ns`: a part named by what the unpark line that ended its
    /// park says, else `fallback`, with the locks waited for over it. it's [`At::Unnamed`] for a
    /// park a wake from a blocking-pool job or a thread ended with neither a site nor a lock wait
    /// to name it. a parked stretch is one the worker spent in epoll's wait or no switch records
    /// cover, so no kernel chain names it either.
    fn parked(&self, ns: u64, fallback: &str) -> At {
        let park = self.parks.as_ref().and_then(|parks| parks.closed_at(ns));
        let locks = self.locks_at(ns);
        if locks.is_empty()
            && park.is_some_and(|park| {
                matches!(park.by, Some(WokenBy::Blocking | WokenBy::Thread)) && !park.sited
            })
        {
            return At::Unnamed;
        }
        let mut named = park.map_or(fallback, |park| park.named.as_str()).to_owned();
        if !locks.is_empty() {
            named.push_str(&format!(
                ", while waiting for the lock {}",
                locks.join(" and ")
            ));
        }
        At::Part(Part::Parked(named))
    }
}

/// a stretch of one worker's time a breakdown reads: a late step's, from when its reasons allowed
/// it to when it started or asked, or a held poll's hold.
pub trait Stretch: Clone + fmt::Display {
    /// its ends, in nanoseconds after its build's trace started.
    fn ends(&self) -> (u64, u64);
    /// the thread of the worker it's read on. none for the one runtime thread of a trace from
    /// before workers.
    fn worker(&self) -> Option<u32>;
    /// what was going on over it, as a line of its worker's samples names it.
    fn doing(&self) -> String;
    /// whether it's still past the bound once the worker's wait for a CPU is taken off.
    fn is_late(&self) -> bool;
    /// the stretch split by its worker's scheduler counters.
    fn cpu(&self) -> Cpu;
}

impl Stretch for Late {
    fn ends(&self) -> (u64, u64) {
        (self.allowed_ns, self.at_ns.max(self.allowed_ns))
    }

    fn worker(&self) -> Option<u32> {
        self.worker
    }

    fn doing(&self) -> String {
        match &self.unit {
            Some(unit) => format!("{} of {unit}", self.step),
            None => self.step.to_string(),
        }
    }

    fn is_late(&self) -> bool {
        Late::is_late(self)
    }

    fn cpu(&self) -> Cpu {
        split(self)
    }
}

impl Stretch for HeldStretch {
    fn ends(&self) -> (u64, u64) {
        (self.began_ns, self.ended_ns)
    }

    fn worker(&self) -> Option<u32> {
        Some(self.worker)
    }

    fn doing(&self) -> String {
        HeldStretch::doing(self)
    }

    // a stretch is made only of a line [`shikumi_trace::held`] judges past the bound, surely or
    // unsure.
    fn is_late(&self) -> bool {
        true
    }

    fn cpu(&self) -> Cpu {
        Cpu::NotRecorded(Unsplit::Held)
    }
}

/// one stretch, a late step's by default, its length split by what covered it, and what nothing
/// did.
#[derive(Debug, Clone)]
pub struct Broken<S = Late> {
    pub late: S,
    pub parts: BTreeMap<Part, u64>,
    pub remainder_ns: u64,
    /// time parked until a wake from a blocking-pool job or a thread that nothing names. it's kept
    /// apart from every part and from the remainder, since a part would give it the wake's kind
    /// alone.
    pub unnamed_ns: u64,
    /// the lateness split by the step's worker's scheduler counters, beside the parts.
    pub cpu: Cpu,
    /// the threads that held a lock the stretch's thread waited on, where a switch capture with
    /// user chains shows them, and the locks looked for.
    pub holders: super::holders::Holders,
    /// its worker as its step became ready, where the trace's wake lines name the worker.
    pub park_wait: Option<super::waking::ParkWait>,
}

/// how [`Broken::unnamed_ns`] is named wherever a breakdown prints it.
pub(super) const UNNAMED: &str = "parked until a wake from a blocking-pool job or a thread no site, lock wait or kernel chain names";

/// what a record gives an instant.
#[derive(Debug, Clone, PartialEq, Eq)]
enum At {
    Part(Part),
    /// a park [`Broken::unnamed_ns`] counts.
    Unnamed,
}

impl<S: Stretch> Broken<S> {
    pub fn lateness_ns(&self) -> u64 {
        let (lo, hi) = self.late.ends();
        hi - lo
    }
}

/// each of `late` split over what `observed` says. a stretch is cut at every record's edge, and
/// each piece goes to the one part its record says. a piece no record covers is the remainder,
/// the stretch minus every part.
pub fn break_down<S: Stretch>(late: &[S], observed: &Observed) -> Vec<Broken<S>> {
    late.iter()
        .map(|step| {
            let (lo, hi) = step.ends();
            let mut edges = vec![lo, hi];
            if let Some(thread) = &observed.thread {
                edges.extend([thread.from, thread.to]);
                edges.extend(thread.stretches.iter().flat_map(|(a, b, _)| [*a, *b]));
                edges.extend(thread.wake_edges());
            }
            if let Some(parks) = &observed.parks {
                edges.extend(parks.edges());
            }
            edges.extend(observed.locks.iter().flat_map(|(from, to, _)| [*from, *to]));
            edges.retain(|edge| (lo..=hi).contains(edge));
            edges.sort_unstable();
            edges.dedup();
            let mut parts: BTreeMap<Part, u64> = BTreeMap::new();
            let mut unnamed_ns = 0;
            for pair in edges.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                match part_at(a, observed) {
                    Some(At::Part(part)) => *parts.entry(part).or_default() += b - a,
                    Some(At::Unnamed) => unnamed_ns += b - a,
                    None => {}
                }
            }
            let measured: u64 = parts.values().sum();
            Broken {
                late: step.clone(),
                remainder_ns: (hi - lo).saturating_sub(measured + unnamed_ns),
                unnamed_ns,
                parts,
                cpu: step.cpu(),
                holders: super::holders::Holders::default(),
                park_wait: None,
            }
        })
        .collect()
}

/// what a record gives the instant `ns`, or none where no record covers it.
fn part_at(ns: u64, observed: &Observed) -> Option<At> {
    let parked = |fallback: &str| observed.parked(ns, fallback);
    let part = match &observed.thread {
        Some(thread) => {
            if ns < thread.from || ns >= thread.to {
                return Some(At::Part(Part::NotObserved(Unobserved::OutsideCapture)));
            }
            match thread.at(ns)? {
                (_, _, State::On) => Part::Running,
                (_, _, State::Off { kernel, .. }) if in_epoll(kernel) => {
                    return Some(parked("in epoll's wait, no wake line names what ended it"));
                }
                (from, to, State::Off { kernel, user }) => {
                    let off = match user.is_empty() {
                        true => chain(kernel),
                        false => format!("{}, called from {}", chain(kernel), called_from(user)),
                    };
                    match thread.wakeup(from, to) {
                        Wakeup::NotRecorded => Part::Off(off),
                        Wakeup::None => Part::Off(format!("{off}, no wakeup of it recorded")),
                        Wakeup::By(wake) if ns >= wake.at => Part::Runnable(wake.by.clone()),
                        Wakeup::By(wake) => Part::Off(format!("{off}, woken by {}", wake.by)),
                    }
                }
            }
        }
        None => match &observed.parks {
            Some(parks) => match parks.closed_at(ns) {
                Some(_) => return Some(parked("")),
                None if parks.open_at(ns) => return None,
                None => Part::NotObserved(Unobserved::NotParkedNoCpu),
            },
            None => Part::NotObserved(observed.without),
        },
    };
    Some(At::Part(part))
}

#[cfg(test)]
mod tests {
    use shikumi_trace::WakeSource;

    use shikumi_trace::{Counted, Schedstat, Unread};

    use super::*;
    use crate::late::cpu::{Cpu, Split, Unsplit};
    use crate::late::fixtures::{MS, late, switch, thread_of, wake};

    // a late step over a known stretch before the capture began, a known stretch on its CPU and
    // a known park the trace says the gatherer's arrival ended: each is its part, at its length,
    // and nothing is left over.
    #[test]
    fn a_planted_late_step_comes_out_as_its_measured_parts() {
        let switches = [
            switch(9, 0, 20, &[]),
            switch(
                7,
                0,
                50,
                &["schedule", "schedule_hrtimeout_range", "do_epoll_wait"],
            ),
            switch(9, 0, 100, &[]),
            switch(7, 0, 120, &["schedule", "futex_wait"]),
        ];
        let lines = [
            wake(50, WakeSource::Park),
            wake(100, WakeSource::Woke),
            wake(100, WakeSource::GathererArrival),
        ];
        let observed = Observed {
            parks: Parks::of(&lines, 200 * MS, None),
            thread: Some(thread_of(&switches, 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(0, 100)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running, 30 * MS),
                (
                    Part::Parked("woke, then gatherer-arrival".to_owned()),
                    50 * MS
                ),
                (Part::NotObserved(Unobserved::OutsideCapture), 20 * MS),
            ]
        );
        assert_eq!(broken.remainder_ns, 0);
    }

    // a stretch off its CPU is named by its whole kernel chain past the scheduler's frames, to
    // where the thread entered the kernel, so a part says which call or fault it blocked in: here
    // a futex wait called through the futex syscall, and an interrupt that preempted a page fault
    // inside direct compaction, the frames past the interrupt being what it interrupted.
    #[test]
    fn a_stretch_off_its_cpu_is_named_to_where_its_thread_entered_the_kernel() {
        let syscall = [
            "__schedule",
            "schedule",
            "futex_wait",
            "__futex_wait",
            "__x64_sys_futex",
            "do_syscall_64",
            "entry_SYSCALL_64_after_hwframe",
        ];
        let fault = [
            "preempt_schedule_irq",
            "irqentry_exit",
            "asm_sysvec_apic_timer_interrupt",
            "compact_zone",
            "try_to_compact_pages",
            "__alloc_pages_direct_compact",
            "do_huge_pmd_anonymous_page",
            "handle_mm_fault",
            "exc_page_fault",
            "asm_exc_page_fault",
        ];
        let switches = [
            switch(9, 0, 0, &[]),
            switch(7, 0, 10, &syscall),
            switch(9, 0, 30, &[]),
            switch(7, 0, 40, &fault),
            switch(9, 0, 60, &[]),
            switch(7, 0, 100, &[]),
        ];
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 60)], &observed)[0];
        let named = |frames: &[&str]| frames.join(" <- ");
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running, 10 * MS),
                (Part::Off(named(&syscall[2..])), 20 * MS),
                (Part::Off(named(&fault)), 20 * MS),
            ]
        );
    }

    // a planted step whose worker's counters at its release's end and its own start grew
    // by a known time on its CPU and a known run delay splits into exactly those, and the rest
    // of its lateness parked, with nothing over, and the other parts come out beside it.
    #[test]
    fn a_planted_step_s_run_delay_is_its_cpu_wait_and_the_rest_is_parked() {
        let at = |on_cpu_ms: u64, run_delay_ms: u64| Schedstat {
            on_cpu_ns: on_cpu_ms * MS,
            run_delay_ns: run_delay_ms * MS,
            thread: None,
        };
        let planted = Late {
            counters: Counted::Read {
                start_ns: 0,
                start: at(100, 10),
                end: at(103, 22),
            },
            ..late(10, 30)
        };
        let observed = Observed {
            parks: None,
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let broken = &break_down(std::slice::from_ref(&planted), &observed)[0];
        assert_eq!(
            broken.cpu,
            Cpu::Split(Split {
                on_cpu_ns: 3 * MS,
                waiting_ns: 12 * MS,
                parked_ns: 5 * MS,
                over_ns: 0,
            })
        );
        assert_eq!(
            broken.parts.get(&Part::NotObserved(Unobserved::NoRecord)),
            Some(&(20 * MS))
        );
        let rendered = crate::late::render(
            &[crate::late::Build {
                row: "cold".to_owned(),
                candidate: "c".to_owned(),
                round: 0,
                steps: vec![broken.clone()],
                admission: crate::late::Admission::default(),
                timeline: crate::late::Timeline::of(&[], &[]),
                on_cpu: None,
                held: Vec::new(),
                held_on_cpu: None,
                starts: crate::late::Starts::default(),
            }],
            None,
        );
        for line in [
            "| cold c | 1 | 20.000 | scheduler: waiting for a CPU | 12.000 | 60.0% |\n",
            "| cold c | 1 | 20.000 | scheduler: parked, off its CPU and not waiting for one | \
             5.000 | 25.0% |\n",
            "| cold c | 1 | 20.000 | scheduler: remainder: the counters' growth past the \
             lateness | 0.000 | 0.0% |\n",
            "; scheduler: on its CPU 3.000 ms, waiting for a CPU 12.000 ms, parked, off its CPU \
             and not waiting for one 5.000 ms, remainder the counters' growth past the lateness \
             0.000 ms\n",
        ] {
            assert!(rendered.contains(line), "no {line:?} in {rendered}");
        }
        // a worker with no reading from before the stretch splits nothing.
        let elsewhere = Late {
            counters: Counted::Unread(Unread::NoReading),
            ..planted
        };
        assert_eq!(
            break_down(&[elsewhere], &observed)[0].cpu,
            Cpu::NotRecorded(Unsplit::Unread(Unread::NoReading))
        );
    }

    // a trace version with no wake lines and no capture observes nothing: the whole lateness is
    // that, named, and none of it is remainder.
    #[test]
    fn with_no_record_at_all_the_lateness_is_not_observed() {
        let observed = Observed {
            parks: None,
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(5, 25)], &observed)[0];
        assert_eq!(
            broken.parts.get(&Part::NotObserved(Unobserved::NoRecord)),
            Some(&(20 * MS))
        );
        assert_eq!(broken.remainder_ns, 0);
    }
}
