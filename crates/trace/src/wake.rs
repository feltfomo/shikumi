//! the build's runtime thread's parks and unparks as wake lines of its trace, and what woke each:
//! the runtime's hooks, which record them on the thread a [`Waking`] names, and the [`Watched`]
//! wrapper, whose wakers mark where each wake was fired. the wrapper also records the waits its
//! task's polls and jobs tell it of: each job its task awaited, the sleeps they made, and each
//! poll that held the thread past [`BUSY`].

use std::fmt;
use std::num::NonZeroU32;
use std::panic::Location;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use crate::{Trace, WakeSite, WakeSource, WokenBy};

/// what the runtime's park and unpark hooks on a thread record into, the thread's voluntary
/// switches as it last parked, and what a wake fired on the thread says of a park.
struct ThreadWaking {
    live: std::cell::RefCell<std::sync::Weak<Live>>,
    switches: std::cell::Cell<Option<u64>>,
    here: std::cell::Cell<Here>,
    /// how many watched futures are being polled on the thread, one inside another: only the
    /// outermost, the task's own, takes the sleeps its poll made, so none is counted twice.
    polling: std::cell::Cell<u32>,
    /// how long the watched polls inside the one being polled took so far: each poll is busy
    /// by its own time less theirs, so a long poll names the future whose own work held it.
    nested_ns: std::cell::Cell<u64>,
}

thread_local! {
    static WAKING: ThreadWaking = const {
        ThreadWaking {
            live: std::cell::RefCell::new(std::sync::Weak::new()),
            switches: std::cell::Cell::new(None),
            here: std::cell::Cell::new(Here::Elsewhere),
            polling: std::cell::Cell::new(0),
            nested_ns: std::cell::Cell::new(0),
        }
    };
}

/// how long one poll of a build's task may hold the runtime's thread before it's a wait of its
/// own, a busy wait line naming the task. the late bound is 5 ms, and fifty polls this long one
/// after another would make a step late, so a poll under it is noise in that bound's terms and a
/// poll past it is worth its line; it's also far above the two clock readings that time it.
pub const BUSY: std::time::Duration = std::time::Duration::from_micros(100);

/// the trace a [`Waking`] names, held by the guard alone, so the thread's hooks find it only while
/// the guard lives, on whichever thread the guard is dropped.
#[derive(Debug)]
struct Live {
    trace: std::sync::Weak<Trace>,
}

impl ThreadWaking {
    fn trace(&self) -> Option<Arc<Trace>> {
        self.live.borrow().upgrade()?.trace.upgrade()
    }
}

/// whether this is the thread `trace`'s runtime hooks record on, its build's runtime thread.
pub(crate) fn is_runtime_thread_of(trace: &Trace) -> bool {
    WAKING
        .try_with(|waking| {
            waking
                .live
                .borrow()
                .upgrade()
                .is_some_and(|live| std::ptr::eq(live.trace.as_ptr(), trace))
        })
        .unwrap_or(false)
}

/// while it lives, the runtime's park and unpark hooks on the thread that made it record into the
/// trace that made it. dropped, they record nowhere, so the hooks of a runtime that outlives the
/// build record nothing of what comes after.
#[derive(Debug)]
pub struct Waking {
    live: Arc<Live>,
}

impl Drop for Waking {
    // the guard is `Send`, as the build's future that holds it is, so it may be dropped on a
    // thread other than its own, whose hooks may record into another guard's trace: only the
    // thread still naming this guard is reset.
    fn drop(&mut self) {
        let _ = WAKING.try_with(|waking| {
            if std::ptr::eq(waking.live.borrow().as_ptr(), Arc::as_ptr(&self.live)) {
                *waking.live.borrow_mut() = std::sync::Weak::new();
                waking.here.set(Here::Elsewhere);
            }
        });
    }
}

/// the runtime's park hook: records the park, and the thread's voluntary switches so far, which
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
        // read after the wakes' lock is taken, so a wait for it isn't counted as the park's.
        waking.switches.set(voluntary_switches());
    });
}

/// the runtime's unpark hook. a park runs both hooks whether or not the thread blocked: tokio's
/// current-thread scheduler polls its driver without waiting when it has work pending, and a
/// driver with events ready returns at once (tokio 1.54.1, runtime/scheduler/current_thread/mod.rs,
/// `park`). so it records the thread as having blocked only when the kernel counted a voluntary
/// switch of it since [`parking`].
fn unparked() {
    WAKING.with(|waking| {
        let Some(trace) = waking.trace() else {
            return;
        };
        let source = match (waking.switches.take(), voluntary_switches()) {
            (Some(before), Some(after)) if after > before => WakeSource::Woke,
            (Some(_), Some(_)) => WakeSource::Ready,
            _ => WakeSource::Unmeasured,
        };
        waking.here.set(Here::Running);
        let (by, site) = trace.woken.take().unwrap_or_else(|| (unwatched(), None));
        trace.record_wake(source, Some(by), site.and_then(wake_site));
    });
}

