//! the poll each worker of a traced runtime has under way, kept where the trace's end can read it.
//! the file owns a poll's cell, the guard a poll began under, and the settling of the polls still
//! under way as a trace ends. docs/architecture/scheduling.md, "No wait without a reason", says
//! what a poll past the late bound means.

use std::num::NonZeroU64;
use std::panic::Location;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};

use shikumi_contract::Schedstat;

use crate::wake::Live;
use crate::{SCHEDULING_BOUND_NS, Trace};

/// a worker's poll under way. only its worker begins one, and whoever records it takes it first.
/// each cell has cache lines of its own, since its worker writes it at every poll.
#[derive(Debug, Default)]
#[repr(align(128))]
pub(crate) struct Polled {
    /// the poll's number among its worker's, from 1. zero while there's none, or once it's taken.
    number: AtomicU64,
    /// the guard it began under, by its number. zero for none.
    guard: AtomicU64,
    began_ns: AtomicU64,
    spawned_at: AtomicPtr<Location<'static>>,
    /// the trace's number for the watched task it's of. zero until its watched future is polled.
    task: AtomicU64,
    /// the worker's latest reading by the time it began, its clock first. a zero clock is none.
    before_ns: AtomicU64,
    before_on_cpu_ns: AtomicU64,
    before_run_delay_ns: AtomicU64,
    worker: Worker,
}

/// what a cell says of its poll. a reader on another thread can only trust it once it has taken
/// the poll by its number, which shows no other poll began meanwhile.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Poll {
    pub(crate) number: u64,
    pub(crate) guard: u64,
    pub(crate) began_ns: u64,
    pub(crate) spawned_at: Option<&'static Location<'static>>,
    pub(crate) task: Option<u64>,
    pub(crate) before: Option<(u64, Schedstat)>,
}

impl Polled {
    /// a cell for the polls of the thread this runs on.
    pub(crate) fn here() -> Self {
        Self {
            worker: Worker::here(),
            ..Self::default()
        }
    }

    /// begins poll `number` of a task spawned at `spawned_at`, under the guard `slot` names.
    ///
    /// the guard is read again once the poll shows. a trace's end stops its guard and then reads
    /// the cells. so either the end finds this poll, or this finds the guard stopped and the poll
    /// isn't the trace's.
    pub(crate) fn begin(
        &self,
        slot: &Slot,
        number: u64,
        spawned_at: &'static Location<'static>,
        before: Option<(u64, Schedstat)>,
        began_ns: u64,
    ) {
        let guard = slot.guard();
        // pairs with the fence in `poll`. whoever reads any of this poll's fields then finds the
        // last poll's number gone, so it can't take that poll with this one's fields.
        fence(Ordering::Release);
        self.guard.store(guard, Ordering::Relaxed);
        self.began_ns.store(began_ns, Ordering::Relaxed);
        self.spawned_at
            .store(std::ptr::from_ref(spawned_at).cast_mut(), Ordering::Relaxed);
        self.task.store(0, Ordering::Relaxed);
        let (before_ns, on_cpu_ns, run_delay_ns) = before.map_or((0, 0, 0), |(ns, counters)| {
            (ns, counters.on_cpu_ns, counters.run_delay_ns)
        });
        self.before_ns.store(before_ns, Ordering::Relaxed);
        self.before_on_cpu_ns.store(on_cpu_ns, Ordering::Relaxed);
        self.before_run_delay_ns
            .store(run_delay_ns, Ordering::Relaxed);
        at(Point::GuardRead);
        self.number.swap(number, Ordering::SeqCst);
        let now = slot.guard();
        if now != guard {
            self.guard.store(now, Ordering::Release);
        }
    }

    /// makes the poll under way, if there's one, `guard`'s: the poll that made the guard.
    pub(crate) fn join(&self, guard: u64) {
        self.guard.store(guard, Ordering::Release);
    }

    /// names the watched task the poll under way is of.
    pub(crate) fn of_task(&self, task: u64) {
        self.task.store(task, Ordering::Relaxed);
    }

