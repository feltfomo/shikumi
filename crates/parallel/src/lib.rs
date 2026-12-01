//! starting Shikumi's work off the Tokio runtime's threads, on the data-parallel pool or the
//! runtime's blocking pool, and building a runtime whose blocking pool is ready before its first
//! job.
//!
//! every job either pool runs from here carries the file and line of the call that started it.
//! [`site`] reads it on the thread running the job, and on the thread firing the wake that hands
//! the job's result over, so a wake the job ends with names where it came from, and no other
//! wake does. the waits Shikumi makes on purpose, [`sleep`] and [`pause`], are made here too, so
//! each is told to whoever records the job or the poll it was made in.

use std::cell::{Cell, RefCell};
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, Location, catch_unwind, resume_unwind};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

pub use rayon;

pub mod batch;

/// limits the data-parallel pool to at most `cores` threads, or to what the machine allows if
/// that's fewer, for a user who wants fewer cores used. Rayon otherwise sizes it from
/// `available_parallelism` at its first use, which respects CPU affinity and cgroup quotas. it
/// works only before that first use, since Rayon builds its global pool once, and says so
/// otherwise.
pub fn limit(cores: NonZeroUsize) -> Result<(), rayon::ThreadPoolBuildError> {
    let available = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    rayon::ThreadPoolBuilder::new()
        .num_threads(cores.get().min(available))
        .build_global()
}

/// how many bytes CPU-bound work, such as hashing or scanning one NAR, has to cover before it's
/// worth handing to the pool. below this the work costs less than waking a pool thread and taking
/// its result back, so it runs where it is; most store paths are far smaller.
pub const POOL_FROM: usize = 1 << 20;

/// what seeing one file costs, its stat and the little that follows, in the bytes of hashing
/// [`POOL_FROM`] counts work in.
pub const STAT: usize = 4 << 10;

/// the fewest items of a batch, each costing `each` bytes of hashing or what costs as much, that
/// are worth a pool thread of their own: an iterator given this as its least length splits no
/// finer, so a batch smaller than [`POOL_FROM`]'s worth runs on the thread that holds it and
/// wakes no other, whose spin waiting for more work would cost more than the batch.
pub const fn least(each: usize) -> usize {
    let least = POOL_FROM / each;
    if least == 0 { 1 } else { least }
}

/// how many threads the pool runs.
pub fn threads() -> usize {
    rayon::current_num_threads()
}

/// starts `work` on the data-parallel pool, Rayon's global one, and returns a future that waits
/// for it without holding the calling thread, so async code hands its CPU-bound batches, such as
/// hashing and serializing manifests, here. `work` parallelizes itself with Rayon's iterators,
/// whose indexed ones collect in input order whatever order the work finishes in, so a result
/// that's a contract, such as a manifest tree's addresses, keeps it. a panic in it carries on in
/// the caller, as it would have if the work had run there.
///
/// the work starts now, not at the future's first poll, so a caller can hand off a batch and go
/// on with its own work while the pool runs it. dropping the future doesn't stop the work: it's
/// CPU-bound and finishes on its own, and its result is dropped.
#[track_caller]
pub fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = T> + Send + 'static {
    let site = Location::caller();
    let times = Times::handed_now();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    rayon::spawn(move || {
        let done = {
            let _site = Named::to(site);
            times.around(|| catch_unwind(AssertUnwindSafe(work)))
        };
        // the send is the wake the batch ends with, so it goes out while the site and the batch's
        // times are the thread's.
        let _site = Named::to_job(site, Some(times.read()));
        let _ = sender.send(done);
    });
    async move {
        match receiver
            .await
            .expect("the pool runs every job it's given to the end")
        {
            Ok(value) => value,
            Err(panic) => resume_unwind(panic),
        }
    }
}