/// how many times the kernel has switched this thread out because it waited.
#[cfg(target_os = "linux")]
fn voluntary_switches() -> Option<u64> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage writes one rusage into the pointer, which points at a live local of that
    // type; RUSAGE_THREAD asks for the calling thread's.
    let status = unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) };
    if status != 0 {
        return None;
    }
    // SAFETY: the call succeeded, so it wrote the whole rusage, and a zeroed one is valid anyway.
    let usage = unsafe { usage.assume_init() };
    u64::try_from(usage.ru_nvcsw).ok()
}

/// other kernels don't count a thread's own voluntary switches, so a wake there is unmeasured.
#[cfg(not(target_os = "linux"))]
fn voluntary_switches() -> Option<u64> {
    None
}

/// sets up a runtime's hooks as a build's runtime has them: its thread's parks and unparks go into
/// the trace [`Trace::waking`] names, and each of its blocking-pool threads is known as one, so a
/// wake fired there is named [`WokenBy::Blocking`]. a current-thread runtime starts no thread but
/// its blocking pool's, and the start hook runs on each of those before its first job (tokio
/// 1.54.1, runtime/blocking/pool.rs, `Inner::run`).
pub fn watch_wakes(builder: &mut tokio::runtime::Builder) -> &mut tokio::runtime::Builder {
    watch_wakes_then(builder, || {})
}

/// [`watch_wakes`], running `after_park` once the park hook has recorded a park: a test fires
/// its planted source from there, so the source is sure to end a park and not to come before one.
pub fn watch_wakes_then(
    builder: &mut tokio::runtime::Builder,
    after_park: impl Fn() + Send + Sync + 'static,
) -> &mut tokio::runtime::Builder {
    builder
        .on_thread_start(|| WAKING.with(|waking| waking.here.set(Here::Blocking)))
        .on_thread_park(move || {
            parking();
            after_park();
        })
        .on_thread_unpark(unparked)
}

/// what a wake fired on a thread says of the runtime thread's park: Tokio's driver fires its I/O,
/// signal and timer wakes on the runtime thread between the park and unpark hooks (tokio 1.54.1,
/// runtime/scheduler/current_thread/mod.rs, `park` and `park_internal`), and a wake the runtime
/// thread fires while it runs a task ends no park.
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

/// a job's site as its wake line writes it; none only for a line zero, which no compiler gives.
fn wake_site(site: &'static Location<'static>) -> Option<WakeSite> {
    Some(WakeSite {
        file: site.file().into(),
        line: NonZeroU32::new(site.line())?,
    })
}

/// the first watched wake since the runtime thread last came back, shared by every watched
/// future's waker, with the site of the job that fired it.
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

    /// a mark still being written is left for the next take: its wake hasn't been passed on yet,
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

/// a future whose wakes are marked with where they were fired, for the unpark of the build's
/// runtime thread they end. a task Tokio wakes from another thread goes through Tokio's own
/// waker, so a build's root and its tasks are each wrapped where they start; a task that isn't
/// leaves a park it ended named [`WokenBy::Unwatched`] or [`WokenBy::Unseen`].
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
    /// the waker the future was last polled with, wrapped, made again only when that changes:
    /// a Tokio task's waker is the same at every poll, so a wake costs no allocation.
    waker: Option<(Arc<Watch>, Waker)>,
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
        let polling = Polling::enter();
        let outermost = polling.outermost;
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
        // whose own work passed the bound writes one.
        if (to_ns - from_ns).saturating_sub(inner_ns) > BUSY.as_nanos() as u64 {
            this.waits.record(
                crate::WaitKind::Busy,
                Some(this.site),
                None,
                task,
                (from_ns, from_ns, to_ns),
            );
        }
        polled
    }
}

/// one watched poll's place among those on its thread, given back as it ends, however it ends:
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
            .try_with(|waking| Self {
                outermost: waking.polling.replace(waking.polling.get() + 1) == 0,
                enclosing_ns: waking.nested_ns.replace(0),
                left: false,
            })
            .unwrap_or(Self {
                outermost: false,
                enclosing_ns: 0,
                left: true,
            })
    }

    /// ends the poll, which took `took_ns` in all: gives back how long the watched polls inside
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

    // marked before the wake it passes on, which is what unparks the runtime thread. a job's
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

/// what woke a runtime thread no watched wake ended the park of. a task woken from a thread
/// outside the runtime waits in the runtime's global queue until the thread runs it, after its
/// unpark hook (tokio 1.54.1, runtime/scheduler/current_thread/mod.rs, `Handle::schedule` and
/// `CoreGuard::block_on`), and `global_queue_depth` is that queue's length
/// (runtime/metrics/runtime.rs).
fn unwatched() -> WokenBy {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.metrics().global_queue_depth() > 0 => WokenBy::Unwatched,
        _ => WokenBy::Unseen,
    }
}

