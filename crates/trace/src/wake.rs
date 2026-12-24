//! the build's runtime workers' parks and unparks as wake lines of its trace, with what woke each,
//! and every task poll that held its worker past the late bound as a held wait line. the file owns
//! the runtime's hooks, which record into the trace a [`Waking`] names for the runtime, and the
//! [`Watched`] wrapper, whose wakers mark where each wake was fired. `poll.rs` keeps the poll each
//! worker has under way.

use std::fmt;
use std::num::NonZeroU32;
use std::panic::Location;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicUsize, Ordering, fence};
use std::task::{Context, Poll, Wake, Waker};

use crate::poll::{self, Held, Polled, Slot};
use crate::{Trace, WakeSite, WakeSource, WokenBy};

/// what the runtime's park and unpark hooks on a thread record into, the thread's voluntary
/// switches as it last parked, and what a wake fired on the thread says of a park.
struct ThreadWaking {
    /// the runtime's slot, which every thread its hooks started shares, or one of the thread's
    /// own on a current-thread runtime, which starts none but its blocking pool's.
    slot: std::cell::RefCell<Option<Arc<Slot>>>,
    switches: std::cell::Cell<Option<u64>>,
    here: std::cell::Cell<Here>,
    /// how many watched futures are being polled on the thread, one inside another. only the
    /// outermost, the task's own, takes the sleeps its poll made, so none is counted twice.
    polling: std::cell::Cell<u32>,
    /// how long the watched polls inside the one being polled took so far. each poll is busy by
    /// its own time less theirs, so a long poll names the future whose own work held it.
    nested_ns: std::cell::Cell<u64>,
    /// the thread's polls, made at its first one.
    polled: std::cell::OnceCell<Arc<Polled>>,
    /// how many polls the thread has begun, which numbers them.
    polls: std::cell::Cell<u64>,
    /// what the kernel had counted of the thread at its last wake under a trace, read where its
    /// unpark hook already reads. a build's held line counts from it.
    woke: std::cell::Cell<Option<crate::Usage>>,
    /// what the kernel had counted of the thread as the poll under way began, where the trace
    /// reads the counters at every poll's start.
    poll_usage: std::cell::Cell<Option<crate::Usage>>,
    /// the outermost watched poll under way on the thread, by [`POLLS`]' number for it.
    poll: std::cell::Cell<u64>,
}

/// numbers each outermost watched poll in the process, from 1, in the order they begin. it tells
/// the units one poll started from those the next did.
static POLLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// the outermost watched poll under way on this thread, by its number. none outside one.
pub fn poll_number() -> Option<u64> {
    WAKING
        .try_with(|waking| (waking.polling.get() > 0).then(|| waking.poll.get()))
        .ok()
        .flatten()
}

thread_local! {
    static WAKING: ThreadWaking = const {
        ThreadWaking {
            slot: std::cell::RefCell::new(None),
            switches: std::cell::Cell::new(None),
            here: std::cell::Cell::new(Here::Elsewhere),
            polling: std::cell::Cell::new(0),
            nested_ns: std::cell::Cell::new(0),
            polled: std::cell::OnceCell::new(),
            polls: std::cell::Cell::new(0),
            woke: std::cell::Cell::new(None),
            poll_usage: std::cell::Cell::new(None),
            poll: std::cell::Cell::new(0),
        }
    };
}

/// how long one poll of a build's task may hold its worker before it's a wait of its own, a busy
/// wait line naming the task. fifty polls this long one after another would make a step late by
/// [`crate::SCHEDULING_BOUND_NS`], so a poll under it is noise in that bound's terms and a
/// poll past it is worth its line. it's also far above the two clock readings that time it.
pub const BUSY: std::time::Duration = std::time::Duration::from_micros(100);

/// the readings of the thread's scheduler counters a watched poll takes, each with the clock it
/// was read at. one is the worker's latest as the poll begins, a thread-local copy. the other is a
/// read of its own as a poll past [`BUSY`] ends. a test plants them, so its polls run on their CPU
/// exactly as long as it says, whatever the machine's load.
mod readings {
    #[cfg(not(test))]
    pub(super) fn latest() -> Option<(u64, crate::Schedstat)> {
        crate::sched::latest()
    }

    #[cfg(not(test))]
    pub(super) fn now() -> Option<(u64, crate::Schedstat)> {
        // read before its clock, so time off its CPU between the two counts as outside the poll.
        let counters = crate::sched::read()?;
        Some((crate::monotonic_ns(), counters))
    }

    #[cfg(test)]
    pub(super) use planted::{latest, now};

    /// counters a test plants on its thread. its time on a CPU is what [`planted::ran`] says it
    /// ran, and nothing else it does, so a stretch it spins without saying is off its CPU.
    #[cfg(test)]
    pub(super) mod planted {
        use crate::Schedstat;

        thread_local! {
            static ON_CPU_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
        }

        /// planted counters on this thread while it lives.
        pub(crate) struct Plant;

        impl Plant {
            pub(crate) fn new() -> Self {
                ON_CPU_NS.with(|on_cpu| on_cpu.set(Some(0)));
                Self
            }
        }

        impl Drop for Plant {
            fn drop(&mut self) {
                ON_CPU_NS.with(|on_cpu| on_cpu.set(None));
            }
        }

        /// holds the thread for `held` and counts all of it as on its CPU.
        pub(crate) fn ran(held: std::time::Duration) {
            let held_ns = held.as_nanos() as u64;
            let until = crate::monotonic_ns() + held_ns;
            while crate::monotonic_ns() < until {
                std::hint::spin_loop();
            }
            ON_CPU_NS.with(|on_cpu| on_cpu.set(on_cpu.get().map(|ns| ns + held_ns)));
        }

        fn planted() -> Option<Schedstat> {
            ON_CPU_NS
                .with(std::cell::Cell::get)
                .map(|on_cpu_ns| Schedstat {
                    on_cpu_ns,
                    run_delay_ns: 0,
                    thread: shikumi_parallel::sched::thread_id(),
                })
        }

        pub(in crate::wake) fn latest() -> Option<(u64, Schedstat)> {
            match planted() {
                Some(counters) => Some((crate::monotonic_ns(), counters)),
                None => crate::sched::latest(),
            }
        }

        pub(in crate::wake) fn now() -> Option<(u64, Schedstat)> {
            let counters = planted().or_else(crate::sched::read)?;
            Some((crate::monotonic_ns(), counters))
        }
    }
}

/// the trace a [`Waking`] names, as the runtime's hooks find it. a poll that began under the guard
/// still finds it once the guard is dropped, for as long as the trace lives.
#[derive(Debug)]
pub(crate) struct Live {
    guard: u64,
    trace: std::sync::Weak<Trace>,
    /// set as the guard is settled. a hook that finds it set records nothing.
    ended: AtomicBool,
    /// the hooks holding the trace now, each from before it looks at `ended` until it has let the
    /// trace go.
    holders: AtomicUsize,
    /// the thread [`Waking::settle`] waits on, for the last hook to let go to wake.
    settler: std::sync::Mutex<Option<std::thread::Thread>>,
}

impl Live {
    pub(crate) fn guard(&self) -> u64 {
        self.guard
    }

    pub(crate) fn trace(&self) -> &std::sync::Weak<Trace> {
        &self.trace
    }
}

/// a hook's hold on the trace while it records. the trace is let go before the hold, since a
/// struct's fields drop in the order they're declared, so once no hook holds the guard's record
/// none holds the trace.
struct Recording {
    trace: Arc<Trace>,
    _hold: Hold,
}

/// a hook counted among the guard's record's holders until it's dropped.
struct Hold {
    live: Arc<Live>,
}

impl Hold {
    fn of(live: Arc<Live>) -> Self {
        live.holders.fetch_add(1, Ordering::SeqCst);
        Self { live }
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        // the last hook to let go of an ended guard's trace wakes whoever settles it.
        if self.live.holders.fetch_sub(1, Ordering::SeqCst) == 1
            && self.live.ended.load(Ordering::SeqCst)
            && let Some(settler) = self
                .live
                .settler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
        {
            settler.unpark();
        }
    }
}

impl std::ops::Deref for Recording {
    type Target = Trace;

    fn deref(&self) -> &Trace {
        &self.trace
    }
}

impl ThreadWaking {
    /// the thread's slot. a thread no hook started, the one driving a current-thread runtime, gets
    /// one of its own.
    fn slot(&self) -> Arc<Slot> {
        Arc::clone(
            self.slot
                .borrow_mut()
                .get_or_insert_with(|| Arc::new(Slot::default())),
        )
    }

    /// the trace of the live guard.
    fn trace(&self) -> Option<Recording> {
        let live = self.slot.borrow().as_ref()?.live()?;
        Self::recording(live)
    }

    /// the trace of the guard numbered `guard`, live or dropped.
    fn trace_of(&self, guard: u64) -> Option<Recording> {
        let live = self.slot.borrow().as_ref()?.guard_numbered(guard)?;
        Self::recording(live)
    }

    fn recording(live: Arc<Live>) -> Option<Recording> {
        let hold = Hold::of(live);
        // pairs with the fence as the guard is settled. either a settler sees this hold, or this
        // sees `ended`.
        fence(Ordering::SeqCst);
        if hold.live.ended.load(Ordering::SeqCst) {
            return None;
        }
        Some(Recording {
            trace: hold.live.trace.upgrade()?,
            _hold: hold,
        })
    }
}

/// whether this thread runs the tasks of a runtime whose slot is one of `slots`.
pub(crate) fn is_worker_of(slots: &[Arc<Slot>]) -> bool {
    WAKING
        .try_with(|waking| {
            matches!(waking.here.get(), Here::Running | Here::Parked)
                && waking
                    .slot
                    .borrow()
                    .as_ref()
                    .is_some_and(|slot| slots.iter().any(|traced| Arc::ptr_eq(traced, slot)))
        })
        .unwrap_or(false)
}

