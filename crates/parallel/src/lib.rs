//! starting Shikumi's work off the Tokio runtime's threads, on the data-parallel pool or the
//! runtime's blocking pool, building a runtime whose blocking pool is ready before its first job,
//! and, in [`thread`], every thread a Shikumi process starts outside its pools, and in
//! [`process`], every program it starts from async code.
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
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

pub use rayon;

pub mod batch;
pub mod process;
pub mod sched;
pub mod thread;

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
    read_clock(libc::CLOCK_MONOTONIC)
        .expect("CLOCK_MONOTONIC exists on every platform Shikumi builds for, counting from boot")
}

/// `clock` in nanoseconds, by `clock_gettime`: the error the system gave, or the reading where it
/// doesn't fit, otherwise.
pub(crate) fn read_clock(clock: libc::clockid_t) -> Result<u64, String> {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into the pointer, which points at a live local.
    if unsafe { libc::clock_gettime(clock, &mut now) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    u64::try_from(now.tv_sec)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1_000_000_000))
        .and_then(|ns| ns.checked_add(u64::try_from(now.tv_nsec).ok()?))
        .ok_or_else(|| format!("it gave {}.{:09} s", now.tv_sec, now.tv_nsec))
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

/// the name every thread of a build's runtime takes, workers and blocking threads alike: what a
/// system-wide capture finds it by, its whole name in the kernel's 15 bytes of a thread's name.
pub const RUNTIME_THREAD: &str = "shikumi-runtime";

/// builds a build's runtime: `cores` workers, the cores the process may use as its caller counted
/// them, which steal ready tasks from each other's queues. a task queued behind a worker that's
/// held waits at most for that hold, unless another worker finds it first: Tokio wakes another
/// worker for it only through workers that come back to their queues;
/// `hooks` set on the builder, such as the trace's; and its blocking pool's threads already
/// started, as many again, kept for the runtime's life. the blocking count isn't a cap: a job
/// finding no idle thread past it still starts one, which stays as well. dropping the runtime
/// wakes and ends them all.
pub fn runtime(
    cores: NonZeroUsize,
    hooks: impl FnOnce(&mut tokio::runtime::Builder) -> &mut tokio::runtime::Builder,
) -> std::io::Result<tokio::runtime::Runtime> {
    let cores = cores.get();
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(cores)
        .thread_name(RUNTIME_THREAD)
        .enable_all();
    // the LIFO slot is the one queue work-stealing can't reach, so a task woken into it waits for
    // whatever its worker does next. Tokio's attempt to make it stealable was reverted in 1.52.2,
    // so it stays off until upstream changes that (tokio-rs/tokio#4941); a Tokio bump re-checks it.
    builder.disable_lifo_slot();
    // an idle blocking thread otherwise ends after Tokio's ten-second keep-alive, and the next
    // burst starts it again (tokio 1.54.1, runtime/blocking/pool.rs, `KEEP_ALIVE` and
    // `LockedImpl::run_worker`).
    let runtime = hooks(&mut builder)
        .thread_keep_alive(Duration::MAX)
        .max_blocking_threads(BLOCKING_CAP)
        .build()?;
    // Tokio starts a blocking thread only when a job finds none idle, on the thread spawning the
    // job (the same file, `Spawner::spawn_task` and `LockedImpl::spawn_task`), which during a
    // build is a worker, and has no setting to start them ahead.
    drop(start_blocking_threads(runtime.handle(), cores));
    Ok(runtime)
}

/// the most threads a runtime's blocking pool makes: Tokio's own default (tokio 1.54.1,
/// runtime/builder.rs, `max_blocking_threads`), set on [`runtime`] so it's one number here. past it
/// a job waits in Tokio's queue for a thread rather than making one.
pub const BLOCKING_CAP: usize = 512;

