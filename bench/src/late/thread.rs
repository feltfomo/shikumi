//! one build's runtime thread as its switch records give it: each stretch on or off its CPU, and
//! what its own stacks, its cpu-clock samples and its process's other threads name each by.

use std::collections::BTreeMap;

use super::breakdown::Frame;
use super::capture::Allocating;
use super::script::Switch;
use super::wakes::{Wakes, Woken};
use crate::perf_data::Losses;

/// what the runtime thread was doing between two of its switch records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum State {
    /// on its CPU, until the switch-out whose sample is `out`.
    On { out: u64 },
    /// off its CPU, from a switch-out with this kernel chain.
    Off { kernel: Vec<String> },
}

/// the runtime thread's switch records over a build, in the trace's time: each stretch it was on
/// its CPU or off it, where a record says both ends, and the stacks its own capture took.
#[derive(Debug, Clone, Default)]
pub struct Thread {
    pub(super) stretches: Vec<(u64, u64, State)>,
    /// when its records begin and end: outside them, nothing was there to observe it.
    pub(super) from: u64,
    pub(super) to: u64,
    /// its per-thread capture's samples, by when each switched it out, with what its stack names.
    stacks: Option<Vec<(u64, Frame)>>,
    /// whether some stack captures couldn't be read, which a thread with none of its own may have
    /// been in.
    pub(super) unread_stacks: bool,
    /// its cpu-clock capture's samples, by when each was taken, with what each says it ran; none
    /// when no such capture of it was given.
    pub(super) ran: Option<Vec<(u64, Frame)>>,
    /// its own capture's samples, by when each switched it out, with what its stack says it was
    /// waiting in: the two innermost user frames, which name the lock or call it blocked in, and
    /// the innermost frame of Shikumi's own that called it.
    waits: Vec<(u64, String)>,
    /// the other threads of its process sampled inside the allocator, by when, each described by
    /// the allocator's function it was in and the frame of Shikumi's own under it; none when no
    /// capture of its process was given.
    pub(super) others: Option<Vec<(u64, String)>>,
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
                stretches.push((
                    local(on),
                    local(switch.at_ns),
                    State::On {
                        out: local(switch.at_ns),
                    },
                ));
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
            stacks: None,
            unread_stacks: false,
            ran: None,
            waits: Vec::new(),
            others: None,
            woken: None,
        }
    }

    /// the thread's stretches on its CPU from its own cpu-clock capture alone, for a build no
    /// switch capture covered. a cpu-clock sample is taken only while its thread runs, so samples
    /// no further apart than a few of the capture's own intervals are one stretch on its CPU; the
    /// time between is left to no stretch, since nothing says why the thread was off it.
    pub fn of_samples(samples: &[Switch], start_ns: u64) -> Self {
        let mut at: Vec<u64> = samples
            .iter()
            .map(|sample| sample.at_ns.saturating_sub(start_ns))
            .collect();
        at.sort_unstable();
        let mut gaps: Vec<u64> = at.windows(2).map(|pair| pair[1] - pair[0]).collect();
        gaps.sort_unstable();
        // the capture's interval while its thread runs is its typical gap, so a gap several times
        // longer is time the thread spent off its CPU.
        let apart = gaps.get(gaps.len() / 2).map_or(0, |interval| interval * 4);
        let mut stretches = Vec::new();
        let mut run: Option<(u64, u64)> = None;
        for &ns in &at {
            run = match run {
                Some((from, last)) if ns - last <= apart => Some((from, ns)),
                Some((from, last)) => {
                    stretches.push((from, last, State::On { out: last }));
                    Some((ns, ns))
                }
                None => Some((ns, ns)),
            };
        }
        if let Some((from, last)) = run {
            stretches.push((from, last, State::On { out: last }));
        }
        Self {
            from: at.first().copied().unwrap_or(0),
            to: at.last().copied().unwrap_or(0),
            stretches,
            ..Self::default()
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

    /// the thread's own capture's samples, so each stretch on its CPU names the Shikumi frame its
    /// stack was in at the switch-out that ended it, or how far the stack went without one.
    pub fn with_stacks(mut self, stacks: &[Switch], start_ns: u64) -> Self {
        let mut taken: Vec<(u64, Frame)> = stacks
            .iter()
            .map(|switch| {
                let frame = match switch.user.iter().find(|frame| shikumi_owns(frame)) {
                    Some(frame) => Frame::Shikumi(frame.clone()),
                    None => Frame::NoShikumi {
                        frames: switch.user.len(),
                        outermost: switch.user.last().cloned().unwrap_or_default(),
                    },
                };
                (switch.at_ns.saturating_sub(start_ns), frame)
            })
            .collect();
        taken.sort();
        self.stacks = Some(taken);
        let mut waits: Vec<(u64, String)> = stacks
            .iter()
            .map(|switch| {
                (
                    switch.at_ns.saturating_sub(start_ns),
                    waited_in(&switch.user),
                )
            })
            .collect();
        waits.sort();
        self.waits = waits;
        self
    }

    /// the thread's cpu-clock samples, so each stretch on its CPU is named by what they say it
    /// ran rather than by where it stopped.
    pub fn with_ran(mut self, samples: &[Switch], start_ns: u64) -> Self {
        let mut ran: Vec<(u64, Frame)> = samples
            .iter()
            .map(|sample| (sample.at_ns.saturating_sub(start_ns), ran_by(sample)))
            .collect();
        ran.sort();
        self.ran = Some(ran);
        self
    }

    /// what names the instant `ns` of the running stretch from `from` to `to` that ended with the
    /// switch-out at `out`: the nearest of its cpu-clock samples inside the stretch, the later at a
    /// tie, so each sample names the time nearer it than any other; else its stack at `out`.
    pub(super) fn running(&self, ns: u64, from: u64, to: u64, out: u64) -> Frame {
        let Some(ran) = &self.ran else {
            return self.frame(out);
        };
        // a cpu-clock capture whose first sample comes at or after the stretch's end hadn't begun
        // in it, so its lack of a sample there says nothing: the stack capture, if it had begun,
        // names the stretch instead.
        if ran.first().is_none_or(|first| to <= first.0) {
            return match self.frame(out) {
                Frame::StacksNotKept => Frame::BeforeStacks,
                frame => frame,
            };
        }
        let first = ran.partition_point(|(at, _)| *at < from);
        let inside = &ran[first..first + ran[first..].partition_point(|(at, _)| *at < to)];
        let k = inside.partition_point(|(at, _)| *at < ns);
        let before = k.checked_sub(1).map(|k| &inside[k]);
        match (before, inside.get(k)) {
            (Some(early), Some(late)) if late.0 - ns > ns - early.0 => early.1.clone(),
            (_, Some(late)) => late.1.clone(),
            (Some(early), None) => early.1.clone(),
            (None, None) => Frame::NoSample,
        }
    }

    /// its process's other threads' samples, from a per-process capture, so a wait on the
    /// allocator's lock is named by who else was in the allocator during it.
    pub fn with_others(mut self, samples: &[Allocating], tid: i64, start_ns: u64) -> Self {
        let mut others: Vec<(u64, String)> = samples
            .iter()
            .filter(|sample| sample.tid != tid)
            .map(|sample| (sample.at_ns.saturating_sub(start_ns), sample.what.clone()))
            .collect();
        others.sort();
        self.others = Some(others);
        self
    }

    /// what the stack at the switch-out at `out` says the thread waited in, when its own capture
    /// has one within [`MATCH_NS`] of it.
    pub(super) fn waited(&self, out: u64) -> Option<&str> {
        let at = self.waits.partition_point(|(ns, _)| *ns + MATCH_NS < out);
        self.waits
            .get(at)
            .filter(|(ns, _)| ns.abs_diff(out) <= MATCH_NS)
            .map(|(_, waited)| waited.as_str())
    }

    /// whether the switch-out at `out` came before the thread's own stack capture began, by its
    /// first record: a capture given but not yet recording has no stack to name it by.
    pub(super) fn before_stacks(&self, out: u64) -> bool {
        self.stacks
            .as_ref()
            .is_some_and(|stacks| stacks.first().is_none_or(|first| out + MATCH_NS < first.0))
    }

    fn frame(&self, out: u64) -> Frame {
        let Some(stacks) = &self.stacks else {
            return match self.unread_stacks {
                true => Frame::StacksUnreadable,
                false => Frame::StacksNotKept,
            };
        };
        if self.before_stacks(out) {
            return Frame::BeforeStacks;
        }
        let at = stacks.partition_point(|(ns, _)| *ns + MATCH_NS < out);
        match stacks.get(at) {
            Some((ns, frame)) if ns.abs_diff(out) <= MATCH_NS => frame.clone(),
            _ => Frame::NoStack,
        }
    }

    pub(super) fn at(&self, ns: u64) -> Option<(u64, u64, &State)> {
        self.stretches
            .iter()
            .find(|(from, to, _)| *from <= ns && ns < *to)
            .map(|(from, to, state)| (*from, *to, state))
    }
}

/// how near a per-thread sample has to be to a system-wide one to be the same switch-out: the two
/// captures' records of one switch land within it.
pub(super) const MATCH_NS: u64 = 200_000;

/// glibc's allocator's functions, as its frames name them: a thread sampled in one of these holds,
/// or waits for, an arena's lock.
const ALLOCATOR: &[&str] = &[
    "malloc",
    "free",
    "realloc",
    "calloc",
    "cfree",
    "_int_malloc",
    "_int_free",
    "_int_free_chunk",
    "_int_free_merge_chunk",
    "_int_free_create_chunk",
    "_int_realloc",
    "malloc_consolidate",
    "__libc_malloc",
    "__libc_malloc2",
    "__libc_free",
    "__libc_realloc",
    "__libc_calloc",
];

/// what a sample in the allocator was doing there: the allocator's innermost function on its
/// chain and the innermost frame of Shikumi's own under it; none for a sample outside it.
pub(super) fn allocating(user: &[String]) -> Option<String> {
    let inside = user
        .iter()
        .find(|frame| ALLOCATOR.contains(&frame.as_str()))?;
    Some(match user.iter().find(|frame| shikumi_owns(frame)) {
        Some(frame) => format!("in {inside}, from {frame}"),
        None => format!("in {inside}, no Shikumi frame on its chain"),
    })
}

/// what a switch-out's user stack, innermost first, says the thread blocked in: its two innermost
/// frames, such as a lock's wait under the allocator call that took it, and the innermost frame of
/// Shikumi's own crates below them, which says whose code waited.
fn waited_in(user: &[String]) -> String {
    let blocked = match user {
        [] => "no user frames".to_owned(),
        [leaf] => format!("in {leaf}"),
        [leaf, under, ..] => format!("in {leaf} under {under}"),
    };
    match user.iter().find(|frame| shikumi_owns(frame)) {
        Some(frame) => format!("{blocked}, from {frame}"),
        None => format!("{blocked}, no Shikumi frame on its stack"),
    }
}

/// what one cpu-clock sample ran: the innermost frame of Shikumi's own crates on its chain, else
/// the function it was in, in the process or the kernel.
fn ran_by(sample: &Switch) -> Frame {
    if let Some(frame) = sample.user.iter().find(|frame| shikumi_owns(frame)) {
        return Frame::Ran(frame.clone());
    }
    match (sample.user.first(), sample.kernel.first()) {
        (Some(leaf), _) => Frame::RanOutside(leaf.clone()),
        (None, Some(leaf)) => Frame::RanKernel(leaf.clone()),
        (None, None) => Frame::RanOutside("[unknown]".to_owned()),
    }
}

/// whether a demangled frame is a function of one of Shikumi's own crates. its crate is the first
/// segment of its own path, or of its self type's for a method, and never a crate named only in
/// its generic arguments: tokio's `LocalKey::with::<set_scheduler<…, shikumi_rust::…>>` is
/// tokio's frame, however much of Shikumi its type names.
fn shikumi_owns(frame: &str) -> bool {
    let path = frame
        .trim_start_matches('<')
        .trim_start_matches('&')
        .trim_start_matches("mut ")
        .trim_start_matches("dyn ");
    let krate = path
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    krate == "shikumi" || krate.starts_with("shikumi_")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::breakdown::{Observed, Part, Unobserved, break_down};
    use crate::late::capture::Processes;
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
            counts: false,
        };
        let broken = &break_down(&[late(10, 80)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(parts, [(Part::Running(Frame::StacksNotKept), 20 * MS)]);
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
            counts: false,
        };
        let broken = &break_down(&[late(10, 70)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [(Part::Running(Frame::StacksNotKept), 20 * MS)],
            "only the stretches inside a read window are parts"
        );
        assert_eq!(broken.remainder_ns, 40 * MS);
    }

    // a stretch on its CPU is named by the innermost frame of Shikumi's own crates, past a tokio
    // frame whose generic arguments name Shikumi's types: that frame is tokio's.
    #[test]
    fn a_running_stretch_is_named_by_shikumi_s_own_frame_not_one_naming_its_types() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 50, &["schedule", "futex_wait"]),
        ];
        let stacks = [Switch {
            user: vec![
                "epoll_wait".to_owned(),
                "<std::thread::local::LocalKey<tokio::runtime::context::Context>>::with::<\
                 tokio::runtime::context::set_scheduler<shikumi_rust::build::Report>>"
                    .to_owned(),
                "<shikumi_engine::schedule::Gatherer>::run".to_owned(),
                "shikumi_rust::cli::run".to_owned(),
            ],
            cpu: None,
            ..switch(7, 0, 50, &[])
        }];
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0).with_stacks(&stacks, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(10, 50)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [(
                Part::Running(Frame::Shikumi(
                    "<shikumi_engine::schedule::Gatherer>::run".to_owned()
                )),
                40 * MS
            )]
        );
    }

    // a stack with no frame of Shikumi's own names how many user frames it was unwound to and the
    // outermost one, where the unwinding stopped.
    #[test]
    fn a_stack_with_no_shikumi_frame_names_its_depth_and_where_it_stopped() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 50, &["schedule", "do_epoll_wait"]),
        ];
        let outermost = "<tokio::runtime::runtime::Runtime>::block_on::<shikumi_rust::Build>";
        let stacks = [Switch {
            user: vec![
                "epoll_wait".to_owned(),
                "<tokio::runtime::scheduler::current_thread::Context>::park".to_owned(),
                outermost.to_owned(),
            ],
            cpu: None,
            ..switch(7, 0, 50, &[])
        }];
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0).with_stacks(&stacks, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(10, 50)], &observed)[0];
        let part = Part::Running(Frame::NoShikumi {
            frames: 3,
            outermost: outermost.to_owned(),
        });
        assert_eq!(
            broken.parts.get(&part),
            Some(&(40 * MS)),
            "{:?}",
            broken.parts
        );
        assert_eq!(
            part.to_string(),
            format!(
                "running, no Shikumi frame on its stack: 3 user frames, unwound to {outermost}"
            )
        );
    }

    // a running stretch with cpu-clock samples is split by what they ran, each sample naming the
    // time nearer it than its neighbours, with each part's sample count; a stretch with none says
    // so rather than borrowing its switch-out stack.
    #[test]
    fn a_running_stretch_is_named_by_what_its_cpu_samples_ran() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 50, &["schedule", "futex_wait"]),
            switch(9, 0, 60, &[]),
            switch(7, 0, 70, &["schedule", "futex_wait"]),
        ];
        let sample = |at_ms: u64, user: &[&str]| Switch {
            user: user.iter().map(|frame| (*frame).to_owned()).collect(),
            cpu: None,
            ..switch(7, 0, at_ms, &[])
        };
        let ran = [
            sample(15, &["memcpy", "<shikumi_engine::schedule::Gatherer>::run"]),
            sample(25, &["<shikumi_engine::schedule::Gatherer>::run"]),
            sample(35, &["<hashbrown::raw::RawTable<u64>>::reserve_rehash"]),
        ];
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0).with_ran(&ran, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(10, 70)], &observed)[0];
        let gatherer = Part::Running(Frame::Ran(
            "<shikumi_engine::schedule::Gatherer>::run".to_owned(),
        ));
        let rehash = Part::Running(Frame::RanOutside(
            "<hashbrown::raw::RawTable<u64>>::reserve_rehash".to_owned(),
        ));
        let none = Part::Running(Frame::NoSample);
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (gatherer.clone(), 20 * MS),
                (rehash.clone(), 20 * MS),
                (none, 10 * MS),
                (Part::Off("futex_wait".to_owned()), 10 * MS),
            ]
        );
        assert_eq!(broken.samples.get(&gatherer), Some(&2));
        assert_eq!(broken.samples.get(&rehash), Some(&1));
        assert_eq!(broken.remainder_ns, 0);
    }

    // the thread's own captures begin late, their first records after its first stretches: a
    // stretch before them, on its CPU or off it, says its capture hadn't begun, while a running
    // stretch after the cpu-clock capture's first sample with none of its own still says that.
    #[test]
    fn a_stretch_before_its_thread_s_capture_began_says_so() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 30, &["schedule", "futex_wait"]),
            switch(9, 0, 40, &[]),
            switch(7, 0, 50, &["schedule", "futex_wait"]),
            switch(9, 0, 60, &[]),
            switch(7, 0, 80, &["schedule", "futex_wait"]),
        ];
        let stacks = [Switch {
            user: vec![
                "__lll_lock_wait_private".to_owned(),
                "<shikumi_engine::owned::Staging>::lease".to_owned(),
            ],
            cpu: None,
            ..switch(7, 0, 50, &[])
        }];
        let ran = [Switch {
            user: vec!["<shikumi_engine::schedule::Gatherer>::run".to_owned()],
            cpu: None,
            ..switch(7, 0, 45, &[])
        }];
        let observed = Observed {
            parks: None,
            thread: Some(
                thread_of(&switches, 7, 0)
                    .with_stacks(&stacks, 0)
                    .with_ran(&ran, 0),
            ),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(10, 80)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (
                    Part::Running(Frame::Ran(
                        "<shikumi_engine::schedule::Gatherer>::run".to_owned()
                    )),
                    10 * MS
                ),
                (Part::Running(Frame::NoSample), 20 * MS),
                (Part::Running(Frame::BeforeStacks), 20 * MS),
                (
                    Part::Off("futex_wait, before its thread's capture began".to_owned()),
                    10 * MS
                ),
                (
                    Part::Off(
                        "futex_wait, in __lll_lock_wait_private under \
                         <shikumi_engine::owned::Staging>::lease, from \
                         <shikumi_engine::owned::Staging>::lease"
                            .to_owned()
                    ),
                    10 * MS
                ),
            ]
        );
        assert_eq!(
            Part::Running(Frame::BeforeStacks).to_string(),
            "running, before its thread's capture began"
        );
        assert_eq!(broken.remainder_ns, 0);
    }

    // a stretch off its CPU outside epoll is named by what its switch-out's stack says it waited in:
    // the lock's wait, the call under it, and the Shikumi frame that called them.
    #[test]
    fn a_wait_off_cpu_is_named_by_the_lock_and_the_shikumi_frame_under_it() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 20, &["schedule", "futex_wait"]),
            switch(9, 0, 60, &[]),
            switch(7, 0, 80, &["schedule", "futex_wait"]),
        ];
        let stacks = [Switch {
            user: vec![
                "__lll_lock_wait_private".to_owned(),
                "_int_free_chunk".to_owned(),
                "core::ptr::drop_glue::<alloc::vec::Vec<u8>>".to_owned(),
                "<shikumi_engine::owned::Staging>::lease".to_owned(),
            ],
            cpu: None,
            ..switch(7, 0, 20, &[])
        }];
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0).with_stacks(&stacks, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(30, 50)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [(
                Part::Off(
                    "futex_wait, in __lll_lock_wait_private under _int_free_chunk, from \
                     <shikumi_engine::owned::Staging>::lease"
                        .to_owned()
                ),
                20 * MS
            )]
        );
    }

    // a futex wait inside a late step is named with its contenders: the other threads of the
    // process sampled in the allocator while it waited, not the waiting thread itself, nor one
    // outside the allocator or outside the wait.
    #[test]
    fn a_futex_wait_names_the_other_threads_in_the_allocator_meanwhile() {
        let switches = [
            switch(9, 0, 10, &[]),
            switch(7, 0, 20, &["schedule", "futex_wait"]),
            switch(9, 0, 60, &[]),
            switch(7, 0, 80, &["schedule", "futex_wait"]),
        ];
        let sampled = |tid: i64, at_ms: u64, user: &[&str]| Switch {
            user: user.iter().map(|frame| (*frame).to_owned()).collect(),
            pid: 7,
            tid,
            cpu: None,
            ..switch(tid, 0, at_ms, &[])
        };
        let others = [
            sampled(
                8,
                30,
                &["_int_free_chunk", "<shikumi_engine::owned::Staging>::lease"],
            ),
            sampled(
                8,
                35,
                &["memcpy", "<shikumi_engine::owned::Staging>::lease"],
            ),
            sampled(
                7,
                40,
                &["malloc", "<shikumi_engine::closure::Closures>::walk"],
            ),
            sampled(
                11,
                70,
                &["malloc", "<shikumi_action::Action>::key_standing_in"],
            ),
        ];
        let mut kept = Processes::default();
        for sample in others {
            kept.keep(sample);
        }
        let observed = Observed {
            parks: None,
            thread: Some(thread_of(&switches, 7, 0).with_others(&kept.allocating[&7], 7, 0)),
            without: Unobserved::OutsideCapture,
            locks: Vec::new(),
            counts: false,
        };
        let broken = &break_down(&[late(30, 50)], &observed)[0];
        assert_eq!(
            broken.contenders.clone().into_iter().collect::<Vec<_>>(),
            [(
                "in _int_free_chunk, from <shikumi_engine::owned::Staging>::lease".to_owned(),
                1
            )]
        );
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
            counts: false,
        };
        let broken = &break_down(&[late(10, 50)], &observed)[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(parts, [(Part::Running(Frame::StacksNotKept), 40 * MS)]);
        assert_eq!(broken.remainder_ns, 0);
    }
}