/// whether this is one of the workers `trace`'s runtime hooks record on. that's a thread of the
/// runtime the trace is waking that runs its tasks, never one of its blocking pool's.
pub(crate) fn is_runtime_thread_of(trace: &Trace) -> bool {
    WAKING
        .try_with(|waking| {
            matches!(waking.here.get(), Here::Running | Here::Parked)
                && waking.slot.borrow().as_ref().is_some_and(|slot| {
                    slot.live()
                        .is_some_and(|live| std::ptr::eq(live.trace.as_ptr(), trace))
                })
        })
        .unwrap_or(false)
}

/// while it lives, the parks, unparks and polls that begin on the runtime it was made on are the
/// trace's that made it. dropped, no later one is, so a runtime that outlives the build records
/// nothing of what comes after. its drop waits for nothing, since it may run on a runtime worker. a
/// poll that began before the drop is still the trace's, recorded by its own hook as it ends or by
/// the trace's finish, whichever comes first.
#[derive(Debug)]
pub struct Waking {
    live: Arc<Live>,
    slot: Arc<Slot>,
}

impl Waking {
    /// ends the guard, as dropping it does, and returns once no hook holds its trace, so its owner
    /// can take the trace whole. it waits for the polls under way as [`Trace::finish`] does, and
    /// for any hook mid-record, so it's for a thread that runs none of the runtime's tasks.
    pub fn settle(self) {
        let live = Arc::clone(&self.live);
        if let Some(trace) = live.trace.upgrade() {
            trace.settle_polls();
        }
        *live
            .settler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::thread::current());
        drop(self);
        live.ended.store(true, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        while live.holders.load(Ordering::SeqCst) != 0 {
            std::thread::park();
        }
    }
}

impl Drop for Waking {
    fn drop(&mut self) {
        self.slot.stop(self.live.guard);
    }
}

/// the runtime's park hook. it records the park, and the thread's voluntary switches so far, which
/// [`unparked`] compares to tell a park that blocked from one that didn't. a wake marked before
/// the park ended none of it, so it's let go here.
fn parking() {
    WAKING.with(|waking| {
        let Some(trace) = waking.trace() else {
            return;
        };
        trace.woken.take();
        waking.here.set(Here::Parked);
        trace.wake(WakeSource::Park);
        // read after the park's own wake is recorded, so anything that record waits on, its
        // thread's first part of the log, isn't counted as the park's.
        waking.switches.set(voluntary_switches());
    });
}

/// the runtime's unpark hook. a park runs both hooks whether or not the worker blocked. a worker
/// that finds work as it goes to park doesn't park at all, and a driver with events ready returns
/// at once (tokio 1.54.1, runtime/scheduler/multi_thread/worker.rs, `Context::park`). so it records
/// the worker as having blocked only when the kernel counted a voluntary switch of it since
/// [`parking`].
fn unparked() {
    WAKING.with(|waking| {
        let Some(trace) = waking.trace() else {
            return;
        };
        let usage = thread_usage();
        let source = match (
            waking.switches.take(),
            usage.map(|usage| usage.voluntary_switches),
        ) {
            (Some(before), Some(after)) if after > before => WakeSource::Woke,
            (Some(_), Some(_)) => WakeSource::Ready,
            _ => WakeSource::Unmeasured,
        };
        waking.here.set(Here::Running);
        let (by, site) = trace.woken.take().unwrap_or_else(|| (unwatched(), None));
        trace.record_wake(source, Some(by), site.and_then(wake_site));
        waking.woke.set(usage);
    });
}

/// how many times the kernel has switched this thread out because it waited.
fn voluntary_switches() -> Option<u64> {
    thread_usage().map(|usage| usage.voluntary_switches)
}

/// what the kernel has counted of `who`, `RUSAGE_THREAD` for the calling thread or `RUSAGE_SELF`
/// for the whole process. none where it won't say.
#[cfg(target_os = "linux")]
pub(crate) fn rusage(who: libc::c_int) -> Option<libc::rusage> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes one rusage into the pointer, which points at a live local of that
    // type, for `who`, which the kernel checks.
    let status = unsafe { libc::getrusage(who, usage.as_mut_ptr()) };
    if status != 0 {
        return None;
    }
    // SAFETY: the call succeeded, so it wrote the whole rusage, and a zeroed one is valid anyway.
    Some(unsafe { usage.assume_init() })
}

/// what the kernel has counted of this thread so far, its page faults and its switches.
#[cfg(target_os = "linux")]
pub(crate) fn thread_usage() -> Option<crate::Usage> {
    let usage = rusage(libc::RUSAGE_THREAD)?;
    Some(crate::Usage {
        minor_faults: u64::try_from(usage.ru_minflt).ok()?,
        major_faults: u64::try_from(usage.ru_majflt).ok()?,
        voluntary_switches: u64::try_from(usage.ru_nvcsw).ok()?,
        involuntary_switches: u64::try_from(usage.ru_nivcsw).ok()?,
    })
}

/// other kernels don't count a thread's own faults and switches, so a wake there is unmeasured and
/// a held line carries no counts.
#[cfg(not(target_os = "linux"))]
pub(crate) fn thread_usage() -> Option<crate::Usage> {
    None
}

/// sets up a runtime's hooks as a build's runtime has them. its workers' parks and unparks go into
/// the trace [`Trace::waking`] names on it. each thread it starts is known as a blocking-pool
/// thread until it runs a task, so a wake fired from the pool is named [`WokenBy::Blocking`]. the
/// start hook runs on every thread the runtime starts, its workers among them, since a
/// multi-thread runtime starts its workers through its blocking pool (tokio 1.54.1,
/// runtime/blocking/pool.rs, `Inner::run`, and runtime/scheduler/multi_thread/worker.rs,
/// `create` and `launch`).
pub fn watch_wakes(builder: &mut tokio::runtime::Builder) -> &mut tokio::runtime::Builder {
    watch_wakes_then(builder, || {}, || {})
}

/// [`watch_wakes`], running `after_park` once the park hook has recorded a park and
/// `after_unpark` once the unpark hook has recorded the worker coming back. a test fires its
/// planted source after a park, so the source is sure to end a park and not to come before one.
/// it holds a worker after an unpark, where the worker runs no task until the hook returns.
pub fn watch_wakes_then(
    builder: &mut tokio::runtime::Builder,
    after_park: impl Fn() + Send + Sync + 'static,
    after_unpark: impl Fn() + Send + Sync + 'static,
) -> &mut tokio::runtime::Builder {
    let slot = Arc::new(Slot::default());
    builder
        .on_thread_start(move || {
            WAKING.with(|waking| {
                *waking.slot.borrow_mut() = Some(Arc::clone(&slot));
                waking.here.set(Here::Blocking);
            });
        })
        .on_thread_park(move || {
            parking();
            after_park();
        })
        .on_thread_unpark(move || {
            unparked();
            after_unpark();
        })
        .on_before_task_poll(|task| polling_task(task.spawned_at()))
        .on_after_task_poll(|_| polled_task())
}

/// the runtime's hook before it polls a task spawned at `spawned_at`. it begins the poll in the
/// worker's cell, for [`polled_task`] or the trace's end to read.
fn polling_task(spawned_at: &'static Location<'static>) {
    let _ = WAKING.try_with(|waking| {
        let slot = waking.slot.borrow();
        let slot = match &*slot {
            Some(own) => Arc::clone(own),
            None => {
                drop(slot);
                waking.slot()
            }
        };
        let polled = waking.polled.get_or_init(|| {
            let cell = Arc::new(Polled::here());
            slot.add_cell(Arc::clone(&cell));
            cell
        });
        // a build's poll reads nothing of the kernel's here, which every poll would pay for. it
        // keeps the latest reading its worker took, which a poll that stamps a step replaces
        // inside itself, after the poll began. a worker that hasn't taken a reading yet, one
        // that took up a task without parking since it started, takes one here, once.
        let read_now = || {
            let ns = crate::monotonic_ns();
            crate::sched::Moment::on_this_thread(ns)
                .counters()
                .map(|counters| (ns, counters))
        };
        let before = if slot.counts_each_poll() {
            waking.poll_usage.set(thread_usage());
            read_now()
        } else {
            readings::latest().or_else(read_now)
        };
        let number = waking.polls.get() + 1;
        waking.polls.set(number);
        polled.begin(&slot, number, spawned_at, before, crate::monotonic_ns());
    });
}

/// the runtime's hook after it polled a task. a poll that held its worker past the late bound is
/// a held wait line, unless the worker's readings show it waited long enough for a CPU to bring it
/// under. the line names where the task was spawned, the worker's thread, and the trace's number
/// for the task where it's a watched one, whose spans say what it was doing. every task the
/// runtime polls passes here, whatever spawned it, so no poll that holds a worker goes unnamed.
///
/// a poll under the bound touches nothing but its worker's own cell. only one past it reads the
/// kernel's counters and looks its trace up.
fn polled_task() {
    poll::at(poll::Point::Ended);
    let _ = WAKING.try_with(|waking| {
        let Some(polled) = waking.polled.get() else {
            return;
        };
        // none for a poll the trace's end has recorded already.
        let Some(began_ns) = polled.began_ns() else {
            return;
        };
        let to_ns = crate::monotonic_ns();
        if crate::is_late(to_ns - began_ns, None) {
            record_held(waking, polled, to_ns);
        }
        polled.end();
    });
}

/// records the poll that ended at `to_ns` on this thread, where its readings leave it past the
/// late bound.
fn record_held(waking: &ThreadWaking, polled: &Polled, to_ns: u64) {
    let Some(poll) = polled.poll() else {
        return;
    };
    let Some(trace) = waking.trace_of(poll.guard) else {
        return;
    };
    let Some(held) = Held::ended(&poll, &trace, to_ns, readings::now()) else {
        return;
    };
    let counted = if trace.counts_each_poll() {
        waking
            .poll_usage
            .take()
            .map(|usage| (crate::CountedSince::Poll, usage))
    } else {
        waking
            .woke
            .get()
            .map(|usage| (crate::CountedSince::Woke, usage))
    };
    let counts = counted
        .zip(thread_usage())
        .map(|((since, before), now)| crate::Counts {
            since,
            usage: now.since(before),
        });
    Held { counts, ..held }.record(&trace, polled, &poll);
}