/// makes the current runtime's blocking pool hold `threads` threads, up to [`BLOCKING_CAP`], before
/// the work that needs them, so none of that work's jobs finds no thread idle and makes one, which
/// Tokio does holding the lock every job's start takes. the threads are made from a pool thread,
/// never a worker, and it returns once the job each was made for has run, which no other blocking
/// work can hold up; a thread is idle a moment after its job ends, so a job started in that moment
/// may make one thread more, a thread's cost and never a wait. off a runtime it does nothing.
pub async fn start_ahead(threads: usize) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    // a gate job takes an idle thread before Tokio makes one, so there's one for every thread
    // wanted that isn't busy already: those the pool has idle, then those it makes.
    let metrics = handle.metrics();
    let busy = metrics
        .num_blocking_threads()
        .saturating_sub(metrics.num_idle_blocking_threads());
    let need = threads.min(BLOCKING_CAP).saturating_sub(busy);
    if need == 0 {
        return;
    }
    let spawning = handle.clone();
    let ran = blocking(move || start_blocking_threads(&spawning, need)).await;
    #[cfg(test)]
    if let Some(hook) = AFTER_STARTING.with(|hook| hook.borrow_mut().take()) {
        hook(need);
    }
    ran.all().await;
}

/// how many of the jobs [`start_blocking_threads`] started have run, and a wake for each.
#[derive(Debug)]
struct Ran {
    of: usize,
    count: std::sync::atomic::AtomicUsize,
    told: tokio::sync::Notify,
}

impl Ran {
    fn one(&self) {
        self.count.fetch_add(1, Ordering::AcqRel);
        self.told.notify_waiters();
    }

    /// once every job has run.
    async fn all(&self) {
        loop {
            // armed before the count is read, so a job ending between the two wakes it.
            let told = self.told.notified();
            tokio::pin!(told);
            told.as_mut().enable();
            if self.count.load(Ordering::Acquire) >= self.of {
                return;
            }
            told.await;
        }
    }
}

/// makes the blocking pool start `threads` threads. Tokio makes each one on the spot, inside the
/// spawn that finds no thread idle (tokio 1.54.1, runtime/blocking/pool.rs,
/// `Spawner::spawn_thread`), so they all exist when this returns, though some may not have come up
/// yet. every job waits until all of them are running, each on a thread of its own, so none ends
/// and takes another's job in place of a new thread, and the returned [`Ran`] is done once every
/// thread has come up and run its job. a spawn Tokio queued instead, when the system refused a
/// thread for the moment, would leave the others waiting with no thread to run it, so when fewer
/// threads came than the jobs need, they're let go and run where they can.
fn start_blocking_threads(handle: &tokio::runtime::Handle, threads: usize) -> Arc<Ran> {
    let ran = Arc::new(Ran {
        of: threads,
        count: std::sync::atomic::AtomicUsize::new(0),
        told: tokio::sync::Notify::new(),
    });
    let up = Arc::new(Up::default());
    let metrics = handle.metrics();
    let (before, idle) = (
        metrics.num_blocking_threads(),
        metrics.num_idle_blocking_threads(),
    );
    for _ in 0..threads {
        let (up, ran) = (Arc::clone(&up), Arc::clone(&ran));
        // the handle is let go: the job ends once every job is running, and the runtime joins
        // its thread when it's dropped.
        drop(handle.spawn_blocking(move || {
            up.running(threads);
            ran.one();
        }));
    }
    let made = metrics.num_blocking_threads().saturating_sub(before);
    if made + idle < threads {
        up.let_go();
    }
    ran
}

/// how many of [`start_blocking_threads`]'s jobs are running, and whether they're let go before
/// all are.
#[derive(Debug, Default)]
struct Up {
    state: Mutex<(usize, bool)>,
    changed: std::sync::Condvar,
}