/// drops `value` on one thread of the pool, and returns a future that ends once it's freed.
/// freeing what a large build made costs about what making it did, and on an async runtime's
/// thread it would hold every other task there for that long. like [`run`], the work starts now,
/// so a caller lets go of what it no longer reads and awaits the freeing beside its other work.
///
/// it isn't split across the pool: what the pool made was allocated by many threads, and freeing
/// it from many more makes each free take the arena of the thread that allocated it, so the
/// threads queue on each other's arenas and spend more CPU than one thread freeing it all.
#[track_caller]
pub fn free<T: Send + 'static>(value: T) -> impl Future<Output = ()> + Send + 'static {
    run(move || drop(value))
}

/// nanoseconds on the monotonic clock. it's shared by every process on the machine, so a child can
/// report readings a parent's trace accepts, which `Instant` can't carry across a process.
/// hand-written, since one call isn't worth a dependency.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into the pointer, which points at a live local.
    // CLOCK_MONOTONIC exists on every platform Shikumi builds for, so it can't fail.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    debug_assert_eq!(status, 0, "CLOCK_MONOTONIC is always readable");
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

/// when a job was handed to its pool, taken up by one of the pool's threads, and ended, each a
/// [`monotonic_ns`] reading: what an awaiter waited for the pool and for the job's own work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTimes {
    pub handed_ns: u64,
    pub taken_ns: u64,
    pub ended_ns: u64,
    /// the task the job was started for, [`owner`] where it was handed to its pool.
    pub owner: Option<u64>,
}

/// a job's times as its pool thread writes them and its wake reads them, on two threads, and the
/// task it was started for.
#[derive(Debug, Default)]
struct Times {
    handed: AtomicU64,
    taken: AtomicU64,
    ended: AtomicU64,
    owner: Option<u64>,
}

impl Times {
    fn handed_now() -> Arc<Self> {
        let times = Self {
            owner: owner(),
            ..Self::default()
        };
        times.handed.store(monotonic_ns(), Ordering::Relaxed);
        Arc::new(times)
    }

    /// the times so far; the job's thread wrote them before the wake that reads them, which the
    /// wake's own synchronization orders.
    fn read(&self) -> JobTimes {
        JobTimes {
            handed_ns: self.handed.load(Ordering::Relaxed),
            taken_ns: self.taken.load(Ordering::Relaxed),
            ended_ns: self.ended.load(Ordering::Relaxed),
            owner: self.owner,
        }
    }

    /// `work`, with its take and end written around it.
    fn around<R>(&self, work: impl FnOnce() -> R) -> R {
        self.taken.store(monotonic_ns(), Ordering::Relaxed);
        let done = work();
        self.ended.store(monotonic_ns(), Ordering::Relaxed);
        done
    }
}

thread_local! {
    static SITE: Cell<Option<&'static Location<'static>>> = const { Cell::new(None) };
    static JOB: Cell<Option<JobTimes>> = const { Cell::new(None) };
    static OWNER: Cell<Option<u64>> = const { Cell::new(None) };
    static SLEPT: Slept = const {
        Slept {
            told: Cell::new(false),
            sleeps: RefCell::new(Vec::new()),
        }
    };
}

/// the task this thread's work is for, as its caller numbered it: the task being polled, on a
/// runtime's thread, and the task that started the job, on a pool's. none elsewhere.
pub fn owner() -> Option<u64> {
    OWNER.try_with(Cell::get).ok().flatten()
}

/// runs `work` with `task` as this thread's [`owner`], the one before it back once it returns,
/// however it returns.
pub fn owning<R>(task: Option<u64>, work: impl FnOnce() -> R) -> R {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = OWNER.try_with(|owner| owner.set(self.0));
        }
    }
    let _restore = Restore(OWNER.try_with(|owner| owner.replace(task)).ok().flatten());
    work()
}

/// a wait Shikumi makes on purpose, [`sleep`]'s or [`pause`]'s: where it was made, for which
/// task, and when it began and ended, each a [`monotonic_ns`] reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sleep {
    pub site: &'static Location<'static>,
    pub owner: Option<u64>,
    pub from_ns: u64,
    pub to_ns: u64,
}