    /// when the poll under way began, on its own worker. none once it's taken.
    pub(crate) fn began_ns(&self) -> Option<u64> {
        (self.number.load(Ordering::Relaxed) != 0).then(|| self.began_ns.load(Ordering::Relaxed))
    }

    pub(crate) fn poll(&self) -> Option<Poll> {
        let number = self.number.load(Ordering::SeqCst);
        if number == 0 {
            return None;
        }
        let spawned_at = self.spawned_at.load(Ordering::Relaxed);
        let task = self.task.load(Ordering::Relaxed);
        let before_ns = self.before_ns.load(Ordering::Relaxed);
        let poll = Poll {
            number,
            guard: self.guard.load(Ordering::Acquire),
            began_ns: self.began_ns.load(Ordering::Relaxed),
            // SAFETY: the pointer is null or was made in `begin` from a `&'static Location`, which
            // lives for the whole process and is never written through.
            spawned_at: unsafe { spawned_at.as_ref() },
            task: (task != 0).then_some(task),
            before: (before_ns != 0).then(|| {
                let counters = Schedstat {
                    on_cpu_ns: self.before_on_cpu_ns.load(Ordering::Relaxed),
                    run_delay_ns: self.before_run_delay_ns.load(Ordering::Relaxed),
                    thread: self.worker.thread,
                };
                (before_ns, counters)
            }),
        };
        // pairs with the fence in `begin`, and comes before `take` asks for the number again.
        fence(Ordering::Acquire);
        Some(poll)
    }

    /// takes poll `number` for whoever records it. false once it has ended or been taken.
    pub(crate) fn take(&self, number: u64) -> bool {
        self.number
            .compare_exchange(number, 0, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
    }

    /// ends the poll under way, on its own worker.
    pub(crate) fn end(&self) {
        self.number.store(0, Ordering::Release);
    }
}

/// the trace a runtime's hooks record into, shared by every thread the runtime started. a build's
/// tasks move between its workers, so whichever worker parks or polls records into the one trace.
#[derive(Debug, Default)]
pub(crate) struct Slot {
    /// the live guard's number doubled, and one more where its trace reads the counters at every
    /// poll's start, so a poll's start learns both in one read. zero while no guard lives.
    current: AtomicU64,
    /// every guard whose trace may still take a poll's line: the live one, and those before it.
    guards: RwLock<Vec<Arc<Live>>>,
    /// each worker's cell, added at its first poll.
    cells: Mutex<Vec<Arc<Polled>>>,
}

/// numbers each guard in the process, from 1.
static GUARDS: AtomicU64 = AtomicU64::new(0);

/// a new guard's number.
pub(crate) fn next_guard() -> u64 {
    GUARDS.fetch_add(1, Ordering::Relaxed) + 1
}

impl Slot {
    /// the live guard's number, or zero.
    fn guard(&self) -> u64 {
        self.current.load(Ordering::SeqCst) >> 1
    }

    /// whether the live guard's trace reads the counters at every poll's start.
    pub(crate) fn counts_each_poll(&self) -> bool {
        self.current.load(Ordering::Relaxed) & 1 == 1
    }

    pub(crate) fn add_cell(&self, cell: Arc<Polled>) {
        self.cells
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(cell);
    }

    /// makes `live` the guard new polls and parks are under. guards whose trace is gone go here,
    /// so a runtime that serves many builds keeps only those whose trace still lives.
    pub(crate) fn start(&self, live: Arc<Live>, each_poll: bool) {
        let current = live.guard() << 1 | u64::from(each_poll);
        let mut guards = self.guards.write().unwrap_or_else(PoisonError::into_inner);
        guards.retain(|guard| guard.trace().strong_count() > 0);
        guards.push(live);
        self.current.store(current, Ordering::SeqCst);
    }

    /// stops `guard`'s new polls and parks. another build may have started one since, which stays.
    pub(crate) fn stop(&self, guard: u64) {
        let current = self.current.load(Ordering::SeqCst);
        if current >> 1 == guard {
            let _ = self
                .current
                .compare_exchange(current, 0, Ordering::SeqCst, Ordering::Relaxed);
        }
    }