/// what a wake fired on a thread says of a worker's park. Tokio's driver fires its I/O, signal and
/// timer wakes on a parked worker between the park and unpark hooks (tokio 1.54.1,
/// runtime/scheduler/multi_thread/worker.rs, `Context::park` and `park_internal`). a wake a worker
/// fires while it runs a task ends no park. nor does a wake the driver fires while a running
/// worker polls it with a zero timeout, which runs no hooks and never blocks. that happens every
/// `event_interval` ticks in `Context::maintenance`, and with only deferred wakes pending in
/// `Context::run`, each through `park_yield` (the same file).
#[derive(Debug, Clone, Copy)]
enum Here {
    Elsewhere,
    Blocking,
    Running,
    Parked,
}

impl Here {
    fn woken_by(self) -> Option<WokenBy> {
        match self {
            Self::Parked => Some(WokenBy::Driver),
            Self::Running => None,
            Self::Blocking => Some(WokenBy::Blocking),
            Self::Elsewhere if shikumi_parallel::rayon::current_thread_index().is_some() => {
                Some(WokenBy::Pool)
            }
            Self::Elsewhere => Some(WokenBy::Thread),
        }
    }
}

/// a job's or a thread's site as its wake line writes it. none only for a line zero, which no
/// compiler gives.
fn wake_site(site: &'static Location<'static>) -> Option<WakeSite> {
    Some(WakeSite {
        file: site.file().into(),
        line: NonZeroU32::new(site.line())?,
    })
}

/// the first watched wake since any worker last came back, shared by every watched
/// future's waker, with the site of the job or the thread that fired it.
#[derive(Debug, Default)]
pub(crate) struct Woken {
    /// [`EMPTY`], [`CLAIMED`] while a wake writes its mark, or a [`WokenBy`] by its place in the
    /// set, plus [`MARKED`].
    state: AtomicU8,
    /// null, or the site the marking wake's job was started from. only the wake that claimed the
    /// mark writes it, and only [`Woken::take`] frees the mark again, so it holds still while the
    /// mark does.
    site: AtomicPtr<Location<'static>>,
}

const EMPTY: u8 = 0;
const CLAIMED: u8 = 1;
const MARKED: u8 = 2;

impl Woken {
    /// the first wake since the last [`Woken::take`] is the one that ended the park, and a later
    /// one found the thread already coming back.
    fn mark(&self, by: WokenBy, site: Option<&'static Location<'static>>) {
        if self
            .state
            .compare_exchange(EMPTY, CLAIMED, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            let site = site.map_or(std::ptr::null_mut(), |site| {
                std::ptr::from_ref(site).cast_mut()
            });
            self.site.store(site, Ordering::Relaxed);
            self.state.store(by as u8 + MARKED, Ordering::Release);
        }
    }

    /// a mark still being written is left for the next take. its wake hasn't been passed on yet,
    /// so it ended no park before this one.
    fn take(&self) -> Option<(WokenBy, Option<&'static Location<'static>>)> {
        let state = self.state.load(Ordering::Acquire);
        let by = *WokenBy::ALL.get(usize::from(state.checked_sub(MARKED)?))?;
        let site = self.site.load(Ordering::Relaxed);
        self.state
            .compare_exchange(state, EMPTY, Ordering::Release, Ordering::Relaxed)
            .ok()?;
        // SAFETY: `mark` stores null or a pointer made from a `&'static Location`, which lives
        // for the whole process and is never written through.
        let site = unsafe { site.as_ref() };
        Some((by, site))
    }
}

/// a future whose wakes are marked with where they were fired, for the unpark of the worker they
/// end. the mark is the trace's, not a worker's. Tokio picks which worker a wake unparks, so the
/// first watched wake since any worker last came back is the one the next unpark takes. a task
/// Tokio wakes from another thread goes through Tokio's own waker. so a build's root and its tasks
/// are each wrapped where they start. a task that isn't leaves a park it ended named
/// [`WokenBy::Unwatched`] or [`WokenBy::Unseen`].
///
/// it also records the waits its task's polls and jobs tell it of: each job its task awaited, the
/// sleeps they made, and each poll that held its worker past [`BUSY`].
pub struct Watched<F> {
    // boxed once, so the wrapper is `Unpin` and polling it needs no unsafe projection.
    future: Pin<Box<F>>,
    /// where the task was watched from, which its busy waits name.
    site: &'static Location<'static>,
    /// the task's number in its trace, which every line made while it's polled, and every job it
    /// starts, carries.
    task: u64,
    woken: Arc<Woken>,
    waits: crate::Waits,
    /// the waker the future was last polled with, wrapped, made again only when that changes.
    /// a Tokio task's waker is the same at every poll, so a wake costs no allocation.
    waker: Option<(Arc<Watch>, Waker)>,
    /// whether its first poll inside another task's has been recorded.
    nested_seen: bool,
}

impl<F> fmt::Debug for Watched<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watched").finish_non_exhaustive()
    }
}

impl<F: Future> Future for Watched<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let this = self.get_mut();
        let waker = match &this.waker {
            Some((watch, waker)) if watch.inner.will_wake(cx.waker()) => waker,
            _ => {
                let watch = Arc::new(Watch {
                    inner: cx.waker().clone(),
                    woken: Arc::clone(&this.woken),
                    waits: this.waits.clone(),
                });
                let waker = Waker::from(Arc::clone(&watch));
                &this.waker.insert((watch, waker)).1
            }
        };
        let mut cx = Context::from_waker(waker);
        let task = Some(this.task);
        let future = &mut this.future;
        // only a worker runs tasks, and one can run a task before its first park, still known as
        // the blocking-pool thread it was started as.
        if tokio::task::try_id().is_some() {
            let _ = WAKING.try_with(|waking| {
                if matches!(waking.here.get(), Here::Blocking | Here::Elsewhere) {
                    waking.here.set(Here::Running);
                }
            });
        }
        let polling = Polling::enter();
        let outermost = polling.outermost;
        // a future polled inside another task's poll waits on that task's behalf, which its lines
        // say through the task it was first polled in.
        if !outermost && !this.nested_seen {
            if let Some(parent) = shikumi_parallel::owner() {
                this.waits.nested(this.task, parent);
            }
            this.nested_seen = true;
        }
        // the task's own watched future names the task for a held line its poll may end in.
        if outermost {
            let _ = WAKING.try_with(|waking| {
                if let Some(polled) = waking.polled.get() {
                    polled.of_task(this.task);
                }
            });
        }
        let before = readings::latest();
        let from_ns = crate::monotonic_ns();
        let polled = shikumi_parallel::owning(task, || match outermost {
            true => shikumi_parallel::telling(|| future.as_mut().poll(&mut cx)),
            false => future.as_mut().poll(&mut cx),
        });
        let to_ns = crate::monotonic_ns();
        let inner_ns = polling.leave(to_ns - from_ns);
        if outermost {
            record_sleeps(&this.waits);
        }
        // the line covers the whole poll, so a reader sees what it held, but only the future
        // whose own wall passed the bound writes one. only such a poll reads its thread's
        // counters, against the latest reading before it rather than one of its own. reading
        // them at a poll's start costs a system call.
        if (to_ns - from_ns).saturating_sub(inner_ns) > BUSY.as_nanos() as u64 {
            let on_cpu = before.zip(readings::now()).and_then(|(before, after)| {
                crate::Bound::on_cpu_across(before, (from_ns, to_ns), inner_ns, after)
            });
            this.waits.record_on(
                crate::WaitKind::Busy,
                Some(this.site),
                None,
                crate::Tags {
                    task,
                    on_cpu,
                    ..crate::Tags::default()
                },
                crate::Times {
                    asked_ns: from_ns,
                    began_ns: from_ns,
                    ended_ns: to_ns,
                },
            );
        }
        polled
    }
}

/// one watched poll's place among those on its thread, given back as it ends, however it ends.
/// a task's panic is caught by its runtime, which goes on polling on the same thread.
struct Polling {
    outermost: bool,
    /// the time the polls inside the enclosing one had taken as this one began.
    enclosing_ns: u64,
    left: bool,
}

impl Polling {
    fn enter() -> Self {
        WAKING
            .try_with(|waking| {
                let outermost = waking.polling.replace(waking.polling.get() + 1) == 0;
                if outermost {
                    waking
                        .poll
                        .set(POLLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1);
                }
                Self {
                    outermost,
                    enclosing_ns: waking.nested_ns.replace(0),
                    left: false,
                }
            })
            .unwrap_or(Self {
                outermost: false,
                enclosing_ns: 0,
                left: true,
            })
    }

    /// ends the poll, which took `took_ns` in all. it gives back how long the watched polls inside
    /// it took, and counts all of it as the enclosing poll's nested time.
    fn leave(mut self, took_ns: u64) -> u64 {
        self.left = true;
        WAKING
            .try_with(|waking| {
                waking.polling.set(waking.polling.get().saturating_sub(1));
                waking.nested_ns.replace(self.enclosing_ns + took_ns)
            })
            .unwrap_or(0)
    }
}

impl Drop for Polling {
    fn drop(&mut self) {
        if self.left {
            return;
        }
        let _ = WAKING.try_with(|waking| {
            waking.polling.set(waking.polling.get().saturating_sub(1));
            waking.nested_ns.set(self.enclosing_ns);
        });
    }
}

/// records the sleeps the thread kept since [`shikumi_parallel::telling`] last started, as the
/// sleep waits of the build `waits` records.
fn record_sleeps(waits: &crate::Waits) {
    for sleep in shikumi_parallel::sleeps() {
        waits.record(
            crate::WaitKind::Sleep,
            Some(sleep.site),
            None,
            sleep.owner,
            (sleep.from_ns, sleep.from_ns, sleep.to_ns),
        );
    }
}