/// the sleeps a thread made while something was told of them: a job on a pool thread, or a
/// watched poll on the runtime's. kept only while told, so a thread nothing reads holds none.
struct Slept {
    told: Cell<bool>,
    sleeps: RefCell<Vec<Sleep>>,
}

fn slept(sleep: Sleep) {
    let _ = SLEPT.try_with(|slept| {
        if slept.told.get() {
            slept.sleeps.borrow_mut().push(sleep);
        }
    });
}

/// runs `work` with the sleeps it makes on this thread kept, the ones before it let go. they stay
/// on the thread once it returns, for [`sleeps`] to take: a blocking job's are taken by the wake
/// that hands its result over, on the same thread, and a poll's by its watcher, as the poll
/// returns. the data-parallel pool's work never sleeps, and Rayon runs another job inside a
/// `join` on the same stack, which would let go of the outer job's, so its jobs aren't told.
pub fn telling<R>(work: impl FnOnce() -> R) -> R {
    let outer = SLEPT
        .try_with(|slept| {
            slept.sleeps.borrow_mut().clear();
            slept.told.replace(true)
        })
        .unwrap_or(false);
    let done = work();
    let _ = SLEPT.try_with(|slept| slept.told.set(outer));
    done
}

/// takes the sleeps [`telling`] kept on this thread.
pub fn sleeps() -> Vec<Sleep> {
    SLEPT
        .try_with(|slept| std::mem::take(&mut *slept.sleeps.borrow_mut()))
        .unwrap_or_default()
}

/// waits `duration` on the runtime without holding its thread, as Tokio's sleep does, and tells
/// the task's watcher where and for how long. a sleep dropped before it ends, as the losing arm
/// of a `select!`, waited for nothing it names, so it tells nothing.
#[track_caller]
pub fn sleep(duration: Duration) -> impl Future<Output = ()> + Send + 'static {
    let site = Location::caller();
    async move {
        let from_ns = monotonic_ns();
        tokio::time::sleep(duration).await;
        slept(Sleep {
            site,
            owner: owner(),
            from_ns,
            to_ns: monotonic_ns(),
        });
    }
}

/// holds this thread for `duration`, inside a blocking job or a thread of Shikumi's own, and
/// tells the job's awaiter where and for how long: what a look between tries waits.
#[track_caller]
pub fn pause(duration: Duration) {
    let site = Location::caller();
    let from_ns = monotonic_ns();
    std::thread::sleep(duration);
    slept(Sleep {
        site,
        owner: owner(),
        from_ns,
        to_ns: monotonic_ns(),
    });
}

/// the file and line of the call that started the job this thread runs, or whose result's wake
/// this thread fires: none anywhere else.
pub fn site() -> Option<&'static Location<'static>> {
    SITE.try_with(Cell::get).ok().flatten()
}

/// the times of the job whose result's wake this thread fires, read only where [`site`] names
/// one too: a blocking thread keeps its last job's times until its next job, while its site goes
/// with the wake. none on a running job's own thread, since its end isn't known until it returns.
pub fn job() -> Option<JobTimes> {
    JOB.try_with(Cell::get).ok().flatten()
}

/// [`job`]'s times, taken, so the next reader on this thread finds none: a job's result's wake
/// passes through every watcher between the job and its task, and only the first records it.
pub fn take_job() -> Option<JobTimes> {
    JOB.try_with(Cell::take).ok().flatten()
}

/// names a thread Shikumi starts outside its pools by the call that makes this, the thread's first
/// statement, for as long as the guard lives: a wake the thread fires then carries the site, as a
/// pool job's does.
#[track_caller]
pub fn thread_site() -> ThreadSite {
    ThreadSite {
        _named: Named::to(Location::caller()),
    }
}

