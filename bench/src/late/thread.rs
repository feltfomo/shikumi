//! one of a build's workers as a system-wide capture's switch records give it: each stretch on
//! or off its CPU, and what woke it from one off it.

use std::collections::BTreeMap;

use super::script::Switch;
use super::wakes::{Wakes, Woken};
use crate::perf_data::Losses;

/// what the worker was doing between two of its switch records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum State {
    /// on its CPU, until a switch-out.
    On,
    /// off its CPU, from a switch-out with this kernel chain and these user frames, the latter
    /// empty in a capture of kernel chains alone.
    Off {
        kernel: Vec<String>,
        user: Vec<String>,
    },
}

/// a worker's switch records over a build, in the trace's time: each stretch it was on
/// its CPU or off it, where a record says both ends.
#[derive(Debug, Clone, Default)]
pub struct Thread {
    pub(super) stretches: Vec<(u64, u64, State)>,
    /// when its records begin and end: outside them, nothing was there to observe it.
    pub(super) from: u64,
    pub(super) to: u64,
    /// its wakeups from a wakeup capture, by when, and the stretch that capture was on for; none
    /// when no wakeup capture was on for its build.
    pub(super) woken: Option<(Vec<Woken>, (u64, u64))>,
}

/// what a wakeup capture says of a stretch the thread spent off its CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Wakeup<'a> {
    /// no wakeup capture was on over it.
    NotRecorded,
    /// one was, and recorded no wakeup of the thread inside it: it wasn't asleep, or its waker's
    /// record was lost.
    None,
    /// the last wakeup of it inside the stretch, after which it waited for its CPU.
    By(&'a Woken),
}

impl Thread {
    /// the thread `tid`'s stretches from a system-wide capture's switches, every task's, each
    /// CPU's in time order, read only within `decoded`, ranges on the capture's clock. each sample
    /// names the task leaving its CPU, so the thread held that CPU from the sample before its own
    /// there. it's off from a switch-out until a later switch-in a record says; where none does,
    /// the time is left to no stretch. a stretch is made only between two records in the same
    /// range, since the time between ranges wasn't read and could hold any switch, and only where
    /// none of `losses` could lie between them, since a lost record could be any switch too.
    pub fn of_within(
        switches: &[Switch],
        tid: i64,
        start_ns: u64,
        decoded: &[(u64, u64)],
        losses: &Losses,
    ) -> Self {
        // ranges that overlap are one stretch of read time, or a switch-in in one and its
        // switch-out in the other would look as if unread time lay between them.
        let decoded = crate::perf_data::merged(decoded);
        let range = |ns: u64| {
            let k = decoded.partition_point(|(from, _)| *from <= ns);
            (k > 0 && ns <= decoded[k - 1].1).then_some(k - 1)
        };
        let together = |a: u64, b: u64| range(a).is_some() && range(a) == range(b);
        let mut by_cpu: BTreeMap<u32, Vec<&Switch>> = BTreeMap::new();
        for switch in switches {
            if let Some(cpu) = switch.cpu {
                by_cpu.entry(cpu).or_default().push(switch);
            }
        }
        // each switch-out of the thread, with when it came on its CPU if the CPU's sample before
        // says.
        let mut outs: Vec<(Option<u64>, &Switch)> = Vec::new();
        for samples in by_cpu.values_mut() {
            samples.sort_by_key(|switch| switch.at_ns);
            for (index, switch) in samples.iter().enumerate() {
                if switch.tid == tid {
                    let on = index.checked_sub(1).map(|before| samples[before].at_ns);
                    outs.push((on, switch));
                }
            }
        }
        outs.sort_by_key(|(_, switch)| switch.at_ns);
        let local = |ns: u64| ns.saturating_sub(start_ns);
        let mut stretches = Vec::new();
        for (index, (on, switch)) in outs.iter().enumerate() {
            // a record lost on its CPU while it ran could be its switch-out, and one lost on any
            // CPU while it was off could be a switch-out after it came on there.
            if let Some(on) = on.filter(|on| {
                together(*on, switch.at_ns) && !losses.over(switch.cpu, *on, switch.at_ns)
            }) {
                stretches.push((local(on), local(switch.at_ns), State::On));
            }
            if let Some((Some(next_on), _)) = outs.get(index + 1)
                && *next_on >= switch.at_ns
                && together(switch.at_ns, *next_on)
                && !losses.over(None, switch.at_ns, *next_on)
            {
                stretches.push((
                    local(switch.at_ns),
                    local(*next_on),
                    State::Off {
                        kernel: switch.kernel.clone(),
                        user: switch.user.clone(),
                    },
                ));
            }
        }
        // the capture saw the thread from its first switch-in it records, or its first switch-out
        // where none comes before, to its last switch-out. a stretch left out over a loss was
        // still seen: its time is the remainder, not outside the capture.
        let from = outs.first().map_or(0, |(on, switch)| {
            local(
                on.filter(|on| together(*on, switch.at_ns))
                    .unwrap_or(switch.at_ns),
            )
        });
        let last_out = outs.last().map(|(_, switch)| local(switch.at_ns));
        let to = last_out.unwrap_or(0);
        Self {
            stretches,
            from,
            to,
            woken: None,
        }
    }