struct Watch {
    inner: Waker,
    woken: Arc<Woken>,
    waits: crate::Waits,
}

impl Wake for Watch {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    // marked before the wake it passes on, which is what unparks a worker. a job's
    // result's wake carries the job's site and times, so the job and the sleeps it made are
    // waits of this build's, whether or not the wake ends a park.
    fn wake_by_ref(self: &Arc<Self>) {
        let here = WAKING
            .try_with(|waking| waking.here.get())
            .unwrap_or(Here::Elsewhere);
        let site = shikumi_parallel::site();
        if let Some(by) = here.woken_by() {
            self.woken.mark(by, site.filter(|_| by.sited()));
        }
        if let Some(site) = site
            && let Some(job) = shikumi_parallel::take_job()
        {
            self.waits.record(
                crate::WaitKind::Job,
                Some(site),
                None,
                job.owner,
                (job.handed_ns, job.taken_ns, job.ended_ns),
            );
            record_sleeps(&self.waits);
        }
        self.inner.wake_by_ref();
    }
}

/// what woke a worker no watched wake ended the park of. a task woken from a thread outside the
/// runtime waits in the runtime's global queue until a worker takes it, after that worker's unpark
/// hook (tokio 1.54.1, runtime/scheduler/multi_thread/worker.rs, `Handle::schedule_task` and
/// `Context::run`), and `global_queue_depth` is that queue's length (runtime/metrics/runtime.rs).
fn unwatched() -> WokenBy {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.metrics().global_queue_depth() > 0 => WokenBy::Unwatched,
        _ => WokenBy::Unseen,
    }
}

impl Trace {
    /// `future`, its wakes marked with where they're fired, for the unpark line of the park they
    /// end on a worker of the runtime [`Trace::waking`] ran on. each of its polls past [`BUSY`] is
    /// a busy wait naming the caller. it costs one allocation for the future and one for its waker,
    /// at its first poll, none per wake, and two clock readings per poll.
    #[track_caller]
    pub fn watched<F: Future>(&self, future: F) -> Watched<F> {
        Watched {
            future: Box::pin(future),
            site: Location::caller(),
            task: self
                .tasks
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            woken: Arc::clone(&self.woken),
            waits: self.waits.clone(),
            waker: None,
            nested_seen: false,
        }
    }

    /// makes this trace the one the parks, unparks and polls of the runtime this runs on are
    /// recorded into, on every worker, until the guard is dropped. a thread no hook started, the
    /// one driving a current-thread runtime, gets a slot of its own, since that runtime runs its
    /// hooks and every task there. the poll that makes the guard is the trace's too. the guard
    /// holds only a weak handle, so it never keeps a trace alive. its drop doesn't wait for a hook
    /// mid-record, and an owner that takes the trace whole calls [`Waking::settle`] instead.
    pub fn waking(self: &Arc<Self>) -> Waking {
        let guard = poll::next_guard();
        let live = Arc::new(Live {
            guard,
            trace: Arc::downgrade(self),
            ended: AtomicBool::new(false),
            holders: AtomicUsize::new(0),
            settler: std::sync::Mutex::new(None),
        });
        let slot = WAKING.with(|waking| {
            // the build's future runs as a task, so the thread making the guard runs tasks.
            waking.here.set(Here::Running);
            waking.slot()
        });
        {
            let mut slots = self
                .slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !slots.iter().any(|traced| Arc::ptr_eq(traced, &slot)) {
                slots.push(Arc::clone(&slot));
            }
        }
        slot.start(Arc::clone(&live), self.counts_each_poll());
        WAKING.with(|waking| {
            if let Some(polled) = waking.polled.get() {
                polled.join(guard);
            }
        });
        // a wake marked before the runtime was the trace's ended no park of it.
        self.woken.take();
        Waking { live, slot }
    }

    /// settles the polls that began under the trace's guards, as [`poll::settle`] says. on one of
    /// the runtime's own workers it waits for none of them.
    pub(crate) fn settle_polls(&self) {
        let slots = self
            .slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        poll::settle(self, &slots, !is_worker_of(&slots));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Condvar, Mutex};

    use tokio::io::AsyncReadExt;

    use super::*;

    // each mark reads back as itself, once, and the first since a take is the one kept, with
    // its own site.
    #[test]
    fn a_wake_mark_keeps_the_first_since_it_was_taken() {
        let woken = Woken::default();
        let here = Location::caller();
        for &by in WokenBy::ALL {
            woken.mark(by, None);
            assert_eq!(woken.take(), Some((by, None)));
            assert_eq!(woken.take(), None);
        }
        woken.mark(WokenBy::Pool, Some(here));
        woken.mark(WokenBy::Blocking, None);
        assert_eq!(woken.take(), Some((WokenBy::Pool, Some(here))));
    }

    /// a runtime with the build's hooks and the guard of `trace`'s waking on it, and a thread that
    /// took the trace through the runtime's slot as a hook does and holds it, mid-record, until
    /// the sender it gives is sent to or dropped.
    fn held_mid_record(
        trace: &Arc<Trace>,
    ) -> (
        tokio::runtime::Runtime,
        Waking,
        std::sync::mpsc::Sender<()>,
        std::thread::JoinHandle<()>,
    ) {
        let runtime = watch_wakes(tokio::runtime::Builder::new_multi_thread().worker_threads(1))
            .build()
            .unwrap();
        let guard = runtime
            .block_on(runtime.spawn({
                let trace = Arc::clone(trace);
                async move { trace.waking() }
            }))
            .unwrap();
        let slot = Arc::clone(&guard.slot);
        let (took, taken) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let hook = std::thread::spawn(move || {
            WAKING.with(|waking| *waking.slot.borrow_mut() = Some(slot));
            let recording = WAKING.with(ThreadWaking::trace).expect("the guard is live");
            took.send(()).unwrap();
            let _ = released.recv();
            drop(recording);
        });
        taken.recv().unwrap();
        (runtime, guard, release, hook)
    }

    // a hook that took the trace before its guard ended finishes its record on its own. the
    // guard's drop on a runtime worker doesn't wait for it, since a hook preempted mid-record
    // would hold the worker, and every task behind it, for as long as the scheduler keeps the
    // hook off its CPU.
    #[test]
    fn the_guard_s_drop_on_a_worker_waits_for_no_hook() {
        let trace = Arc::new(Trace::start());
        let (runtime, guard, release, hook) = held_mid_record(&trace);
        let (dropped, returned) = std::sync::mpsc::channel();
        runtime.spawn(async move {
            drop(guard);
            dropped.send(()).unwrap();
        });
        // the hook holds the trace until it's told to let go, so a drop that waits for it can't
        // return within any bound. one that doesn't returns at once.
        let returned = returned.recv_timeout(std::time::Duration::from_secs(10));
        release.send(()).unwrap();
        hook.join().unwrap();
        assert!(
            returned.is_ok(),
            "the guard's drop on a worker waited for a hook's record to end"
        );
    }

    // an owner that takes the trace whole settles its guard, which waits for a hook that took the
    // trace before the end. this one lets go only once it sees the guard ended.
    #[test]
    fn a_settled_guard_leaves_the_trace_whole() {
        let trace = Arc::new(Trace::start());
        let runtime = watch_wakes(tokio::runtime::Builder::new_multi_thread().worker_threads(1))
            .build()
            .unwrap();
        let guard = runtime
            .block_on(runtime.spawn({
                let trace = Arc::clone(&trace);
                async move { trace.waking() }
            }))
            .unwrap();
        let slot = Arc::clone(&guard.slot);
        let (took, taken) = std::sync::mpsc::channel();
        let hook = std::thread::spawn(move || {
            WAKING.with(|waking| *waking.slot.borrow_mut() = Some(slot));
            let recording = WAKING.with(ThreadWaking::trace).expect("the guard is live");
            took.send(()).unwrap();
            while !recording._hold.live.ended.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            drop(recording);
        });
        taken.recv().unwrap();
        guard.settle();
        assert!(
            Arc::into_inner(trace).is_some(),
            "a hook held the trace past its guard's settle"
        );
        hook.join().unwrap();
    }

    /// the runtime thread's parks, counted once each is recorded, for a planted source to wait on.
    #[derive(Default)]
    struct Parks {
        seen: Mutex<u64>,
        parked: Condvar,
    }

    impl Parks {
        fn parked(&self) {
            *self.seen.lock().unwrap() += 1;
            self.parked.notify_all();
        }

        fn count(&self) -> u64 {
            *self.seen.lock().unwrap()
        }

        /// returns once the thread has parked after `count` parks.
        fn wait_past(&self, count: u64) {
            let seen = self.seen.lock().unwrap();
            drop(self.parked.wait_while(seen, |seen| *seen <= count).unwrap());
        }
    }

    /// what woke each unpark, and the site it names, from a run of `plant` as the build's root on
    /// a runtime with the build's hooks. a plant reads the park count on its first poll and fires
    /// its source past it. no park comes between that read and the poll registering the plant's
    /// waker, and the thread parks only after that poll. so the source fires from a park and never
    /// before one.
    fn woken_by<F: Future<Output = ()>>(
        plant: impl FnOnce(Arc<Parks>) -> F,
    ) -> Vec<(WokenBy, Option<WakeSite>)> {
        let parks = Arc::new(Parks::default());
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all();
        let notified = Arc::clone(&parks);
        let runtime = watch_wakes_then(&mut builder, move || notified.parked(), || {})
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        runtime.block_on(async {
            let _waking = trace.waking();
            trace.watched(plant(parks)).await;
        });
        drop(runtime);
        trace
            .finish()
            .unwrap()
            .wakes
            .iter()
            .filter(|wake| wake.source.unparks())
            .map(|wake| {
                let by = wake.by.expect("every unpark says what woke it");
                (by, wake.site.clone())
            })
            .collect()
    }

    /// `woken` names `by`, and nothing else but the runtime's own returns, such as the park a
    /// timer's or a socket's registration ends, and no wake names a site.
    fn names(woken: &[(WokenBy, Option<WakeSite>)], by: WokenBy) {
        names_site(woken, by, None);
    }