/// a thread's site, held by [`thread_site`]'s caller for the thread's life.
#[must_use = "a thread's site holds only while its guard lives"]
#[derive(Debug)]
pub struct ThreadSite {
    _named: Named,
}

/// while it lives, its site is the thread's. dropped, the thread's site is the one before it, so
/// a pool thread waiting inside Rayon's `join`, which runs other jobs on the same stack, gets its
/// own back, and a blocking thread keeps none for the next job, which may be one Tokio started
/// itself, such as one of `tokio::fs`'s, and sets none.
#[derive(Debug)]
struct Named {
    outer: Option<&'static Location<'static>>,
    outer_job: Option<JobTimes>,
}

impl Named {
    fn to(site: &'static Location<'static>) -> Self {
        Self::to_job(site, None)
    }

    /// names `site` and, for a job's result's wake, the job's `times`.
    fn to_job(site: &'static Location<'static>, times: Option<JobTimes>) -> Self {
        let outer = SITE
            .try_with(|cell| cell.replace(Some(site)))
            .ok()
            .flatten();
        let outer_job = JOB.try_with(|cell| cell.replace(times)).ok().flatten();
        Self { outer, outer_job }
    }
}

impl Drop for Named {
    fn drop(&mut self) {
        let _ = SITE.try_with(|cell| cell.set(self.outer));
        let _ = JOB.try_with(|cell| cell.set(self.outer_job));
    }
}

/// a waker that names `site` as its thread's while it wakes the task's latest waker. Tokio fires
/// the wake that hands a blocking job's result over on the job's thread once the job has returned
/// (tokio 1.54.1, runtime/task/harness.rs, `Harness::complete`), after anything the job set on
/// the thread is gone, so the job's site rides on the waker its awaiter registered.
struct Naming {
    site: &'static Location<'static>,
    /// the waker of the last poll, none before the first. it's swapped in place rather than a new
    /// `Naming` made, since the poll that changes it runs on the runtime's thread. a mutex rather
    /// than a lock-free slot because the wake takes it once per job, and std's allocates nothing.
    latest: Mutex<Option<Waker>>,
}

impl Wake for Naming {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        // cloned out so the task's wake runs with the slot free for a poll racing it.
        let latest = self
            .latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(latest) = latest {
            // the job's times are already the thread's, `sited` left them there, so naming the
            // site leaves them as they are.
            let _site = Named::to_job(self.site, job());
            latest.wake();
        }
    }
}

/// the [`Naming`] waker a future awaiting jobs from `site` polls with. it's made once, with the
/// future, so whatever polls the future, however its waker changes, allocates nothing.
struct NamingWaker {
    naming: Arc<Naming>,
    waker: Waker,
}

impl NamingWaker {
    fn new(site: &'static Location<'static>) -> Self {
        let naming = Arc::new(Naming {
            site,
            latest: Mutex::new(None),
        });
        Self {
            waker: Waker::from(Arc::clone(&naming)),
            naming,
        }
    }

    /// the waker to poll with under `cx`. the task's waker goes in before the poll it's for, so a
    /// job that ends after that poll looked wakes it, and one that ended before is seen by the
    /// poll itself.
    fn waker(&mut self, cx: &Context<'_>) -> &Waker {
        let mut latest = self
            .naming
            .latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let replaced = match &*latest {
            Some(waker) if waker.will_wake(cx.waker()) => None,
            _ => latest.replace(cx.waker().clone()),
        };
        drop(latest);
        // a waker's drop may run arbitrary code, so it runs outside the lock.
        drop(replaced);
        &self.waker
    }
}