impl Up {
    /// counts this job as running, then waits until `of` are, or they're let go.
    fn running(&self, of: usize) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.0 += 1;
        self.changed.notify_all();
        while state.0 < of && !state.1 {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn let_go(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).1 = true;
        self.changed.notify_all();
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

/// the threads the current runtime's blocking pool has made so far; none off a runtime. [`runtime`]
/// keeps every one for the runtime's life, so the count only grows, and its growth past the threads
/// [`runtime`] starts ahead is the jobs that found none idle and made one, which Tokio does holding
/// the pool's lock every other job's start takes.
pub fn blocking_threads() -> Option<usize> {
    tokio::runtime::Handle::try_current()
        .ok()
        .map(|handle| handle.metrics().num_blocking_threads())
}

/// starts `work` on the current runtime's blocking pool now, for a caller that keeps the handle:
/// to map a failed job its own way, or to let it run on unawaited. it panics outside a runtime,
/// as Tokio's `spawn_blocking` does.
#[track_caller]
pub fn start_blocking<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> Started<R> {
    start(Location::caller(), work)
}

/// [`start_blocking`], naming `site` as the call that started the job: for a caller that takes
/// its own caller's site with `#[track_caller]` and starts the job later, inside a future, where
/// the job's own call site would name only the caller.
pub fn start_blocking_from<R: Send + 'static>(
    site: &'static Location<'static>,
    work: impl FnOnce() -> R + Send + 'static,
) -> Started<R> {
    start(site, work)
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

/// what [`AFTER_STARTING`] runs, given how many threads [`start_ahead`] started.
#[cfg(test)]
type AfterStarting = Box<dyn FnOnce(usize)>;

#[cfg(test)]
thread_local! {
    /// run by [`start_ahead`] on this thread once its threads are started and before it waits for
    /// them, so a test can run other blocking work in between.
    static AFTER_STARTING: RefCell<Option<AfterStarting>> = const { RefCell::new(None) };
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

    // a pool that can't make as many threads as asked for, here one capped at two asked for
    // four, as one the system refuses a thread does: the jobs started on the threads it made are
    // let go rather than waiting for the rest, the queued ones run on those threads after, and
    // `start_ahead` returns once all four have run. the deadline only catches a wait that never
    // ends.
    #[test]
    fn start_ahead_returns_when_the_pool_makes_fewer_threads_than_asked() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let started = tokio::time::timeout(Duration::from_secs(30), start_ahead(4)).await;
            assert!(
                started.is_ok(),
                "start_ahead's jobs waited for threads the pool couldn't make"
            );
        });
    }

    // set-up's wait for the threads it started ends once they've run, whatever other blocking
    // work runs beside it: here, between the start and the wait, other jobs take every idle
    // thread but one fewer than it started, the thread that started them included, and hold them
    // until `start_ahead` has returned. the deadline only catches a wait that never ends.
    #[test]
    fn start_ahead_returns_while_other_blocking_jobs_hold_its_threads() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Arc::new(Mutex::new(released));
        runtime.block_on(async {
            let holding = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            AFTER_STARTING.with(|hook| {
                let holding = Arc::clone(&holding);
                *hook.borrow_mut() = Some(Box::new(move |need| {
                    let metrics = tokio::runtime::Handle::current().metrics();
                    while metrics.num_idle_blocking_threads() < metrics.num_blocking_threads() {
                        std::thread::yield_now();
                    }
                    let take = metrics.num_blocking_threads() + 1 - need;
                    for _ in 0..take {
                        let (holding, released) = (Arc::clone(&holding), Arc::clone(&released));
                        drop(start_blocking(move || {
                            holding.fetch_add(1, Ordering::SeqCst);
                            let _ = released.lock().unwrap().recv();
                        }));
                    }
                    while holding.load(Ordering::SeqCst) < take {
                        std::thread::yield_now();
                    }
                }));
            });
            let started = tokio::time::timeout(Duration::from_secs(30), start_ahead(2)).await;
            drop(release);
            assert!(
                started.is_ok(),
                "start_ahead waited on the idle count, held below it by other blocking jobs"
            );
        });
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
    pub(crate) async fn seen_by<T>(
        future: impl Future<Output = T>,
    ) -> Vec<Option<(&'static str, u32)>> {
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

    // a grant made during a build finds a thread waiting rather than starting one on a worker.
    // every thread the runtime starts runs Tokio's start hook, its workers too, which park while
    // they have no task; the rest are the pool's, started by the runtime's build with no job
    // submitted. once each pool thread has gone back to sleeping in Tokio's wait, a burst of as
    // many jobs, each held until all of them run at once so no thread can take two, starts no
    // more. a thread still between its warm-up job and that wait would make the burst start one
    // for a reason the test isn't about. a thread takes its name only once it first runs, so the
    // names are counted after the hooks, not as the runtime returns. the runtime's threads carry
    // a name of their own, so the count is of them alone whatever other tests run beside it. only
    // Linux lists a process's threads, their states and the futex words they sleep on.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_blocking_pool_s_threads_exist_before_the_first_job() {
        use std::collections::BTreeSet;
        use std::sync::{Barrier, Mutex};

        // at most fifteen bytes, which is what the kernel keeps of a thread's name.
        const NAME: &str = "pool-ahead-test";
        const CORES: NonZeroUsize = NonZeroUsize::new(3).unwrap();

        fn named() -> usize {
            std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
                .filter(|comm| comm.trim_end() == NAME)
                .count()
        }

        fn this_thread() -> String {
            let tid = std::fs::read_link("/proc/thread-self").unwrap();
            tid.file_name().unwrap().to_string_lossy().into_owned()
        }

        let cores = CORES.get();
        let started = Arc::new(Mutex::new(Vec::new()));
        let parked = Arc::new(Mutex::new(BTreeSet::new()));
        let runtime = super::runtime(CORES, |builder| {
            let (started, parked) = (Arc::clone(&started), Arc::clone(&parked));
            builder
                .thread_name(NAME)
                .on_thread_start(move || started.lock().unwrap().push(this_thread()))
                .on_thread_park(move || {
                    parked.lock().unwrap().insert(this_thread());
                })
        })
        .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let workers = parked.lock().unwrap().clone();
            let pool: Vec<String> = started
                .lock()
                .unwrap()
                .iter()
                .filter(|tid| !workers.contains(*tid))
                .cloned()
                .collect();
            let seen: Vec<Seen> = pool.iter().map(|tid| Seen::of(tid)).collect();
            if workers.len() == cores && idle(&seen, cores) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the blocking pool's threads didn't all go back to waiting: {pool:?}"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            named(),
            2 * cores,
            "the runtime's build started other than a worker and one blocking thread per core"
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
            2 * cores,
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
    /// of their own (Rust 1.99.0 and 1.100.0, library/std/src/sys/sync/condvar/futex.rs and
    /// mutex/futex.rs), and the mutex's holder isn't asleep on it, so threads all asleep on one
    /// word are all in the condvar's wait, counted idle.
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

    /// what a runtime's hooks saw of its workers, for a test that holds one worker by a task's
    /// poll and the others from their unpark hooks.
    #[derive(Default)]
    struct Planted {
        /// the workers parked now: their park hook ran and their unpark hook hasn't since.
        parked: std::sync::Mutex<std::collections::HashSet<std::thread::ThreadId>>,
        /// the worker a task holds; once it's set, every other worker is held as it unparks, until
        /// the task queued behind that worker has run.
        holding: std::sync::Mutex<Option<std::thread::ThreadId>>,
        ran: std::sync::Mutex<bool>,
        said: std::sync::Condvar,
        /// each task poll's worker and task, in the order they began.
        polls: std::sync::Mutex<Vec<(std::thread::ThreadId, tokio::task::Id)>>,
    }

    impl Planted {
        fn unparked(&self) {
            let here = std::thread::current().id();
            self.parked.lock().unwrap().remove(&here);
            let holding = *self.holding.lock().unwrap();
            if holding.is_some_and(|holding| holding != here) {
                let ran = self.ran.lock().unwrap();
                let (ran, waited) = self
                    .said
                    .wait_timeout_while(ran, Duration::from_secs(10), |ran| !*ran)
                    .unwrap();
                drop(ran);
                assert!(!waited.timed_out(), "the task behind the hold never ran");
            }
        }
    }

    fn spin(held: Duration) {
        let until = monotonic_ns() + held.as_nanos() as u64;
        while monotonic_ns() < until {
            std::hint::spin_loop();
        }
    }

    // a task queued behind a held worker waits for that hold and no longer. one worker spawns a
    // task into its own queue and then holds itself, while the other is held from its next
    // unpark until that task has run, so nothing else can take the task: it runs on the held
    // worker as the hold ends, the first task that worker polls after the one that held it.
    #[test]
    fn a_task_queued_behind_a_held_worker_waits_no_longer_than_the_hold() {
        let planted = Arc::new(Planted::default());
        let hooked = Arc::clone(&planted);
        let runtime = runtime(NonZeroUsize::new(2).unwrap(), move |builder| {
            let (parking, unparking, polling) = (
                Arc::clone(&hooked),
                Arc::clone(&hooked),
                Arc::clone(&hooked),
            );
            builder
                .on_thread_park(move || {
                    parking
                        .parked
                        .lock()
                        .unwrap()
                        .insert(std::thread::current().id());
                })
                .on_thread_unpark(move || unparking.unparked())
                .on_before_task_poll(move |task| {
                    polling
                        .polls
                        .lock()
                        .unwrap()
                        .push((std::thread::current().id(), task.id()));
                })
        })
        .unwrap();
        let holder = Arc::clone(&planted);
        let holding = runtime.spawn(async move {
            let here = std::thread::current().id();
            while !holder.parked.lock().unwrap().iter().any(|&w| w != here) {
                std::hint::spin_loop();
            }
            *holder.holding.lock().unwrap() = Some(here);
            let ran = Arc::clone(&holder);
            let behind = tokio::spawn(async move {
                *ran.ran.lock().unwrap() = true;
                ran.said.notify_all();
                std::thread::current().id()
            });
            spin(Duration::from_millis(20));
            (here, behind)
        });
        let holder_task = holding.id();
        let (held_worker, behind) = runtime.block_on(holding).unwrap();
        let behind_task = behind.id();
        let ran_on = runtime.block_on(behind).unwrap();
        drop(runtime);
        assert_eq!(
            ran_on, held_worker,
            "the task behind the hold ran elsewhere"
        );
        let on_held: Vec<tokio::task::Id> = planted
            .polls
            .lock()
            .unwrap()
            .iter()
            .filter(|(worker, _)| *worker == held_worker)
            .map(|&(_, task)| task)
            .collect();
        let after = on_held
            .iter()
            .rposition(|&task| task == holder_task)
            .and_then(|at| on_held.get(at + 1));
        assert_eq!(
            after,
            Some(&behind_task),
            "the held worker polled {on_held:?}"
        );
    }

    #[test]
    fn a_panic_in_the_work_reaches_the_caller() {
        let caught = std::panic::catch_unwind(|| block_on(run(|| panic!("in the pool"))));
        let panic = caught.unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"in the pool"));
    }

    // a runtime's blocking pool counts the threads it started ahead, and jobs past those that
    // must all run at once make more, which the count shows; off a runtime there's none to count.
    #[test]
    fn the_blocking_pool_s_threads_count_those_started_ahead_and_each_made_after() {
        assert_eq!(blocking_threads(), None);
        let runtime = super::runtime(NonZeroUsize::MIN, |builder| builder).unwrap();
        let (ahead, after) = runtime.block_on(async {
            let ahead = blocking_threads().unwrap();
            let together = Arc::new(std::sync::Barrier::new(ahead + 2));
            let jobs: Vec<_> = (0..ahead + 2)
                .map(|_| {
                    let together = Arc::clone(&together);
                    tokio::spawn(blocking(move || {
                        together.wait();
                    }))
                })
                .collect();
            for job in jobs {
                job.await.unwrap();
            }
            (ahead, blocking_threads().unwrap())
        });
        assert_eq!(ahead, 1, "the one core's thread started ahead");
        assert!(after >= ahead + 2, "{ahead} ahead, {after} after");
    }
}