    /// `woken` names `by` from `site`, and nothing else but the runtime's own returns, which name
    /// none.
    fn names_site(woken: &[(WokenBy, Option<WakeSite>)], by: WokenBy, site: Option<WakeSite>) {
        let planted = (by, site);
        assert!(
            woken.contains(&planted)
                && woken
                    .iter()
                    .all(|woken| *woken == planted || *woken == (WokenBy::Unseen, None)),
            "{woken:?} doesn't name {planted:?} alone"
        );
    }

    /// the site of the line after the one calling this, in this file.
    fn next_line(this: u32) -> Option<WakeSite> {
        Some(WakeSite {
            file: file!().into(),
            line: NonZeroU32::new(this + 1).unwrap(),
        })
    }

    /// a socket pair whose reading end is the runtime's, and the thread that writes a byte into
    /// the other once the runtime thread has parked past `seen`.
    fn written_after(
        parks: Arc<Parks>,
        seen: u64,
    ) -> (tokio::net::UnixStream, std::thread::JoinHandle<()>) {
        let (mut writing, reading) = std::os::unix::net::UnixStream::pair().unwrap();
        reading.set_nonblocking(true).unwrap();
        let writer = std::thread::spawn(move || {
            parks.wait_past(seen);
            std::io::Write::write_all(&mut writing, b"x").unwrap();
        });
        (tokio::net::UnixStream::from_std(reading).unwrap(), writer)
    }

    // a thread that names itself is named by where it did, and one that doesn't by nothing.
    #[test]
    fn a_wake_from_a_named_thread_is_named_thread_from_its_site() {
        let named = Arc::new(std::sync::OnceLock::new());
        let woken = woken_by({
            let named = Arc::clone(&named);
            |parks| async move {
                let seen = parks.count();
                let (sent, sending) = tokio::sync::oneshot::channel();
                let sender = std::thread::spawn(move || {
                    named.set(next_line(line!())).unwrap();
                    let _site = shikumi_parallel::thread_site();
                    parks.wait_past(seen);
                    sent.send(()).unwrap();
                });
                sending.await.unwrap();
                sender.join().unwrap();
            }
        });
        names_site(&woken, WokenBy::Thread, named.get().unwrap().clone());
    }

    #[test]
    fn a_wake_from_another_thread_is_named_thread() {
        let woken = woken_by(|parks| async move {
            let seen = parks.count();
            let (sent, sending) = tokio::sync::oneshot::channel();
            let sender = std::thread::spawn(move || {
                parks.wait_past(seen);
                sent.send(()).unwrap();
            });
            sending.await.unwrap();
            sender.join().unwrap();
        });
        names(&woken, WokenBy::Thread);
    }

    // the job's wake fires on its thread after it has returned, and names the line that
    // started it.
    #[test]
    fn a_blocking_job_finishing_is_named_blocking_from_its_site() {
        let started = Arc::new(std::sync::OnceLock::new());
        let woken = woken_by({
            let started = Arc::clone(&started);
            |parks| async move {
                let seen = parks.count();
                started.set(next_line(line!())).unwrap();
                shikumi_parallel::blocking(move || parks.wait_past(seen)).await;
            }
        });
        names_site(&woken, WokenBy::Blocking, started.get().unwrap().clone());
    }

    #[test]
    fn a_pool_hand_off_finishing_is_named_pool_from_its_site() {
        let started = Arc::new(std::sync::OnceLock::new());
        let woken = woken_by({
            let started = Arc::clone(&started);
            |parks| async move {
                let seen = parks.count();
                started.set(next_line(line!())).unwrap();
                shikumi_parallel::run(move || parks.wait_past(seen)).await;
            }
        });
        names_site(&woken, WokenBy::Pool, started.get().unwrap().clone());
    }

    // the byte comes from another thread, but it's the driver that sees it arrive and wakes the
    // reader, on the runtime thread.
    #[test]
    fn a_socket_turning_readable_is_named_driver() {
        let woken = woken_by(|parks| async move {
            let seen = parks.count();
            let (mut reading, writer) = written_after(parks, seen);
            reading.read_exact(&mut [0]).await.unwrap();
            writer.join().unwrap();
        });
        names(&woken, WokenBy::Driver);
    }

    // with the clock paused, the runtime moves it to the timer's deadline only as it parks with
    // nothing else to do, and its driver fires the timer there.
    #[test]
    fn a_timer_firing_is_named_driver() {
        let woken = woken_by(|_| async {
            tokio::time::pause();
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        });
        names(&woken, WokenBy::Driver);
    }

    // a task spawned without a watch is woken from another thread through the runtime's queue for
    // such wakes, which the unpark sees still holding it.
    #[test]
    fn an_unwatched_task_woken_from_another_thread_is_named_unwatched() {
        let woken = woken_by(|parks| async move {
            let seen = parks.count();
            let (sent, sending) = tokio::sync::oneshot::channel();
            let unwatched = tokio::spawn(async move { sending.await.unwrap() });
            let sender = std::thread::spawn(move || {
                parks.wait_past(seen);
                sent.send(()).unwrap();
            });
            unwatched.await.unwrap();
            sender.join().unwrap();
        });
        names(&woken, WokenBy::Unwatched);
    }

    // an unwatched task's socket turns readable on the runtime thread, where nothing watched sees
    // it and no other thread queued it.
    #[test]
    fn an_unwatched_task_woken_by_the_driver_is_named_unseen() {
        let woken = woken_by(|parks| async move {
            let seen = parks.count();
            let (mut reading, writer) = written_after(parks, seen);
            tokio::spawn(async move { reading.read_exact(&mut [0]).await.unwrap() })
                .await
                .unwrap();
            writer.join().unwrap();
        });
        assert!(
            !woken.is_empty() && woken.iter().all(|woken| *woken == (WokenBy::Unseen, None)),
            "{woken:?}"
        );
    }

    /// the unpark lines `trace` holds once finished, each with what it says woke it.
    fn unparks(trace: &Trace) -> Vec<(WakeSource, Option<WokenBy>)> {
        trace
            .finish()
            .unwrap()
            .wakes
            .iter()
            .filter(|wake| wake.source.unparks())
            .map(|wake| (wake.source, wake.by))
            .collect()
    }

    // a watched wake fired while the runtime thread runs ends no park, so the park after it
    // isn't put down to it.
    #[test]
    fn a_wake_before_a_park_isn_t_what_ended_it() {
        let trace = Arc::new(Trace::start());
        let _waking = trace.waking();
        let mut watched = trace.watched(std::future::pending::<()>());
        assert!(
            Pin::new(&mut watched)
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        let (_, fired) = watched.waker.clone().unwrap();
        std::thread::spawn(move || fired.wake()).join().unwrap();
        parking();
        unparked();
        assert_eq!(
            unparks(&trace),
            [(WakeSource::Ready, Some(WokenBy::Unseen))]
        );
    }

    /// holds the thread for `held`, as a task working without yielding does.
    fn spin(held: std::time::Duration) {
        let until = crate::monotonic_ns() + held.as_nanos() as u64;
        while crate::monotonic_ns() < until {
            std::hint::spin_loop();
        }
    }

    /// the waits of `kind` a finished trace holds, each with its site's line and its length.
    fn waits_of(trace: &Trace, kind: crate::WaitKind) -> Vec<(Option<u32>, u64)> {
        trace
            .finish()
            .unwrap()
            .waits
            .iter()
            .filter(|wait| wait.kind() == kind)
            .map(|wait| {
                (
                    wait.site().map(|site| site.line.get()),
                    wait.ended_ns() - wait.began_ns(),
                )
            })
            .collect()
    }

    // a poll that holds the runtime's thread 2 ms is a busy wait naming where its task was
    // watched, and no poll at or under the bound is one. the next poll here is held a fifth of
    // the bound. if the machine slows it past the bound it writes a line as long as it held,
    // which is what the bound means, so the check is that rule rather than a count.
    #[test]
    fn a_poll_past_the_busy_bound_is_a_busy_wait_and_one_under_it_is_not() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let watched_at = line!() + 1;
        runtime.block_on(trace.watched(async {
            spin(std::time::Duration::from_millis(2));
            tokio::task::yield_now().await;
            spin(BUSY / 5);
        }));
        let busy = waits_of(&trace, crate::WaitKind::Busy);
        assert!(
            busy.iter()
                .any(|(line, held)| *line == Some(watched_at) && *held >= 2_000_000),
            "the 2 ms poll wrote no busy wait as long as it held: {busy:?}"
        );
        assert!(
            busy.iter()
                .all(|(line, held)| *line == Some(watched_at) && *held > BUSY.as_nanos() as u64),
            "a busy wait names another task, or isn't past the bound: {busy:?}"
        );
    }