    /// the thread `tid`'s wakeups from `wakes` over its build, which ran from `start_ns` to
    /// `end_ns` on the capture's clock, so a stretch it spent off its CPU is named by what woke
    /// it, and split where that wakeup came.
    pub fn with_wakes(mut self, wakes: &Wakes, tid: i64, start_ns: u64, end_ns: u64) -> Self {
        let (woken, covered) = wakes.of_thread(tid, start_ns, start_ns, end_ns);
        self.woken = covered.map(|covered| (woken, covered));
        self
    }

    /// what the wakeup capture says of the stretch off its CPU from `from` to `to`.
    pub(super) fn wakeup(&self, from: u64, to: u64) -> Wakeup<'_> {
        let Some((woken, (first, last))) = &self.woken else {
            return Wakeup::NotRecorded;
        };
        if from < *first || to > *last {
            return Wakeup::NotRecorded;
        }
        woken
            .iter()
            .rev()
            .find(|wake| from < wake.at && wake.at <= to)
            .map_or(Wakeup::None, Wakeup::By)
    }

    /// when each of its wakeups came, where a part can change.
    pub(super) fn wake_edges(&self) -> impl Iterator<Item = u64> + '_ {
        self.woken
            .iter()
            .flat_map(|(woken, _)| woken.iter().map(|wake| wake.at))
    }

    pub(super) fn at(&self, ns: u64) -> Option<(u64, u64, &State)> {
        self.stretches
            .iter()
            .find(|(from, to, _)| *from <= ns && ns < *to)
            .map(|(from, to, state)| (*from, *to, state))
    }
}

/// how far past a late step's stretch the system-wide capture is read, so the switch-out that
/// ends the thread's last stretch in it is read too: a switch's records on different CPUs land
/// within it.
pub(super) const MATCH_NS: u64 = 200_000;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::breakdown::{Observed, Part, Unobserved, break_down};
    use crate::late::fixtures::{MS, late, switch, thread_of};

    // a switch-out whose next switch-in no record says leaves the time until the thread's next
    // switch-out to no part: it's the remainder, never stretched into time off its CPU.
    #[test]
    fn a_stretch_no_record_covers_is_the_remainder_not_off_cpu() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 30, &["schedule", "futex_wait"]),
            switch(7, 1, 80, &["schedule", "futex_wait"]),
        ];
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 80)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(parts, [(Part::Running, 20 * MS)]);
        assert_eq!(broken.remainder_ns, 50 * MS);
    }

    // the time between two windows the capture was read within wasn't read, so no stretch spans
    // it: a late step's time there is the remainder, not off its CPU.
    #[test]
    fn no_stretch_spans_the_time_between_read_windows() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 20, &["schedule", "futex_wait"]),
            switch(9, 0, 60, &[]),
            switch(7, 0, 70, &["schedule", "futex_wait"]),
        ];
        let observed = Observed {
            parks: None,
            thread: Some(Thread::of_within(
                &switches,
                7,
                0,
                &[(0, 30 * MS), (55 * MS, 80 * MS)],
                &Losses::default(),
            )),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 70)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [(Part::Running, 20 * MS)],
            "only the stretches inside a read window are parts"
        );
        assert_eq!(broken.remainder_ns, 40 * MS);
    }

    // two read windows that overlap are one stretch of read time: a switch-in only the first holds
    // and its switch-out only the second holds still make a stretch.
    #[test]
    fn overlapping_read_windows_are_one_stretch_of_read_time() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 50, &["schedule", "futex_wait"]),
        ];
        let observed = Observed {
            parks: None,
            thread: Some(Thread::of_within(
                &switches,
                7,
                0,
                &[(0, 30 * MS), (20 * MS, 60 * MS)],
                &Losses::default(),
            )),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
        };
        let broken = &break_down(&[late(10, 50)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(parts, [(Part::Running, 40 * MS)]);
        assert_eq!(broken.remainder_ns, 0);
    }
}