    /// the guard numbered `guard`, while its trace may live.
    pub(crate) fn guard_numbered(&self, guard: u64) -> Option<Arc<Live>> {
        self.guards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|live| live.guard() == guard)
            .cloned()
    }

    /// the live guard.
    pub(crate) fn live(&self) -> Option<Arc<Live>> {
        match self.guard() {
            0 => None,
            guard => self.guard_numbered(guard),
        }
    }

    /// the numbers of `trace`'s guards here.
    fn guards_of(&self, trace: &Trace) -> Vec<u64> {
        self.guards
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|live| std::ptr::eq(Weak::as_ptr(live.trace()), trace))
            .map(|live| live.guard())
            .collect()
    }
}

/// a poll still under way as its trace ends.
struct UnderWay {
    cell: Arc<Polled>,
    number: u64,
    /// when its worker was last seen not waiting for a CPU.
    not_waiting_ns: Option<u64>,
}

impl UnderWay {
    /// the poll, while it goes on and is still one of `guards`'. a poll whose own second look at
    /// its guard found it stopped began after the end, so it's not the trace's.
    fn poll(&self, guards: &[u64]) -> Option<Poll> {
        self.cell
            .poll()
            .filter(|poll| poll.number == self.number && guards.contains(&poll.guard))
    }
}

/// how long the end first lets the polls under way go on before it looks again, twice as long at
/// each look, up to the most.
const FIRST_LOOK: std::time::Duration = std::time::Duration::from_micros(20);
const LONGEST_LOOK: std::time::Duration = std::time::Duration::from_micros(500);

/// settles every poll that began under `trace`'s guards on `slots`, before its logs close, so none
/// past the late bound is missing from it. from here no poll or park that begins is the trace's.
///
/// it waits for the polls under way to end, which their own hooks record, for as long as the late
/// bound and no longer. one still under way then has held its worker past the bound, and is
/// recorded here up to now. with `waits` false, on one of the runtime's workers, it waits for
/// nothing, and a poll under way that hasn't passed the bound yet goes unrecorded.
pub(crate) fn settle(trace: &Trace, slots: &[Arc<Slot>], waits: bool) {
    let mut guards = Vec::new();
    for slot in slots {
        for guard in slot.guards_of(trace) {
            slot.stop(guard);
            guards.push(guard);
        }
    }
    if guards.is_empty() {
        return;
    }
    // pairs with the swap as a poll begins.
    fence(Ordering::SeqCst);
    let mut under_way: Vec<UnderWay> = slots
        .iter()
        .flat_map(|slot| {
            slot.cells
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        })
        .filter_map(|cell| {
            let number = cell.poll()?.number;
            Some(UnderWay {
                cell,
                number,
                not_waiting_ns: None,
            })
        })
        .collect();
    let asked_ns = crate::monotonic_ns();
    let mut look = FIRST_LOOK;
    loop {
        under_way.retain(|under| under.poll(&guards).is_some());
        if under_way.is_empty() || !waits || crate::is_late(crate::monotonic_ns() - asked_ns, None)
        {
            break;
        }
        shikumi_parallel::pause(look);
        look = (look * 2).min(LONGEST_LOOK);
        for under in &mut under_way {
            if let Some(seen) = under.cell.worker.seen()
                && !seen.may_wait
            {
                under.not_waiting_ns = Some(seen.at_ns);
            }
        }
    }
    for under in under_way {
        let Some(poll) = under.poll(&guards) else {
            continue;
        };
        at(Point::CellRead);
        if let Some(held) = Held::so_far(&under.cell.worker, &poll, under.not_waiting_ns, trace) {
            held.record(trace, &under.cell, &poll);
        }
    }
}

/// a poll past the late bound, as whoever takes it saw it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Held {
    pub(crate) from_ns: u64,
    pub(crate) to_ns: u64,
    pub(crate) counts: Option<crate::Counts>,
    pub(crate) cpu_wait: Option<crate::CpuWait>,
    pub(crate) on_cpu: Option<crate::OnCpu>,
    pub(crate) thread: Option<u32>,
    /// the most of it that may be a wait for a CPU not over yet, where there can be one.
    pub(crate) unfinished_ns: Option<NonZeroU64>,
}