    // a watched poll that holds its worker 2 ms while its readings say it ran on its CPU for
    // 10 µs of that gives its own work no more than those 10 µs of a stretch it covers. the rest
    // was off its CPU, whatever the wall says.
    #[test]
    fn a_long_poll_mostly_off_its_cpu_gives_its_own_work_no_more_than_it_ran() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let plant = readings::planted::Plant::new();
        runtime.block_on(trace.watched(async {
            readings::planted::ran(std::time::Duration::from_micros(10));
            spin(std::time::Duration::from_millis(2));
        }));
        drop(plant);
        let waits = trace.finish().unwrap().waits;
        let busy: Vec<&crate::WaitLine> = waits
            .iter()
            .filter(|wait| wait.kind() == crate::WaitKind::Busy)
            .collect();
        let [line] = busy[..] else {
            panic!("the poll held its worker past the bound once: {busy:?}");
        };
        let parts = crate::timeline::Covering::new(&[], &waits).parts(
            0,
            (None, line.task()),
            line.began_ns(),
            line.ended_ns(),
        );
        let own: u64 = parts
            .iter()
            .filter(|(cause, _)| {
                matches!(
                    cause,
                    crate::Cause::Wait {
                        kind: crate::WaitKind::Busy,
                        ..
                    }
                )
            })
            .map(|(_, ns)| ns)
            .sum();
        assert!(
            own <= 10_000,
            "the poll's own work took {own} ns of its stretch, past the 10 µs it ran: {parts:?}"
        );
    }

    // a job awaited by a watched future inside another is one job wait, though its result's wake
    // goes through both futures' wakers, and it's the inner future's task's.
    #[test]
    fn a_job_awaited_inside_nested_watched_futures_is_one_wait() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let inner = trace.watched(async {
            shikumi_parallel::blocking(|| spin(std::time::Duration::from_millis(2))).await;
        });
        runtime.block_on(trace.watched(inner));
        let jobs: Vec<crate::WaitLine> = trace
            .finish()
            .unwrap()
            .waits
            .into_iter()
            .filter(|wait| wait.kind() == crate::WaitKind::Job)
            .collect();
        let [job] = &jobs[..] else {
            panic!("the job isn't one wait: {jobs:?}");
        };
        // the inner future is watched first, so it's the trace's first task.
        assert_eq!(job.task(), Some(1), "the job isn't the inner future's");
    }

    // a watched future inside another, working 2 ms on its CPU, is the one whose own work a busy
    // line shows, and the future around it, whose own work in that poll is none, shows none,
    // however long the thread was off its CPU between them. the outer one's own 2 ms in a later
    // poll is its own. the planted readings count only the work, so the machine's load can't move
    // it.
    #[test]
    fn a_long_poll_names_the_watched_future_whose_own_work_held_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let (outer_at, inner_at) = (line!() + 1, line!() + 2);
        let outer = trace.watched({
            let inner = trace.watched(async {
                readings::planted::ran(std::time::Duration::from_millis(2));
            });
            async move {
                inner.await;
                tokio::task::yield_now().await;
                readings::planted::ran(std::time::Duration::from_millis(2));
            }
        });
        let plant = readings::planted::Plant::new();
        runtime.block_on(outer);
        drop(plant);
        let mut worked: Vec<(Option<u32>, u64)> = trace
            .finish()
            .unwrap()
            .waits
            .iter()
            .filter(|wait| wait.kind() == crate::WaitKind::Busy)
            .filter_map(|wait| {
                let least_ns = wait.on_cpu()?.least_ns();
                (least_ns > BUSY.as_nanos() as u64)
                    .then(|| (wait.site().map(|site| site.line.get()), least_ns))
            })
            .collect();
        worked.sort_unstable();
        assert_eq!(
            worked.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
            [Some(outer_at), Some(inner_at)],
            "{worked:?}"
        );
    }

    // a sleep on the runtime and a pause inside a job the task awaits are sleep waits, each
    // naming its own call and as long as it slept. a sleep dropped before it ended, and one made
    // outside any watched poll, are none.
    #[test]
    fn a_traced_sleep_on_the_runtime_and_in_a_job_are_sleep_waits_naming_their_calls() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let held = std::time::Duration::from_millis(5);
        let (slept_at, paused_at) = (line!() + 4, line!() + 6);
        runtime.block_on(async {
            trace
                .watched(async move {
                    shikumi_parallel::sleep(held).await;
                    shikumi_parallel::blocking(move || {
                        shikumi_parallel::pause(held);
                    })
                    .await;
                    tokio::select! {
                        biased;
                        () = std::future::ready(()) => {}
                        () = shikumi_parallel::sleep(held) => {}
                    }
                })
                .await;
            shikumi_parallel::sleep(held).await;
        });
        let mut slept = waits_of(&trace, crate::WaitKind::Sleep);
        slept.sort_unstable();
        assert_eq!(
            slept.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
            [Some(slept_at), Some(paused_at)],
            "{slept:?}"
        );
        assert!(
            slept.iter().all(|(_, ns)| *ns >= 5_000_000),
            "a sleep wait is shorter than its sleep: {slept:?}"
        );
    }

    // two jobs on a pool of one thread, each awaited by a step of its own task, end one right
    // after the other. each step's job wait names its own job's call and times, the second taken
    // up only once the first ended. it holds the reliance on Tokio firing a job's result's wake
    // on the job's thread before that thread takes its next job up (tokio 1.54.1,
    // runtime/task/harness.rs, `Harness::complete`). a wake fired later would read the next
    // job's times, or none.
    #[test]
    fn two_jobs_back_to_back_on_one_thread_are_each_their_own_step_s_wait() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let held = std::time::Duration::from_millis(10);
        let (first_at, second_at) = (line!() + 3, line!() + 7);
        runtime.block_on(async {
            let first = tokio::spawn(trace.watched(async move {
                shikumi_parallel::blocking(move || spin(held)).await;
            }));
            tokio::task::yield_now().await;
            let second = tokio::spawn(trace.watched(async move {
                shikumi_parallel::blocking(move || spin(held)).await;
            }));
            first.await.unwrap();
            second.await.unwrap();
        });
        let waits = trace.finish().unwrap().waits;
        let job = |line: u32| {
            let jobs: Vec<&crate::WaitLine> = waits
                .iter()
                .filter(|wait| {
                    wait.kind() == crate::WaitKind::Job
                        && wait.site().is_some_and(|site| site.line.get() == line)
                })
                .collect();
            let [job] = jobs[..] else {
                panic!("the job from line {line} isn't one wait: {waits:?}");
            };
            job.clone()
        };
        let (first, second) = (job(first_at), job(second_at));
        for job in [&first, &second] {
            assert!(
                job.ended_ns() - job.began_ns() >= 10_000_000,
                "a job's run is shorter than its work: {job:?}"
            );
        }
        assert!(
            first.ended_ns() <= second.began_ns(),
            "the second job was taken up before the first ended: {first:?} {second:?}"
        );
    }

    // a step waits on its own task's job while another task sleeps beside it the whole time, as
    // the reserve's watch does. each line carries the task it was made for, the step's span its
    // task, and the step's late stretch comes back as its own job's, never the other's sleep.
    #[test]
    fn a_late_step_takes_its_own_task_s_job_and_not_another_task_s_sleep() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let held = std::time::Duration::from_millis(20);
        let job_at = line!() + 10;
        runtime.block_on(async {
            let sleeping = tokio::spawn(trace.watched(async move {
                for _ in 0..8 {
                    shikumi_parallel::sleep(held / 4).await;
                }
            }));
            let waiting = tokio::spawn({
                let trace = Arc::clone(&trace);
                trace.clone().watched(async move {
                    shikumi_parallel::blocking(move || spin(held)).await;
                    trace.time(crate::Step::State, &[crate::Release::Start], || ());
                })
            });
            waiting.await.unwrap();
            sleeping.await.unwrap();
        });
        let finished = trace.finish().unwrap();
        let tasks: std::collections::BTreeSet<Option<u64>> =
            finished.waits.iter().map(crate::WaitLine::task).collect();
        assert!(
            tasks.len() == 2 && !tasks.contains(&None),
            "the two tasks' waits don't each name their own task: {:?}",
            finished.waits
        );
        let placed = crate::place(&finished.spans, &finished.waits, &finished.wakes);
        let [step] = &placed[..] else {
            panic!("the step isn't the one late: {placed:?}");
        };
        assert!(
            step.parts.iter().all(|(cause, _)| !matches!(
                cause,
                crate::Cause::Wait {
                    kind: crate::WaitKind::Sleep,
                    ..
                }
            )),
            "another task's sleep was put on the step: {:?}",
            step.parts
        );
        let own = step.parts.iter().find(|(cause, _)| {
            matches!(cause, crate::Cause::Wait {
                kind: crate::WaitKind::Job,
                site: Some(site),
                ..
            } if site.line.get() == job_at)
        });
        assert!(
            own.is_some_and(|(_, ns)| *ns >= 15_000_000),
            "the step's own job isn't its part: {:?}",
            step.parts
        );
    }

    // a guard let go on another thread stops the hooks of the thread that made it, rather than
    // leaving them recording into the trace for the rest of the runtime's life.
    #[test]
    fn a_waking_dropped_on_another_thread_stops_its_own_thread_s_hooks() {
        let trace = Arc::new(Trace::start());
        let waking = trace.waking();
        std::thread::spawn(move || drop(waking)).join().unwrap();
        parking();
        unparked();
        assert_eq!(unparks(&trace), []);
    }

    // no poll may hold its worker, so one that holds it past the late bound comes out of the
    // trace named by where its task was spawned, whatever spawned it. the task here isn't watched.
    // it runs six times the bound on its own CPU, however long the machine keeps it waiting for
    // one, so what's left once its wait for a CPU is taken off is still past the bound.
    #[test]
    fn a_poll_that_holds_its_worker_past_the_late_bound_is_named() {
        let held = std::time::Duration::from_millis(30);
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let runtime = shikumi_parallel::runtime(workers, watch_wakes).unwrap();
        let trace = Arc::new(Trace::start());
        let watching = Arc::clone(&trace);
        let line = runtime
            .block_on(runtime.spawn(async move {
                let _waking = watching.waking();
                let task = async move { crate::on_cpu_for(held) };
                let (holding, line) = (tokio::spawn(task), line!());
                holding.await.unwrap();
                line
            }))
            .unwrap();
        drop(runtime);
        let waits = trace.finish().unwrap().waits;
        let named: Vec<u64> = waits
            .iter()
            .filter(|wait| wait.kind().as_str() == "held")
            .filter(|wait| {
                wait.site()
                    .is_some_and(|site| site.file == file!() && site.line.get() == line)
            })
            .map(|wait| wait.ended_ns() - wait.began_ns())
            .collect();
        assert!(
            matches!(named[..], [ns] if ns >= held.as_nanos() as u64),
            "a poll held its worker {held:?} and the trace named it {named:?}: {waits:?}"
        );
    }

    // a task's last poll that holds its worker past the late bound and then drops the task's own
    // guard is named all the same. the guard's drop takes its trace from the slot, but the poll
    // under way still records into it. it runs its time on its own CPU, as the test above does.
    #[test]
    fn a_poll_that_holds_its_worker_and_drops_its_own_guard_is_named() {
        let held = std::time::Duration::from_millis(30);
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let runtime = shikumi_parallel::runtime(workers, watch_wakes).unwrap();
        let trace = Arc::new(Trace::start());
        let watching = Arc::clone(&trace);
        let task = async move {
            let waking = watching.waking();
            crate::on_cpu_for(held);
            drop(waking);
        };
        let (holding, line) = (runtime.spawn(task), line!());
        runtime.block_on(holding).unwrap();
        drop(runtime);
        let waits = trace.finish().unwrap().waits;
        let named: Vec<u64> = waits
            .iter()
            .filter(|wait| wait.kind().as_str() == "held")
            .filter(|wait| {
                wait.site()
                    .is_some_and(|site| site.file == file!() && site.line.get() == line)
            })
            .map(|wait| wait.ended_ns() - wait.began_ns())
            .collect();
        assert!(
            matches!(named[..], [ns] if ns >= held.as_nanos() as u64),
            "a poll held its worker {held:?} and dropped its guard, and the trace named it \
             {named:?}: {waits:?}"
        );
    }

    /// the held lines of `finished`, each with the line its task was spawned at.
    fn held_lines(finished: &crate::Finished) -> Vec<(Option<u32>, crate::WaitLine)> {
        finished
            .waits
            .iter()
            .filter(|wait| wait.kind() == crate::WaitKind::Held)
            .map(|wait| (wait.site().map(|site| site.line.get()), wait.clone()))
            .collect()
    }

    /// a runtime as a build's is, a trace, and the trace's guard on it, made in a poll of its own.
    fn traced_runtime() -> (tokio::runtime::Runtime, Arc<Trace>, Waking) {
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let runtime = shikumi_parallel::runtime(workers, watch_wakes).unwrap();
        let trace = Arc::new(Trace::start());
        let watching = Arc::clone(&trace);
        let waking = runtime
            .block_on(runtime.spawn(async move { watching.waking() }))
            .unwrap();
        (runtime, trace, waking)
    }

    /// what `end` gives, run by the waiter of a task whose last poll held its worker 30 ms, while
    /// that poll's end hook is kept from running until `end` has returned. it comes with the trace,
    /// every hook run, and the line the task was spawned at.
    fn before_the_hook<T>(end: impl FnOnce(&Arc<Trace>, Waking) -> T) -> (T, Arc<Trace>, u32) {
        let (runtime, trace, waking) = traced_runtime();
        let (let_go, wait) = std::sync::mpsc::channel::<()>();
        let task = async move {
            crate::on_cpu_for(std::time::Duration::from_millis(30));
            poll::stopping::once_at(poll::Point::Ended, move || wait.recv().unwrap());
        };
        let (holding, line) = (runtime.spawn(task), line!());
        runtime.block_on(holding).unwrap();
        let ended = end(&trace, waking);
        let_go.send(()).unwrap();
        drop(runtime);
        (ended, trace, line)
    }

    // the runtime runs a poll's end hook after the task's waiter is woken. a waiter that drops the
    // guard first loses no line: the hook still names the poll, with its own thread's counts. only
    // a trace's end writes an unfinished wait, so the hook's line has none.
    #[test]
    fn a_held_poll_whose_waiter_drops_the_guard_before_its_hook_is_named() {
        let ((), trace, line) = before_the_hook(|_, waking| drop(waking));
        let held = held_lines(&trace.finish().unwrap());
        assert!(
            matches!(&held[..], [(Some(at), wait)] if *at == line
                && wait.ended_ns() - wait.began_ns() >= 30_000_000
                && wait.counts().is_some() == thread_usage().is_some()
                && wait.unfinished_wait_ns().is_none()),
            "{held:?}"
        );
    }

    // a build writes its trace while its guard lives. a held poll whose hook hasn't run by then is
    // in what's written, once, and the hook that runs afterwards adds nothing anywhere.
    #[test]
    fn a_held_poll_whose_trace_is_taken_before_its_hook_is_named_in_it_once() {
        let (finished, trace, line) = before_the_hook(|trace, waking| {
            let finished = trace.finish().unwrap();
            drop(waking);
            finished
        });
        let held = held_lines(&finished);
        assert!(
            matches!(&held[..], [(Some(at), _)] if *at == line),
            "{held:?}"
        );
        assert_eq!(trace.finish().unwrap().waits, []);
    }

    /// the held lines of a trace finished by a job that a poll starts once it has worked for
    /// `held`, and waits for without giving its worker up, and the line the poll's task was spawned
    /// at.
    fn taken_by_a_job_of(held: std::time::Duration) -> (Vec<(Option<u32>, crate::WaitLine)>, u32) {
        let (runtime, trace, waking) = traced_runtime();
        let task = async move {
            crate::on_cpu_for(held);
            let (taken, take) = std::sync::mpsc::channel();
            let job = shikumi_parallel::start_blocking(move || {
                taken.send(trace.finish().unwrap()).unwrap();
            });
            let finished = take.recv().unwrap();
            drop(job);
            finished
        };
        let (taking, line) = (runtime.spawn(task), line!());
        let finished = runtime.block_on(taking).unwrap();
        drop(waking);
        (held_lines(&finished), line)
    }

    // the poll that starts the job that takes the trace can still be under way when the job runs. a
    // spawned task's poll passes the runtime's hooks, so its hold is in what the job takes.
    #[test]
    fn a_held_poll_that_starts_the_job_that_takes_the_trace_is_named_in_it() {
        let (held, line) = taken_by_a_job_of(std::time::Duration::from_millis(30));
        assert!(
            matches!(&held[..], [(Some(at), wait)] if *at == line
                && wait.ended_ns() - wait.began_ns() >= 30_000_000),
            "{held:?}"
        );
    }

    // a poll that never ends until the trace is taken keeps nothing waiting for it. the finish
    // gives it the late bound to end in, then names it, held up to there. were the finish to wait
    // for the poll, neither would ever end, and the suite's deadline would fail this.
    #[test]
    fn a_poll_that_outlasts_the_trace_s_end_is_named_up_to_it() {
        let (held, line) = taken_by_a_job_of(std::time::Duration::ZERO);
        assert!(
            matches!(&held[..], [(Some(at), wait)] if *at == line
                && wait.ended_ns() - wait.began_ns() > crate::SCHEDULING_BOUND_NS),
            "{held:?}"
        );
    }

    // on a worker of the runtime, a finish waits for no poll, since it would hold that worker. one
    // past the bound already, its own here, is named.
    #[test]
    fn a_trace_finished_inside_a_held_poll_names_it() {
        let (runtime, trace, waking) = traced_runtime();
        let task = async move {
            crate::on_cpu_for(std::time::Duration::from_millis(30));
            trace.finish().unwrap()
        };
        let (finishing, line) = (runtime.spawn(task), line!());
        let held = held_lines(&runtime.block_on(finishing).unwrap());
        drop(waking);
        assert!(
            matches!(&held[..], [(Some(at), _)] if *at == line),
            "{held:?}"
        );
    }

    // the poll that starts the trace began before it. its hold counts from the trace's start.
    #[test]
    fn a_held_poll_that_starts_the_trace_is_named_from_the_trace_s_start() {
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let runtime = shikumi_parallel::runtime(workers, watch_wakes).unwrap();
        let task = async {
            crate::on_cpu_for(std::time::Duration::from_millis(2));
            let trace = Arc::new(Trace::start());
            let waking = trace.waking();
            crate::on_cpu_for(std::time::Duration::from_millis(30));
            (trace, waking)
        };
        let (starting, line) = (runtime.spawn(task), line!());
        let (trace, waking) = runtime.block_on(starting).unwrap();
        drop(waking);
        drop(runtime);
        let held = held_lines(&trace.finish().unwrap());
        assert!(
            matches!(&held[..], [(Some(at), wait)] if *at == line && wait.began_ns() == 0),
            "{held:?}"
        );
    }

    /// a thread whose polls begin and end as a worker's of `slot` do, each step when it's told.
    struct Stepped {
        steps: std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>,
        done: std::sync::mpsc::Receiver<()>,
        thread: std::thread::JoinHandle<()>,
    }

    impl Stepped {
        fn on(slot: Arc<Slot>) -> Self {
            let (steps, told) = std::sync::mpsc::channel::<Box<dyn FnOnce() + Send>>();
            let (ended, done) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                WAKING.with(|waking| *waking.slot.borrow_mut() = Some(slot));
                for step in told {
                    step();
                    ended.send(()).unwrap();
                }
            });
            Self {
                steps,
                done,
                thread,
            }
        }

        fn start(&self, step: impl FnOnce() + Send + 'static) {
            self.steps.send(Box::new(step)).unwrap();
        }

        fn run(&self, step: impl FnOnce() + Send + 'static) {
            self.start(step);
            self.done.recv().unwrap();
        }

        /// the number and guard of the poll under way.
        fn under_way(&self) -> Option<(u64, u64)> {
            let (tell, told) = std::sync::mpsc::channel();
            self.run(move || {
                let poll = WAKING.with(|waking| waking.polled.get().and_then(|cell| cell.poll()));
                tell.send(poll.map(|poll| (poll.number, poll.guard)))
                    .unwrap();
            });
            told.recv().unwrap()
        }

        fn end(self) {
            drop(self.steps);
            self.thread.join().unwrap();
        }
    }

    // a poll that has read the live guard and shows only after the trace's end has read the cells
    // is one neither saw. it looks at the guard again once it shows, finds it stopped, and isn't
    // the trace's, so no poll of the trace's is missing from what was taken.
    #[test]
    fn a_poll_the_trace_s_end_misses_finds_the_guard_stopped() {
        let trace = Arc::new(Trace::start());
        let waking = trace.waking();
        let worker = Stepped::on(Arc::clone(&waking.slot));
        let (reached, at_the_guard) = std::sync::mpsc::channel();
        let (let_go, wait) = std::sync::mpsc::channel::<()>();
        let site = Location::caller();
        worker.start(move || {
            poll::stopping::once_at(poll::Point::GuardRead, move || {
                reached.send(()).unwrap();
                wait.recv().unwrap();
            });
            polling_task(site);
        });
        at_the_guard.recv().unwrap();
        let finished = std::thread::spawn({
            let trace = Arc::clone(&trace);
            move || trace.finish().unwrap()
        })
        .join()
        .unwrap();
        let_go.send(()).unwrap();
        worker.done.recv().unwrap();
        assert_eq!(held_lines(&finished), []);
        assert_eq!(
            worker.under_way(),
            Some((1, 0)),
            "the poll is still the trace's"
        );
        worker.end();
    }

    // the trace's end reads a cell and then takes its poll by its number. when that poll has ended
    // and another begun between the two, the end records neither: the first was its own hook's to
    // record, and the second isn't the trace's. so no line mixes two polls.
    #[test]
    fn the_trace_s_end_takes_no_poll_that_changed_since_it_read_it() {
        let trace = Arc::new(Trace::start());
        let waking = trace.waking();
        let worker = Stepped::on(Arc::clone(&waking.slot));
        let site = Location::caller();
        worker.run(move || polling_task(site));
        let (reached, at_the_cell) = std::sync::mpsc::channel();
        let (let_go, wait) = std::sync::mpsc::channel::<()>();
        let finishing = std::thread::spawn({
            let trace = Arc::clone(&trace);
            move || {
                poll::stopping::once_at(poll::Point::CellRead, move || {
                    reached.send(()).unwrap();
                    wait.recv().unwrap();
                });
                trace.finish().unwrap()
            }
        });
        at_the_cell.recv().unwrap();
        // the poll ends as one a hook found nothing to say of, and the next one begins.
        worker.run(move || {
            WAKING.with(|waking| waking.polled.get().unwrap().end());
            polling_task(site);
        });
        let_go.send(()).unwrap();
        assert_eq!(held_lines(&finishing.join().unwrap()), []);
        assert_eq!(
            worker.under_way(),
            Some((2, 0)),
            "the end took the next poll"
        );
        worker.end();
    }

    /// the finished trace of a watched task whose `state` step's poll blocks on a lock another
    /// thread holds for 30 ms: a poll that holds its worker, off its CPU, under a step.
    fn blocked_on_a_lock() -> crate::Finished {
        let workers = std::num::NonZeroUsize::new(2).unwrap();
        let runtime = shikumi_parallel::runtime(workers, watch_wakes).unwrap();
        let trace = Arc::new(Trace::start());
        let lock = Arc::new(Mutex::new(()));
        let (taken, took) = std::sync::mpsc::channel();
        // the holder counts its 30 ms from when the poll is about to ask for the lock, so the poll
        // blocks for all of them however late its worker takes the task up.
        let (asking, asked) = std::sync::mpsc::channel();
        let holder = {
            let lock = Arc::clone(&lock);
            std::thread::spawn(move || {
                let _held = lock.lock().unwrap();
                taken.send(()).unwrap();
                asked.recv().unwrap();
                spin(std::time::Duration::from_millis(30));
            })
        };
        took.recv().unwrap();
        let watching = Arc::clone(&trace);
        runtime
            .block_on(runtime.spawn(async move {
                // the guard lives in this task, so the hooks still record once the blocked task's
                // poll ends.
                let _waking = watching.waking();
                let stepping = Arc::clone(&watching);
                let blocked = tokio::spawn(watching.watched(async move {
                    stepping
                        .time_step(
                            &mut crate::Chain::start(),
                            crate::Step::State,
                            None,
                            async {
                                asking.send(()).unwrap();
                                drop(lock.lock().unwrap());
                            },
                        )
                        .await;
                }));
                blocked.await.unwrap();
            }))
            .unwrap();
        holder.join().unwrap();
        drop(runtime);
        Arc::into_inner(trace).unwrap().finish().unwrap()
    }

    // a poll that holds its worker blocked on a lock names the worker it held and the watched
    // task it held under, so a reader can put that worker's switches and samples, and the task's
    // steps, on it.
    #[test]
    fn a_held_poll_names_its_worker_and_its_task() {
        let finished = blocked_on_a_lock();
        let mut bytes = Vec::new();
        finished.write(&mut bytes).unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let held: Vec<&str> = text
            .lines()
            .filter(|line| line.contains("\"on\":\"held\""))
            .collect();
        assert!(
            held.len() == 1
                && held[0].contains("\"thread\":")
                && !held[0].contains("\"task\":null"),
            "the held poll's line names no worker or task: {held:?}"
        );
    }

    // a poll that holds its worker 10 ms while its readings say it ran on its CPU for 2 ms of it
    // is a held line saying it ran no more than those 2 ms. the planted readings count only the
    // work, so the machine's load can't move it.
    #[test]
    fn a_held_poll_says_how_long_it_ran_on_its_cpu() {
        let workers = std::num::NonZeroUsize::new(1).unwrap();
        let runtime = shikumi_parallel::runtime(workers, watch_wakes).unwrap();
        let trace = Arc::new(Trace::start());
        let watching = Arc::clone(&trace);
        runtime
            .block_on(runtime.spawn(async move {
                let _waking = watching.waking();
                tokio::spawn(async {
                    // planted inside the task, on the worker that polls it, and dropped only
                    // after the poll that holds its worker has ended and been read.
                    let plant = readings::planted::Plant::new();
                    tokio::task::yield_now().await;
                    readings::planted::ran(std::time::Duration::from_millis(2));
                    spin(std::time::Duration::from_millis(8));
                    tokio::task::yield_now().await;
                    drop(plant);
                })
                .await
                .unwrap();
            }))
            .unwrap();
        drop(runtime);
        let waits = Arc::into_inner(trace).unwrap().finish().unwrap().waits;
        let held: Vec<&crate::WaitLine> = waits
            .iter()
            .filter(|wait| wait.kind() == crate::WaitKind::Held)
            .collect();
        let [line] = held[..] else {
            panic!("the poll held its worker past the bound once: {held:?}");
        };
        let on_cpu = line
            .on_cpu()
            .unwrap_or_else(|| panic!("the held line says nothing of its CPU: {line:?}"));
        assert_eq!(on_cpu.most_ns(), 2_000_000, "{line:?}");
    }

    // a held stretch whose line bounds both its wait for a CPU and its time on one says the rest
    // of its hold was asleep, and that what it slept on isn't recorded.
    #[test]
    fn a_held_stretch_says_how_long_it_slept() {
        let held = crate::WaitLine::new(
            crate::WaitKind::Held,
            None,
            None,
            (40_000_000, 40_000_000, 50_000_000),
        )
        .unwrap()
        .with_thread(Some(7))
        .with_cpu_wait(crate::CpuWait::new(1_000_000, 2_000_000))
        .unwrap()
        .with_on_cpu(crate::OnCpu::new(3_000_000, 4_000_000))
        .unwrap();
        let stretches = crate::held_stretches(&[], &[], &[held]);
        let [stretch] = &stretches[..] else {
            panic!("the held line is one stretch: {stretches:?}");
        };
        assert!(
            stretch.to_string().contains(
                ", 3.000 to 4.000 ms on its CPU, and 4.000 to 6.000 ms asleep, on what \
                           isn't recorded"
            ),
            "{stretch}"
        );
    }

    // a held poll is set on the span of its task it held under, as a stretch on its worker. here
    // that's the `state` step whose poll blocked, off its CPU, so surely past the bound.
    #[test]
    fn a_held_poll_is_set_on_the_step_it_held_under() {
        let finished = blocked_on_a_lock();
        let stretches = crate::held_stretches(&finished.spans, &finished.wakes, &finished.waits);
        assert!(
            matches!(&stretches[..], [stretch] if matches!(stretch.under, Some((_, crate::Step::State, _)))
                && stretch.ended_ns - stretch.began_ns >= 25_000_000
                && stretch.holding == crate::Holding::Past),
            "{stretches:?}"
        );
    }

    // a held poll between its task's spans is still a stretch on its worker, named by where its
    // task was spawned, with no step. the hold happened, and its worker's records say what over.
    #[test]
    fn a_held_poll_between_its_task_s_spans_is_a_stretch_with_no_step() {
        let counts = crate::Counts {
            since: crate::CountedSince::Woke,
            usage: crate::Usage {
                minor_faults: 3,
                major_faults: 1,
                voluntary_switches: 2,
                involuntary_switches: 5,
            },
        };
        let site = WakeSite {
            file: "crates/engine/src/schedule.rs".into(),
            line: std::num::NonZeroU32::new(42).unwrap(),
        };
        let held = crate::WaitLine::new(
            crate::WaitKind::Held,
            Some(site.clone()),
            None,
            (40_000_000, 40_000_000, 50_000_000),
        )
        .unwrap()
        .with_task(Some(1))
        .with_thread(Some(7))
        .with_counts(Some(counts));
        let before = crate::Span::new(
            crate::Step::State,
            None,
            0,
            30_000_000,
            vec![crate::Release::Start],
        )
        .unwrap()
        .with_task(Some(1));
        let cpu_wait = crate::CpuWait::new(1_000_000, 2_500_000);
        let held = held.with_cpu_wait(cpu_wait).unwrap();
        let stretches = crate::held_stretches(&[before], &[], &[held]);
        assert_eq!(
            stretches,
            [crate::HeldStretch {
                worker: 7,
                began_ns: 40_000_000,
                ended_ns: 50_000_000,
                site: Some(site),
                under: None,
                counts: Some(counts),
                cpu_wait,
                on_cpu: None,
                holding: crate::Holding::Past,
            }]
        );
        assert_eq!(
            stretches[0].to_string(),
            "a poll of the task spawned at crates/engine/src/schedule.rs:42, between its task's \
             steps, 1.000 to 2.500 ms of its hold waiting for a CPU, since its worker woke its \
             thread faulting 4 pages, 1 from disk, and switched out 2 times waiting and 5 times \
             preempted"
        );
    }
}