impl Trace {
    /// `future`, its wakes marked with where they're fired, for the unpark line of the park they
    /// end on the thread [`Trace::waking`] set, and each of its polls past [`BUSY`] a busy wait
    /// naming the caller. it costs one allocation for the future and one for its waker, at its
    /// first poll, none per wake, and two clock readings per poll.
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
        }
    }

    /// makes this trace the one the runtime's park and unpark hooks record into on this thread,
    /// until the guard is dropped. a current-thread runtime runs its hooks and every task on the
    /// thread that drives it, so the build's future, made on that thread, sets it there; the guard
    /// holds only a weak handle, so it never keeps a trace alive.
    pub fn waking(self: &Arc<Self>) -> Waking {
        let live = Arc::new(Live {
            trace: Arc::downgrade(self),
        });
        WAKING.with(|waking| {
            *waking.live.borrow_mut() = Arc::downgrade(&live);
            waking.here.set(Here::Running);
        });
        // a wake marked before the thread was the trace's ended no park of it.
        self.woken.take();
        Waking { live }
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
    /// its source past it: no park comes between that read and the poll registering the plant's
    /// waker, and the thread parks only after that poll, so the source fires from a park and
    /// never before one.
    fn woken_by<F: Future<Output = ()>>(
        plant: impl FnOnce(Arc<Parks>) -> F,
    ) -> Vec<(WokenBy, Option<WakeSite>)> {
        let parks = Arc::new(Parks::default());
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.enable_all();
        let notified = Arc::clone(&parks);
        let runtime = watch_wakes_then(&mut builder, move || notified.parked())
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

    /// whether the thread `tid` of this process sleeps in a futex wait on a word inside `lock`.
    #[cfg(target_os = "linux")]
    fn waits_on<T>(tid: &str, lock: &Mutex<T>) -> bool {
        let Ok(syscall) = std::fs::read_to_string(format!("/proc/self/task/{tid}/syscall")) else {
            return false;
        };
        let mut fields = syscall.split_whitespace();
        let (Some(number), Some(word)) = (fields.next(), fields.next()) else {
            return false;
        };
        let start = std::ptr::from_ref(lock).addr();
        let end = start + std::mem::size_of_val(lock);
        number.parse::<libc::c_long>().ok() == Some(libc::SYS_futex)
            && word
                .strip_prefix("0x")
                .and_then(|word| usize::from_str_radix(word, 16).ok())
                .is_some_and(|word| (start..end).contains(&word))
    }

    // the park hook waits for the trace's wakes' lock, held by another thread, and the park
    // itself blocks on nothing: the wait for the lock is the hook's, so the unpark says the park
    // didn't block.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_park_hook_waiting_for_the_trace_s_lock_is_no_blocked_park() {
        let trace = Arc::new(Trace::start());
        let _waking = trace.waking();
        let tid = std::fs::read_link("/proc/thread-self").unwrap();
        let tid = tid.file_name().unwrap().to_string_lossy().into_owned();
        let (locked, locking) = std::sync::mpsc::channel();
        let holder = std::thread::spawn({
            let trace = Arc::clone(&trace);
            move || {
                let held = trace.wakes.lock().unwrap();
                locked.send(()).unwrap();
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
                while !waits_on(&tid, &trace.wakes) {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the park hook never waited for the trace's wakes' lock"
                    );
                    std::thread::yield_now();
                }
                drop(held);
            }
        });
        locking.recv().unwrap();
        parking();
        unparked();
        holder.join().unwrap();
        assert_eq!(
            unparks(&trace),
            [(WakeSource::Ready, Some(WokenBy::Unseen))]
        );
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
    // watched, and the next poll, held a fifth of the bound, is none.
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
        let [(line, held)] = busy[..] else {
            panic!("one poll was past the bound: {busy:?}");
        };
        assert_eq!(line, Some(watched_at));
        assert!(
            held >= 2_000_000,
            "the busy wait is shorter than the poll: {held} ns"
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

    // a watched future inside another, holding the thread 2 ms, is the one its busy line names,
    // and the future around it, whose own work in that poll is short, writes none; the outer
    // one's own 2 ms in a later poll is its own line.
    #[test]
    fn a_long_poll_names_the_watched_future_whose_own_work_held_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let trace = Arc::new(Trace::start());
        let (outer_at, inner_at) = (line!() + 1, line!() + 2);
        let outer = trace.watched({
            let inner = trace.watched(async {
                spin(std::time::Duration::from_millis(2));
            });
            async move {
                inner.await;
                tokio::task::yield_now().await;
                spin(std::time::Duration::from_millis(2));
            }
        });
        runtime.block_on(outer);
        let mut busy = waits_of(&trace, crate::WaitKind::Busy);
        busy.sort_unstable();
        assert_eq!(
            busy.iter().map(|(line, _)| *line).collect::<Vec<_>>(),
            [Some(outer_at), Some(inner_at)],
            "{busy:?}"
        );
    }

    // a sleep on the runtime and a pause inside a job the task awaits are sleep waits, each
    // naming its own call and as long as it slept; a sleep dropped before it ended, and one made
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
    // after the other: each step's job wait names its own job's call and times, the second taken
    // up only once the first ended. it holds the reliance on Tokio firing a job's result's wake
    // on the job's thread before that thread takes its next job up (tokio 1.54.1,
    // runtime/task/harness.rs, `Harness::complete`): a wake fired later would read the next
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
    // the reserve's watch does: each line carries the task it was made for, the step's span its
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
        let placed = crate::place(&finished.spans, &finished.waits);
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
}