impl Held {
    /// a poll its own worker ended, read there at `after`. none where [`crate::holding`] finds it
    /// under the bound. a worker that runs its hook waits for no CPU, so nothing is unfinished.
    pub(crate) fn ended(
        poll: &Poll,
        trace: &Trace,
        to_ns: u64,
        after: Option<(u64, Schedstat)>,
    ) -> Option<Self> {
        Self::read(poll, trace, to_ns, after).judged()
    }

    fn judged(self) -> Option<Self> {
        let held_ns = self.to_ns.saturating_sub(self.from_ns);
        crate::holding(held_ns, self.cpu_wait, self.unfinished_ns).map(|_| self)
    }

    fn read(poll: &Poll, trace: &Trace, to_ns: u64, after: Option<(u64, Schedstat)>) -> Self {
        // a poll that started the trace is its trace's from the trace's start.
        let from_ns = poll.began_ns.max(trace.start_ns);
        let across = poll.before.zip(after);
        Self {
            from_ns,
            to_ns,
            counts: None,
            cpu_wait: across.and_then(|(before, after)| {
                crate::Bound::cpu_wait_across(before, (from_ns, to_ns), after)
            }),
            on_cpu: across.and_then(|(before, after)| {
                crate::Bound::on_cpu_across(before, (from_ns, to_ns), 0, after)
            }),
            thread: after.and_then(|(_, after)| after.thread),
            unfinished_ns: None,
        }
    }

    /// a poll still under way on `worker`, read from another thread and up to now. the kernel adds
    /// a wait for a CPU to a thread's counters only once it's over. so where the worker may be
    /// waiting, all it could have waited since `not_waiting_ns` is unfinished, and where the
    /// platform gives no reading of it, the poll's whole length is.
    fn so_far(
        worker: &Worker,
        poll: &Poll,
        not_waiting_ns: Option<u64>,
        trace: &Trace,
    ) -> Option<Self> {
        let Some(seen) = worker.seen() else {
            let held = Self::read(poll, trace, crate::monotonic_ns(), None);
            return Self {
                thread: worker.thread,
                unfinished_ns: NonZeroU64::new(held.to_ns.saturating_sub(held.from_ns)),
                ..held
            }
            .judged();
        };
        let held = Self::read(poll, trace, seen.at_ns, Some(seen.counters));
        if !seen.may_wait {
            return held.judged();
        }
        let since_ns = held
            .to_ns
            .saturating_sub(not_waiting_ns.unwrap_or(0).max(held.from_ns));
        // the time the counters cover in which it neither ran nor finished a wait.
        let uncounted_ns = poll.before.map_or(since_ns, |(before_ns, before)| {
            let (after_ns, after) = seen.counters;
            let ran_ns = after.on_cpu_ns.saturating_sub(before.on_cpu_ns);
            let waited_ns = after.run_delay_ns.saturating_sub(before.run_delay_ns);
            (after_ns - before_ns)
                .saturating_sub(ran_ns)
                .saturating_sub(waited_ns)
        });
        Self {
            unfinished_ns: NonZeroU64::new(since_ns.min(uncounted_ns)),
            ..held
        }
        .judged()
    }

    /// records the poll in `trace` as a held wait line, once it's taken from `cell`.
    pub(crate) fn record(self, trace: &Trace, cell: &Polled, poll: &Poll) {
        trace.waits.record_taking(
            crate::WaitKind::Held,
            poll.spawned_at,
            crate::Tags {
                task: poll.task,
                thread: self.thread,
                counts: self.counts,
                cpu_wait: self.cpu_wait,
                on_cpu: self.on_cpu,
                unfinished_wait_ns: self.unfinished_ns,
            },
            crate::Times {
                asked_ns: self.from_ns,
                began_ns: self.from_ns,
                ended_ns: self.to_ns,
            },
            || cell.take(poll.number),
        );
    }
}

/// a worker's thread, as another thread reads it.
#[derive(Debug, Default)]
struct Worker {
    thread: Option<u32>,
    clock: Option<crate::sched::ThreadClock>,
}