/// builds `builder`'s runtime with its blocking pool's threads already started, one for each core
/// the process may use, counted by `available_parallelism`, which respects CPU affinity and cgroup
/// quotas, and keeps every blocking thread for the runtime's life. the count isn't a cap: a job
/// finding no idle thread past it still starts one, which stays as well. dropping the runtime
/// wakes and ends them all.
pub fn runtime(builder: &mut tokio::runtime::Builder) -> std::io::Result<tokio::runtime::Runtime> {
    // an idle blocking thread otherwise ends after Tokio's ten-second keep-alive, and the next
    // burst starts it again (tokio 1.54.1, runtime/blocking/pool.rs, `KEEP_ALIVE` and
    // `LockedImpl::run_worker`).
    let runtime = builder.thread_keep_alive(Duration::MAX).build()?;
    let cores = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    // Tokio starts a blocking thread only when a job finds none idle, on the thread spawning the
    // job (the same file, `Spawner::spawn_task` and `LockedImpl::spawn_task`), which during a
    // build is the runtime's one thread, and has no setting to start them ahead.
    start_blocking_threads(runtime.handle(), cores);
    Ok(runtime)
}

/// makes the blocking pool start `threads` threads. Tokio makes each one on the spot, inside the
/// spawn that finds no thread idle (tokio 1.54.1, runtime/blocking/pool.rs,
/// `Spawner::spawn_thread`), so they all exist when this returns, though some may not have been
/// scheduled yet. every job waits behind a gate held shut until the last spawn, so none of the
/// threads goes idle and takes a later job in place of a new thread. the gate opens however the
/// spawns end, so a job Tokio queued instead, when the system refused a thread for the moment,
/// still runs once a thread is free.
fn start_blocking_threads(handle: &tokio::runtime::Handle, threads: usize) {
    let gate = Arc::new(RwLock::new(()));
    let _shut = gate.write().unwrap_or_else(PoisonError::into_inner);
    for _ in 0..threads {
        let gate = Arc::clone(&gate);
        // the handle is let go: the job ends as soon as the gate opens, and the runtime joins
        // its thread when it's dropped.
        drop(handle.spawn_blocking(move || drop(gate.read())));
    }
}

/// `work`, made to name `site` as its thread's while it runs on the blocking pool, its take and
/// end written into `times` and its sleeps kept. the times and sleeps stay on the thread once it
/// returns: Tokio fires the wake that hands its result over on this thread right after (tokio
/// 1.54.1, runtime/task/harness.rs, `Harness::complete`), and the next job clears them as it
/// starts. a wake fired here later, by a job Tokio started itself, names no site, which is what
/// keeps a reader from taking these times for that job's.
fn sited<R: Send + 'static>(
    site: &'static Location<'static>,
    times: Arc<Times>,
    work: impl FnOnce() -> R + Send + 'static,
) -> impl FnOnce() -> R + Send + 'static {
    move || {
        let done = {
            let _site = Named::to(site);
            times.around(|| owning(times.owner, || telling(work)))
        };
        let _ = JOB.try_with(|cell| cell.set(Some(times.read())));
        done
    }
}

/// runs `work`, a blocking call such as a file operation or a lock taken on disk, on the
/// runtime's blocking pool, whose threads may wait without holding a core another job needs, and
/// gives back what it returns. a panic there is a bug in Shikumi, so it goes on as a panic of the
/// task awaiting it, as one in that task would. the job starts at the future's first poll, on the
/// runtime polling it.
#[track_caller]
pub fn blocking<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> impl Future<Output = R> + Send + 'static {
    let site = Location::caller();
    async move {
        match start(site, work).await {
            Ok(done) => done,
            Err(error) => resume_unwind(error.into_panic()),
        }
    }
}

/// starts `work` on the current runtime's blocking pool now, for a caller that keeps the handle:
/// to map a failed job its own way, or to let it run on unawaited. it panics outside a runtime,
/// as Tokio's `spawn_blocking` does.
#[track_caller]
pub fn start_blocking<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> Started<R> {
    start(Location::caller(), work)
}

fn start<R: Send + 'static>(
    site: &'static Location<'static>,
    work: impl FnOnce() -> R + Send + 'static,
) -> Started<R> {
    Started {
        handle: tokio::task::spawn_blocking(sited(site, Times::handed_now(), work)),
        waker: NamingWaker::new(site),
    }
}

/// a job [`start_blocking`] started, which ends with what the job returned, or how it failed.
/// dropping it lets the job run on.
pub struct Started<R> {
    handle: tokio::task::JoinHandle<R>,
    waker: NamingWaker,
}

impl<R> std::fmt::Debug for Started<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Started")
            .field("site", &self.waker.naming.site)
            .finish_non_exhaustive()
    }
}

impl<R> Future for Started<R> {
    type Output = Result<R, tokio::task::JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let waker = this.waker.waker(cx);
        Pin::new(&mut this.handle).poll(&mut Context::from_waker(waker))
    }
}

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::*;

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    // the contract order: results come back in input order whichever item finishes first, and
    // the early items are made to finish last here.
    #[test]
    fn parallel_results_keep_input_order() {
        let ordered: Vec<u64> = block_on(run(|| {
            (0..64u64)
                .into_par_iter()
                .map(|i| {
                    std::thread::sleep(std::time::Duration::from_micros(64 - i));
                    i * i
                })
                .collect()
        }));
        assert_eq!(ordered, (0..64u64).map(|i| i * i).collect::<Vec<_>>());
    }

    // a reader hands a batch to the pool and goes on reading while it's hashed; work that waited
    // for its future's first poll ran only when the reader next waited, after the reading.
    #[test]
    fn the_work_starts_before_its_future_is_polled() {
        let (started, starting) = std::sync::mpsc::channel();
        let future = run(move || started.send(()).unwrap());
        let start = starting.recv_timeout(std::time::Duration::from_secs(10));
        drop(future);
        assert!(start.is_ok(), "the work waited for its future to be polled");
    }

    /// the file and line after the one calling this.
    fn next_line(line: u32) -> (&'static str, u32) {
        (file!(), line + 1)
    }

    fn located(site: Option<&'static Location<'static>>) -> Option<(&'static str, u32)> {
        site.map(|site| (site.file(), site.line()))
    }

    // each start names its own call, on the thread running the job, whichever pool runs it; the
    // lazy one names where it was made, not where it was first polled.
    #[test]
    fn a_job_runs_with_the_site_that_started_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = next_line(line!());
            let ran = start_blocking(|| located(site())).await.unwrap();
            assert_eq!(ran, Some(started));
            let started = next_line(line!());
            let made = blocking(|| located(site()));
            assert_eq!(made.await, Some(started));
            let started = next_line(line!());
            let placed = batch::side_by_side(vec![()], NonZeroUsize::MIN, |()| located(site()));
            assert_eq!(placed.await, [Some(started)]);
            let started = next_line(line!());
            assert_eq!(run(|| located(site())).await, Some(started));
        });
    }

    /// the sites a [`Seeing`] waker saw, from polling `future` with one until it ends.
    async fn seen_by<T>(future: impl Future<Output = T>) -> Vec<Option<(&'static str, u32)>> {
        let mut future = std::pin::pin!(future);
        let mut seeing: Option<Arc<Seeing>> = None;
        std::future::poll_fn(|cx| {
            let seeing = seeing.get_or_insert_with(|| {
                Arc::new(Seeing {
                    seen: std::sync::Mutex::new(Vec::new()),
                    inner: cx.waker().clone(),
                })
            });
            let waker = Waker::from(Arc::clone(seeing));
            future
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .map(|_| seeing.seen.lock().unwrap().clone())
        })
        .await
    }

    /// whether `future` was pending at a poll, which leaves its waker registered.
    async fn pending_once<F: Future>(future: Pin<&mut F>) -> bool {
        let mut future = Some(future);
        std::future::poll_fn(|cx| {
            let future = future.take().expect("polled once");
            Poll::Ready(future.poll(cx).is_pending())
        })
        .await
    }

    // the wake that hands a blocking job's result over fires once the job has returned, and
    // names the call that started it, however the job was started. each gate opens only once
    // the awaiter has registered, so the wake has a waker to fire.
    #[test]
    fn a_blocking_job_s_result_is_handed_over_by_a_wake_naming_its_site() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (open, gate) = std::sync::mpsc::channel::<()>();
            let started = next_line(line!());
            let held = start_blocking(move || gate.recv().unwrap());
            let seen = seen_by(async {
                let mut held = std::pin::pin!(held);
                assert!(pending_once(held.as_mut()).await);
                open.send(()).unwrap();
                held.await.unwrap();
            });
            assert_eq!(seen.await, [Some(started)]);
            let (open, gate) = std::sync::mpsc::channel::<()>();
            let started = next_line(line!());
            let placed = batch::side_by_side(vec![gate], NonZeroUsize::MIN, |gate| gate.recv());
            let seen = seen_by(async {
                let mut placed = std::pin::pin!(placed);
                assert!(pending_once(placed.as_mut()).await);
                open.send(()).unwrap();
                placed.await;
            });
            assert_eq!(seen.await, [Some(started)]);
        });
    }

    // a pool thread takes no site from a job it ran once that job is done, so work it runs
    // outside one isn't named after it.
    #[test]
    fn a_pool_thread_keeps_no_site_past_its_job() {
        let at = block_on(run(rayon::current_thread_index));
        let found = rayon::broadcast(|context| (context.index(), site()));
        let (_, left) = found
            .into_iter()
            .find(|(index, _)| Some(*index) == at)
            .expect("the job ran on a pool thread");
        assert_eq!(left, None);
    }

    // a grant made during a build finds a thread waiting rather than starting one on the runtime's
    // thread. every pool thread runs Tokio's start hook with no job submitted, so the runtime's
    // build started them; once each has gone back to sleeping in Tokio's wait, a burst of as many
    // jobs, each held until all of them run at once so no thread can take two, starts no more. a
    // thread still between its warm-up job and that wait would make the burst start one for a
    // reason the test isn't about. a thread takes its name only once it first runs, so the names
    // are counted after the hooks, not as the runtime returns. the runtime's threads carry a name
    // of their own, so the count is of them alone whatever other tests run beside it. only Linux
    // lists a process's threads, their states and the futex words they sleep on.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_blocking_pool_s_threads_exist_before_the_first_job() {
        use std::sync::{Barrier, Mutex};

        // at most fifteen bytes, which is what the kernel keeps of a thread's name.
        const NAME: &str = "pool-ahead-test";

        fn named() -> usize {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
                .filter(|comm| comm.trim_end() == NAME)
                .count()
        }

        let cores = std::thread::available_parallelism().unwrap().get();
        let started = Arc::new(Mutex::new(Vec::new()));
        let mut builder = tokio::runtime::Builder::new_current_thread();
        builder.thread_name(NAME).on_thread_start({
            let started = Arc::clone(&started);
            move || {
                let tid = std::fs::read_link("/proc/thread-self").unwrap();
                let tid = tid.file_name().unwrap().to_string_lossy().into_owned();
                started.lock().unwrap().push(tid);
            }
        });
        let runtime = super::runtime(&mut builder).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let started = started.lock().unwrap().clone();
            let seen: Vec<Seen> = started.iter().map(|tid| Seen::of(tid)).collect();
            if idle(&seen, cores) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the blocking pool's threads didn't all go back to waiting: {started:?}"
            );
            drop(started);
            std::thread::yield_now();
        }
        assert_eq!(
            named(),
            cores,
            "the runtime's build started other than one blocking thread per core"
        );
        let together = Arc::new(Barrier::new(cores));
        runtime.block_on(async {
            let jobs: Vec<_> = (0..cores)
                .map(|_| {
                    let together = Arc::clone(&together);
                    start_blocking(move || {
                        together.wait();
                    })
                })
                .collect();
            for job in jobs {
                job.await.unwrap();
            }
        });
        assert_eq!(
            named(),
            cores,
            "a burst of one job per core started a thread"
        );
    }

    /// a blocking-pool thread as the pool's readiness check reads it: its scheduler state and the
    /// futex word it sleeps on, if it sleeps in a futex wait.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct Seen {
        state: char,
        futex: Option<usize>,
    }

    impl Seen {
        #[cfg(target_os = "linux")]
        fn of(tid: &str) -> Self {
            let dir = format!("/proc/self/task/{tid}");
            Self {
                state: shikumi_testing::scheduler_state(&dir),
                futex: shikumi_testing::futex_word(&dir),
            }
        }
    }

    /// whether `threads` are the pool's `cores` threads, each asleep in Tokio's wait for a job. a
    /// worker counts itself idle just before it waits on the pool's condvar, but before that it
    /// takes the pool's mutex, and a thread asleep there is in state `S` too (tokio 1.54.1,
    /// runtime/blocking/pool.rs, `run_worker`). std's condvar and mutex each sleep on a futex word
    /// of their own (rust 1.99.0, library/std/src/sys/sync/condvar/futex.rs and mutex/futex.rs),
    /// and the mutex's holder isn't asleep on it, so threads all asleep on one word are all in
    /// the condvar's wait, counted idle.
    fn idle(threads: &[Seen], cores: usize) -> bool {
        let Some(word) = threads.first().and_then(|thread| thread.futex) else {
            return false;
        };
        threads.len() == cores
            && threads
                .iter()
                .all(|thread| thread.state == 'S' && thread.futex == Some(word))
    }

    // a pool whose threads all sleep on one futex word is idle; one with a thread asleep on
    // another word, as a worker waits on the pool's mutex before it counts itself idle, isn't, and
    // neither is one with a thread running or one short of its count.
    #[test]
    fn a_pool_is_idle_only_with_every_thread_asleep_on_one_word() {
        let on = |word: usize| Seen {
            state: 'S',
            futex: Some(word),
        };
        assert!(idle(&[on(0x10), on(0x10), on(0x10)], 3));
        assert!(!idle(&[on(0x10), on(0x20), on(0x10)], 3));
        assert!(!idle(
            &[
                on(0x10),
                Seen {
                    state: 'R',
                    futex: None
                },
                on(0x10)
            ],
            3
        ));
        assert!(!idle(&[on(0x10), on(0x10)], 3));
    }

    /// a waker that keeps the site its thread names at each wake, then wakes `inner`.
    struct Seeing {
        seen: std::sync::Mutex<Vec<Option<(&'static str, u32)>>>,
        inner: std::task::Waker,
    }

    impl std::task::Wake for Seeing {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.seen.lock().unwrap().push(located(site()));
            self.inner.wake_by_ref();
        }
    }

    // a job Tokio starts itself, such as one of `tokio::fs`'s, runs on the blocking thread a job
    // from here ran on just before, and its wake names no site rather than that job's. the read's
    // job queues behind the held one on the pool's one thread, which runs them in that order.
    #[test]
    fn a_job_tokio_starts_itself_names_no_site_after_a_job_from_here() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        let seen = runtime.block_on(async {
            let (open, gate) = std::sync::mpsc::channel::<()>();
            let held = start_blocking(move || gate.recv().unwrap());
            let seen = seen_by(async {
                let mut reading = std::pin::pin!(tokio::fs::metadata("/"));
                assert!(pending_once(reading.as_mut()).await);
                open.send(()).unwrap();
                reading.await.unwrap();
            })
            .await;
            held.await.unwrap();
            seen
        });
        assert_eq!(seen, [None]);
    }

    #[test]
    fn a_panic_in_the_work_reaches_the_caller() {
        let caught = std::panic::catch_unwind(|| block_on(run(|| panic!("in the pool"))));
        let panic = caught.unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"in the pool"));
    }
}