/// one reading of a worker from another thread.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// before anything of it was read.
    at_ns: u64,
    /// its counters, with a clock reading taken after them.
    counters: (u64, Schedstat),
    /// whether it may have been waiting for a CPU, with that wait not in its counters.
    may_wait: bool,
}

impl Worker {
    fn here() -> Self {
        Self {
            thread: shikumi_parallel::sched::thread_id(),
            clock: crate::sched::ThreadClock::here(),
        }
    }

    /// a sleeping thread waits for no CPU. neither does one on a CPU, whose own clock runs ahead of
    /// its schedstat between the kernel's updates of it. the clock is read first, so a wait that
    /// ended before it is in the schedstat read after it.
    fn seen(&self) -> Option<Seen> {
        let thread = self.thread?;
        let at_ns = crate::monotonic_ns();
        let here = shikumi_parallel::sched::thread_id() == Some(thread);
        let asleep = crate::sched::asleep(thread)?;
        let on_cpu_ns = self.clock.as_ref()?.on_cpu_ns()?;
        let counters = crate::sched::counters_of(thread)?;
        Some(Seen {
            at_ns,
            counters: (
                crate::monotonic_ns(),
                Schedstat {
                    on_cpu_ns: on_cpu_ns.max(counters.on_cpu_ns),
                    ..counters
                },
            ),
            may_wait: !here && !asleep && on_cpu_ns <= counters.on_cpu_ns,
        })
    }
}

/// a moment between two steps of a poll's record that a test stops a thread at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    /// a poll beginning has read its guard and doesn't show in its cell yet.
    GuardRead,
    /// a poll has ended and its hook hasn't looked at it.
    Ended,
    /// a trace's end has read a cell and hasn't taken its poll.
    CellRead,
}

#[cfg(not(test))]
pub(crate) fn at(_: Point) {}

#[cfg(test)]
pub(crate) use stopping::at;

/// what a test runs on its own thread at a [`Point`].
#[cfg(test)]
pub(crate) mod stopping {
    use super::Point;

    /// a point, and what the thread that reaches it runs there.
    type Stop = (Point, Box<dyn FnOnce()>);

    thread_local! {
        static STOP: std::cell::RefCell<Option<Stop>> = const { std::cell::RefCell::new(None) };
    }

    /// runs `stop` the next time this thread reaches `point`.
    pub(crate) fn once_at(point: Point, stop: impl FnOnce() + 'static) {
        STOP.with(|cell| *cell.borrow_mut() = Some((point, Box::new(stop))));
    }

    pub(crate) fn at(point: Point) {
        let stop = STOP
            .try_with(|cell| {
                let mut cell = cell.borrow_mut();
                match &*cell {
                    Some((wanted, _)) if *wanted == point => cell.take(),
                    _ => None,
                }
            })
            .ok()
            .flatten();
        if let Some((_, stop)) = stop {
            stop();
        }
    }
}

const _: () = assert!(LONGEST_LOOK.as_nanos() < SCHEDULING_BOUND_NS as u128);

#[cfg(test)]
mod tests {
    use super::*;

    // where the platform gives no reading of a worker, a poll under way as the trace ends can't be
    // told from one waiting for its CPU, so its whole length may be such a wait, and it fails
    // nothing.
    #[test]
    fn a_poll_under_way_on_a_worker_that_cannot_be_read_may_have_waited_its_whole_length() {
        let trace = Trace::start();
        let poll = Poll {
            number: 1,
            guard: 1,
            began_ns: trace.start_ns,
            spawned_at: None,
            task: None,
            before: None,
        };
        shikumi_parallel::pause(std::time::Duration::from_nanos(2 * SCHEDULING_BOUND_NS));
        let held = Held::so_far(&Worker::default(), &poll, None, &trace)
            .expect("the poll is past the bound unless it waited");
        let held_ns = held.to_ns - held.from_ns;
        assert_eq!(held.unfinished_ns, NonZeroU64::new(held_ns));
        assert_eq!(
            crate::holding(held_ns, held.cpu_wait, held.unfinished_ns),
            Some(crate::Holding::Waiting)
        );
    }
}
