//! what a traced runtime's workers' polls record when something outside them holds them, forced
//! directly. the process's memory map is held while every poll maps and unmaps, and a poll is
//! preempted on a shared CPU. planted polls show what a held line's counts say of a poll that
//! waited, one held by its own work, and one that faulted. the allocator is mimalloc, as
//! Shikumi's binary's is.

// every reading here is Linux's: a thread's own counts, which only Linux keeps, and the call that
// names the CPU a thread is on, which rustix 1.1.6 gives on Linux and DragonFly alone.
#![cfg(target_os = "linux")]

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use shikumi_trace::{Trace, WaitKind, WaitLine};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// the runtime's workers, as many as a build's on a small machine.
const WORKERS: usize = 8;

/// how long the workers run beside the churn.
const RUN: Duration = Duration::from_secs(2);

/// a poll whose map and unmap took past the late bound: the worker's thread, by its kernel id,
/// and when the map began and the unmap ended, in nanoseconds after the trace started.
#[derive(Debug, Clone, Copy)]
struct Mapped {
    thread: u32,
    began_ns: u64,
    ended_ns: u64,
}

/// how much a mapping poll maps: untouched, so the poll's time is the lock's.
const MAPPED: usize = 1 << 20;

/// the held wait lines of a traced runtime's workers while `churn` runs on a thread of its own, and
/// each of their polls that took past the late bound. each worker's task maps a region and unmaps
/// it every poll, each of which takes the process's memory map for writing (Linux v7.3.1,
/// mm/util.c, `vm_mmap_pgoff`; mm/vma.c, `__vm_munmap`), and yields.
fn polled_beside(churn: impl FnOnce() + Send + 'static) -> (Vec<WaitLine>, Vec<Mapped>) {
    let runtime = shikumi_parallel::runtime(
        NonZeroUsize::new(WORKERS).unwrap(),
        shikumi_trace::watch_wakes,
    )
    .unwrap();
    let trace = Arc::new(Trace::start());
    // each held line's counts are its own poll's here, not since its worker woke.
    trace.count_each_poll();
    let mapped = Arc::new(std::sync::Mutex::new(Vec::new()));
    let waking = attached(&runtime, &trace);
    let ran = runtime.spawn({
        let (trace, mapped) = (Arc::clone(&trace), Arc::clone(&mapped));
        async move {
            let stop = Arc::new(AtomicBool::new(false));
            let mut tasks = tokio::task::JoinSet::new();
            for _ in 0..WORKERS {
                let (stop, mapped) = (Arc::clone(&stop), Arc::clone(&mapped));
                tasks.spawn(trace.watched(async move {
                    while !stop.load(Ordering::Relaxed) {
                        if let Some(slow) = map_and_unmap() {
                            mapped.lock().unwrap().push(slow);
                        }
                        tokio::task::yield_now().await;
                    }
                }));
            }
            let churning = shikumi_parallel::thread::dedicated("churn", churn).unwrap();
            shikumi_parallel::sleep(RUN).await;
            stop.store(true, Ordering::Relaxed);
            while tasks.join_next().await.is_some() {}
            drop(churning);
        }
    });
    runtime.block_on(ran).unwrap();
    drop(waking);
    let finished = trace.finish().unwrap();
    let start_ns = finished.header.started_at_monotonic_ns;
    let mapped = std::mem::take(&mut *mapped.lock().unwrap())
        .into_iter()
        .map(|slow: Mapped| Mapped {
            began_ns: slow.began_ns - start_ns,
            ended_ns: slow.ended_ns - start_ns,
            ..slow
        })
        .collect();
    let held = finished
        .waits
        .into_iter()
        .filter(|wait| wait.kind() == WaitKind::Held)
        .collect();
    (held, mapped)
}

/// maps `MAPPED` bytes and unmaps them, and says when, on the monotonic clock, where that took
/// past the late bound. the thread's wait for a CPU across it is taken off first, as a held
/// line's rule takes it off (`shikumi_trace::holding`), since on a loaded machine it's the
/// scheduler's.
fn map_and_unmap() -> Option<Mapped> {
    let before = shikumi_parallel::sched::thread_counters().expect("Linux gives a thread's counts");
    let began_ns = shikumi_trace::monotonic_ns();
    // SAFETY: an anonymous private mapping with no fixed address, checked below.
    let at = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            MAPPED,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(at, libc::MAP_FAILED, "mapping {MAPPED} bytes");
    // SAFETY: `at` is the mapping just made, `MAPPED` bytes long, unmapped once, and nothing
    // refers into it.
    let unmapped = unsafe { libc::munmap(at, MAPPED) };
    assert_eq!(unmapped, 0, "unmapping the mapping");
    let ended_ns = shikumi_trace::monotonic_ns();
    let after = shikumi_parallel::sched::thread_counters().expect("Linux gives a thread's counts");
    let waited_for_a_cpu = after.run_delay_ns.saturating_sub(before.run_delay_ns);
    let held_ns = (ended_ns - began_ns).saturating_sub(waited_for_a_cpu);
    (held_ns > shikumi_trace::SCHEDULING_BOUND_NS).then_some(Mapped {
        thread: after.thread.expect("a thread's own reading names it"),
        began_ns,
        ended_ns,
    })
}

/// the trace's guard, made on a worker in a task of its own before any task a test reads is
/// polled. made inside a poll, it would come after that poll's start, which then couldn't count
/// its own.
fn attached(runtime: &tokio::runtime::Runtime, trace: &Arc<Trace>) -> shikumi_trace::Waking {
    let trace = Arc::clone(trace);
    runtime
        .block_on(runtime.spawn(async move { trace.waking() }))
        .unwrap()
}

/// how much a holder of the memory map populates at a time. it's enough that its hold outlasts the
/// late bound every time, and small enough that the four tests that hold it take a GiB beside each
/// other.
const POPULATED: usize = 256 << 20;

/// `work`, with a thread beside it holding the process's memory map on purpose until it returns.
/// the thread maps `POPULATED` bytes, populates them with `MADV_POPULATE_WRITE`, unmaps them and
/// maps again. the populate faults every page in holding the map for reading (Linux v7.3.1,
/// mm/madvise.c, `madvise_populate`). so a mapping or unmapping meanwhile, a worker's allocation
/// among them, waits for all of it.
fn with_the_memory_map_held<T>(work: impl FnOnce() -> T) -> T {
    let holding = AtomicBool::new(true);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while holding.load(Ordering::Relaxed) {
                // SAFETY: an anonymous private mapping with no fixed address, checked below.
                let at = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        POPULATED,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    )
                };
                assert_ne!(at, libc::MAP_FAILED, "mapping {POPULATED} bytes");
                // SAFETY: `at` is the mapping just made, `POPULATED` bytes long.
                let populated = unsafe { libc::madvise(at, POPULATED, libc::MADV_POPULATE_WRITE) };
                assert_eq!(populated, 0, "populating the mapping");
                // SAFETY: `at` is the mapping just made, unmapped once, and nothing refers into it.
                let unmapped = unsafe { libc::munmap(at, POPULATED) };
                assert_eq!(unmapped, 0, "unmapping the mapping");
            }
        });
        let worked = work();
        holding.store(false, Ordering::Relaxed);
        worked
    })
}

/// checks what the trace promises of a poll the memory map's lock held past the late bound. the
/// holder held at least one, and each is a held line of its worker's, spanning it, with counts
/// from the poll's own start. the counts can't say the poll slept. a writer waiting on a writer
/// that holds the lock on its own CPU spins on its CPU, with no time limit (Linux v7.3.1,
/// kernel/locking/rwsem.c, `rwsem_spin_on_owner` and `rwsem_down_write_slowpath`).
fn each_poll_the_lock_held_is_a_held_line_spanning_it(held: &[WaitLine], mapped: &[Mapped]) {
    assert!(
        !mapped.is_empty(),
        "no poll's map took past the late bound beside the memory map's holder"
    );
    for slow in mapped {
        let line = held
            .iter()
            .find(|wait| {
                wait.thread() == Some(slow.thread)
                    && wait.began_ns() <= slow.began_ns
                    && wait.ended_ns() >= slow.ended_ns
            })
            .unwrap_or_else(|| panic!("a poll the memory map held is no held line: {slow:?}"));
        assert!(
            line.counts()
                .is_some_and(|counts| counts.since == shikumi_trace::CountedSince::Poll),
            "a poll the memory map held is a held line whose counts aren't its poll's: \
             {line:?} for {slow:?}"
        );
    }
}

// a poll the memory map's lock held on its CPU, as a writer waiting on a writer that holds the lock
// on its own CPU spins (Linux v7.3.1, kernel/locking/rwsem.c, `rwsem_spin_on_owner`). it never
// switched out waiting, and its held line still spans its map.
#[test]
fn a_poll_the_memory_map_held_on_its_cpu_is_a_held_line_spanning_its_map() {
    let kept: WaitLine = serde_json::from_value(serde_json::json!({
        "on": "held",
        "site": {"file": "crates/trace/tests/stall.rs", "line": 84},
        "what": null,
        "task": 6,
        "thread": 1_704_122,
        "asked_ns": 380_044_516_u64,
        "began_ns": 380_044_516_u64,
        "ended_ns": 386_641_233_u64,
        "counts": {
            "since": "poll",
            "usage": {
                "minor_faults": 0,
                "major_faults": 0,
                "voluntary_switches": 0,
                "involuntary_switches": 1
            }
        },
        "cpu_wait": {"least_ns": 0, "most_ns": 0},
        "on_cpu": null,
        "within": null
    }))
    .unwrap();
    let map = Mapped {
        thread: 1_704_122,
        began_ns: 380_048_413,
        ended_ns: 386_600_517,
    };
    each_poll_the_lock_held_is_a_held_line_spanning_it(&[kept], &[map]);
}

// threads started and ended as a build's are, each mapping its stack as it starts and unmapping
// it as it ends: a large output's reader thread per output past a chunk, the cache's threads, a
// slot's thread per slot. here up to 300 of them run one after another, beside the map's holder
// and workers whose every poll maps and unmaps.
#[test]
fn a_poll_the_memory_map_holds_beside_threads_started_and_ended_is_a_held_line_spanning_it() {
    let (held, mapped) = polled_beside(|| with_the_memory_map_held(threads_started_and_ended));
    each_poll_the_lock_held_is_a_held_line_spanning_it(&held, &mapped);
}

/// up to 300 threads started and ended one after another for `RUN`, each touching a chunk of its
/// own as a large output's reader thread does.
fn threads_started_and_ended() {
    let until = Instant::now() + RUN;
    let mut started = 0;
    while started < 300 && Instant::now() < until {
        shikumi_parallel::thread::beside(|scope| {
            scope
                .start("output", || {
                    let mut chunk = vec![0u8; shikumi_parallel::POOL_FROM];
                    for page in chunk.chunks_mut(4096) {
                        page[0] = 1;
                    }
                    std::hint::black_box(&chunk);
                })
                .unwrap()
                .join()
                .unwrap();
        });
        started += 1;
    }
}

// the allocator mapping memory and giving it back, as a build's large buffers make it: a NAR's
// reading and a session's reads, from a chunk to many, allocated, written through and freed. here
// it's 64 MiB at a time, past the 16 MiB mimalloc keeps in pages of its own at most
// (libmimalloc-sys 0.1.49, `MI_LARGE_OBJ_SIZE_MAX` in v2's include/mimalloc/types.h), so each is
// mapped for itself and unmapped as it's freed. one thread does it as fast as it can, beside the
// map's holder and workers whose every poll maps and unmaps.
#[test]
fn a_poll_the_memory_map_holds_beside_memory_the_allocator_maps_and_returns_is_a_held_line_spanning_it()
 {
    let (held, mapped) = polled_beside(|| {
        with_the_memory_map_held(|| {
            let until = Instant::now() + RUN;
            while Instant::now() < until {
                let mut large = vec![0u8; 64 << 20];
                for page in large.chunks_mut(4096) {
                    page[0] = 1;
                }
                std::hint::black_box(&large);
            }
        });
    });
    each_poll_the_lock_held_is_a_held_line_spanning_it(&held, &mapped);
}

// the same mapping and returning, with the thread doing it sharing its CPU with two threads that
// spin there, so it's preempted while it holds the memory map, as a busy machine preempts it.
#[test]
fn a_poll_the_memory_map_holds_beside_a_preempted_thread_mapping_is_a_held_line_spanning_it() {
    let cpu = rustix::thread::sched_getcpu();
    let spinners = Spinners::on(cpu, 2);
    let (held, mapped) = polled_beside(move || {
        with_the_memory_map_held(|| {
            pin_to(cpu);
            let until = Instant::now() + RUN;
            while Instant::now() < until {
                let mut large = vec![0u8; 64 << 20];
                for page in large.chunks_mut(4096) {
                    page[0] = 1;
                }
                std::hint::black_box(&large);
                // a thread started and ended maps and unmaps its stack under the same lock.
                std::thread::spawn(move || pin_to(cpu)).join().unwrap();
            }
        });
    });
    drop(spinners);
    each_poll_the_lock_held_is_a_held_line_spanning_it(&held, &mapped);
}

/// how long each planted poll holds its worker: four times the late bound.
const PLANTED: Duration = Duration::from_millis(20);

/// what a run of a planted poll left: every held line, and when the plant itself ran, in
/// nanoseconds after the trace started.
struct Planted {
    held: Vec<WaitLine>,
    began_ns: u64,
    ended_ns: u64,
}

/// runs `plant` as the whole of one poll. a poll of `before` comes ahead of it, and `after` behind
/// it, told how long the plant ran.
///
/// one worker runs them all, so what the thread meets for the first time, such as the counters'
/// file it reads and the runtime's list of yielded tasks, it met in an earlier poll. a `before`
/// that is the plant itself has its code and its stack met too. the task isn't a watched one, whose
/// every long poll the trace also writes a busy line for inside the poll.
fn planted(before: fn(), plant: fn(), after: fn(Duration)) -> Planted {
    let runtime = shikumi_parallel::runtime(NonZeroUsize::MIN, shikumi_trace::watch_wakes).unwrap();
    let trace = Arc::new(Trace::start());
    trace.count_each_poll();
    let waking = attached(&runtime, &trace);
    let polls = runtime.spawn(async move {
        let mut ran = (0, 0);
        for work in [before, plant] {
            tokio::task::yield_now().await;
            let began_ns = shikumi_trace::monotonic_ns();
            work();
            ran = (began_ns, shikumi_trace::monotonic_ns());
        }
        tokio::task::yield_now().await;
        after(Duration::from_nanos(ran.1 - ran.0));
        ran
    });
    let (began_ns, ended_ns) = runtime.block_on(polls).unwrap();
    drop(waking);
    let finished = trace.finish().unwrap();
    let start_ns = finished.header.started_at_monotonic_ns;
    Planted {
        held: finished
            .waits
            .into_iter()
            .filter(|wait| wait.kind() == WaitKind::Held)
            .collect(),
        began_ns: began_ns - start_ns,
        ended_ns: ended_ns - start_ns,
    }
}

impl Planted {
    /// how long the planted poll's held line is, and what its thread counted. the line is the one
    /// that spans the plant, since another poll's can be longer.
    fn counted(&self) -> (u64, shikumi_trace::Usage) {
        let held = &self.held;
        let line = held
            .iter()
            .find(|wait| wait.began_ns() <= self.began_ns && wait.ended_ns() >= self.ended_ns)
            .unwrap_or_else(|| panic!("the planted poll wasn't a held line: {held:?}"));
        let counts = line
            .counts()
            .unwrap_or_else(|| panic!("the planted poll's line carries no counts: {line:?}"));
        assert_eq!(counts.since, shikumi_trace::CountedSince::Poll, "{line:?}");
        (line.ended_ns() - line.began_ns(), counts.usage)
    }
}

// the control the readings above rest on, and what a held line's counts say of a poll that
// waited. a poll that blocks its thread 20 ms, with nothing else running, is a held line, and its
// thread counted the wait as a voluntary switch.
#[test]
fn a_poll_that_blocks_its_worker_is_a_held_line_that_counts_its_wait() {
    let (held_ns, usage) = planted(|| {}, || std::thread::sleep(PLANTED), |_| {}).counted();
    assert!(
        u128::from(held_ns) >= PLANTED.as_nanos(),
        "held {held_ns} ns"
    );
    assert!(usage.voluntary_switches >= 1, "{usage:?}");
}

/// works on this thread's CPU for `PLANTED` of its own time there.
fn work_on_its_cpu() {
    let from = thread_cpu();
    while thread_cpu() - from < PLANTED {
        std::hint::spin_loop();
    }
}

/// maps and unmaps until this thread has been switched out waiting, and for longer than `past`.
fn wait_for_the_memory_map(past: Duration) {
    let (from, switched) = (Instant::now(), voluntary_switches());
    while voluntary_switches() == switched || from.elapsed() <= past {
        map_and_unmap();
    }
}

// a poll that holds its worker in its own work, spinning on its CPU, waited for nothing. its held
// line counts no voluntary switch. its CPU is shared with seven threads spinning there, as a busy
// machine shares it, so it works `PLANTED` of its own time on the CPU, since the held line's rule
// takes its wait for the CPU off. the memory map is held throughout, so anything the poll did that
// maps memory would switch it out. the next poll does that until it has waited, and for longer than
// this one ran, so a count or a line taken from past the plant's own poll fails here every time.
// this thread is pinned, and the spinners started, before the runtime, whose worker takes the pin
// from it.
#[test]
fn a_poll_held_by_its_own_work_counts_no_wait() {
    let cpu = rustix::thread::sched_getcpu();
    pin_to(cpu);
    let spinners = Spinners::on(cpu, 7);
    let planted = with_the_memory_map_held(|| {
        planted(work_on_its_cpu, work_on_its_cpu, wait_for_the_memory_map)
    });
    drop(spinners);
    let (held_ns, usage) = planted.counted();
    assert!(
        u128::from(held_ns) >= PLANTED.as_nanos(),
        "held {held_ns} ns"
    );
    assert_eq!(usage.voluntary_switches, 0, "{usage:?}");
}

// a poll that faults fresh memory for its whole hold counts the faults. here it touches 256 MiB a
// byte a page, which its held line gives as minor faults, at least one for each 2 MiB however the
// kernel pages it.
#[test]
fn a_poll_that_faults_fresh_memory_counts_its_faults() {
    const FAULTED: usize = 256 << 20;
    let touch = || {
        let mut fresh = vec![0u8; FAULTED];
        for page in fresh.chunks_mut(4096) {
            page[0] = 1;
        }
        std::hint::black_box(&fresh);
    };
    let (_, usage) = planted(|| {}, touch, |_| {}).counted();
    assert!(
        usage.minor_faults >= (FAULTED / (2 << 20)) as u64,
        "{usage:?}"
    );
}

/// pins the calling thread to CPU `cpu`.
fn pin_to(cpu: usize) {
    let mut set = rustix::thread::CpuSet::new();
    set.set(cpu);
    rustix::thread::sched_setaffinity(None, &set)
        .unwrap_or_else(|error| panic!("pinning to CPU {cpu}: {error}"));
}

/// threads pinned to one CPU, spinning there until the guard is dropped, which stops and joins
/// them. whatever else runs on that CPU shares it with them.
struct Spinners {
    spinning: Arc<AtomicBool>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Spinners {
    /// returns once every spinner is on its CPU, so whatever runs there next shares it from its
    /// start.
    fn on(cpu: usize, count: usize) -> Self {
        let spinning = Arc::new(AtomicBool::new(true));
        let up = Arc::new(std::sync::Barrier::new(count + 1));
        let threads = (0..count)
            .map(|_| {
                let (spinning, up) = (Arc::clone(&spinning), Arc::clone(&up));
                std::thread::spawn(move || {
                    pin_to(cpu);
                    up.wait();
                    while spinning.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
        up.wait();
        Self { spinning, threads }
    }
}

impl Drop for Spinners {
    fn drop(&mut self) {
        self.spinning.store(false, Ordering::Relaxed);
        for spinner in self.threads.drain(..) {
            let joined = spinner.join();
            // a second panic while this thread unwinds would abort with neither named.
            if !std::thread::panicking() {
                joined.expect("a spinner pins itself and spins, and only a pin can fail");
            }
        }
    }
}

/// this thread's time on a CPU so far, as the kernel counts it.
fn thread_cpu() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into the pointer, a live local of that type.
    let read = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) };
    assert_eq!(read, 0);
    Duration::new(
        u64::try_from(now.tv_sec).unwrap(),
        u32::try_from(now.tv_nsec).unwrap(),
    )
}

/// how often this thread has given its CPU up to wait, as the kernel counts it.
fn voluntary_switches() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes one rusage into the pointer, a live local of that type.
    let read = unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) };
    assert_eq!(read, 0);
    // SAFETY: getrusage returned zero, so it wrote the whole struct.
    let usage = unsafe { usage.assume_init() };
    u64::try_from(usage.ru_nvcsw).unwrap()
}

/// what a poll that worked its own 3 ms and then waited 6 ms for a CPU two other threads spin on
/// left.
struct Waited {
    /// its held line, if it's one.
    line: Option<WaitLine>,
    /// how long it saw itself off its CPU.
    waited: Duration,
}

/// polls once as [`Waited`] says, on a worker whose last reading before the poll is `stale` older
/// than it. the worker sleeps that long, which no counter of its counts. the poll stamps a step
/// first, as every poll of a build's unit task does, which takes a reading inside it.
fn waiting_for_a_shared_cpu(stale: Duration) -> Waited {
    const WORKED: Duration = Duration::from_millis(3);
    const WAITED: Duration = Duration::from_millis(6);
    let cpu = rustix::thread::sched_getcpu();
    let spinners = Spinners::on(cpu, 2);
    let runtime = shikumi_parallel::runtime(NonZeroUsize::MIN, shikumi_trace::watch_wakes).unwrap();
    let trace = Arc::new(Trace::start());
    let polled = runtime.spawn({
        let trace = Arc::clone(&trace);
        async move {
            let waking = trace.waking();
            let _read = trace.now();
            std::thread::sleep(stale);
            let worked = tokio::spawn(trace.watched({
                let trace = Arc::clone(&trace);
                async move {
                    let began_ns = shikumi_trace::monotonic_ns();
                    pin_to(cpu);
                    let _stamped = trace.now();
                    let (began, from) = (Instant::now(), thread_cpu());
                    let waited = loop {
                        let ran = thread_cpu() - from;
                        let waited = began.elapsed().saturating_sub(ran);
                        if ran < WORKED {
                            std::hint::spin_loop();
                        } else if waited < WAITED {
                            std::thread::yield_now();
                        } else {
                            break waited;
                        }
                    };
                    (began_ns, shikumi_trace::monotonic_ns(), waited)
                }
            }));
            let worked = worked.await.unwrap();
            drop(waking);
            worked
        }
    });
    let (began_ns, ended_ns, waited) = runtime.block_on(polled).unwrap();
    drop(spinners);
    let finished = trace.finish().unwrap();
    let start_ns = finished.header.started_at_monotonic_ns;
    let line = finished.waits.into_iter().find(|wait| {
        wait.kind() == WaitKind::Held
            && wait.began_ns() <= began_ns - start_ns
            && wait.ended_ns() >= ended_ns - start_ns
    });
    Waited { line, waited }
}

impl Waited {
    /// checks that the poll's line, if it's one, is one by its own readings. it bounds the poll's
    /// wait for a CPU, which a reading taken inside the poll, or none before it, can't. the least
    /// of that wait leaves the poll past the late bound. the most of it covers what the poll saw,
    /// but for the time interrupts took, which the kernel counts as no wait.
    fn held_only_by_its_readings(&self) {
        let Some(line) = &self.line else {
            return;
        };
        let wait = line
            .cpu_wait()
            .unwrap_or_else(|| panic!("the line's readings don't bracket its poll: {line:?}"));
        let held_ns = line.ended_ns() - line.began_ns();
        assert!(
            held_ns - wait.least_ns() > shikumi_trace::SCHEDULING_BOUND_NS,
            "a poll whose wait for its CPU brings it under the bound was a held line: {line:?}"
        );
        assert!(
            u128::from(wait.most_ns()) >= self.waited.as_nanos() / 2,
            "the poll waited {:?} for its CPU, and its line counts less: {line:?}",
            self.waited
        );
    }
}

// a poll that works 3 ms and waits 6 for its CPU is past the late bound on the clock, and under it
// once its wait is taken off, so it's no held line. where a reading beside the poll loses its CPU
// between its clock and its counters, that time is outside the poll and counted by nothing, so it
// could hide as much of the wait. a busy machine does that now and then, and the poll is a held
// line then, which says so by its own bounds.
#[test]
fn a_poll_s_wait_for_a_shared_cpu_is_taken_off_its_hold() {
    waiting_for_a_shared_cpu(Duration::ZERO).held_only_by_its_readings();
}

// time that passes between the reading before a poll and the poll, counted by nothing, comes off
// what the poll can be shown to have waited. 4 ms of it leave the poll past the bound every time.
#[test]
fn time_no_counter_counted_before_a_poll_leaves_it_a_held_line() {
    let waited = waiting_for_a_shared_cpu(Duration::from_millis(4));
    assert!(
        waited.line.is_some(),
        "the lost time was taken off the poll"
    );
    waited.held_only_by_its_readings();
}

/// makes the calling thread run only where no other thread wants its CPU.
fn run_only_when_idle() {
    let parameters = libc::sched_param { sched_priority: 0 };
    // SAFETY: the call reads one sched_param through the pointer, a live local of that type, and
    // zero names the calling thread. a thread may always lower itself to this policy.
    let set = unsafe { libc::sched_setscheduler(0, libc::SCHED_IDLE, &raw const parameters) };
    assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
}

/// the polls of a finished trace judged past the late bound, or possibly past it, where a poll that
/// worked `worked` on its CPU was then kept off it by other threads from before the trace's end
/// until after it. beside them, what the poll worked in all, by its thread's own clock.
fn finished_over_a_starved_poll(
    worked: Duration,
) -> (Vec<(shikumi_trace::Holding, WaitLine)>, Duration) {
    let cpu = rustix::thread::sched_getcpu();
    // a scheduler may share a CPU evenly whatever a thread's policy, as sched_ext's scx_lavd 1.1.5
    // does, and what the poll is given then is work of its own. so there are enough of them that an
    // even share is a thirty-second.
    let spinners = Spinners::on(cpu, 31);
    let runtime = shikumi_parallel::runtime(NonZeroUsize::MIN, shikumi_trace::watch_wakes).unwrap();
    let trace = Arc::new(Trace::start());
    let waking = attached(&runtime, &trace);
    let stop = Arc::new(AtomicBool::new(false));
    let (starved, worker) = std::sync::mpsc::channel();
    let polled = runtime.spawn({
        let stop = Arc::clone(&stop);
        async move {
            pin_to(cpu);
            let from = thread_cpu();
            while thread_cpu() - from < worked {
                std::hint::spin_loop();
            }
            run_only_when_idle();
            starved
                .send(shikumi_parallel::sched::thread_id().unwrap())
                .unwrap();
            // lowering a thread doesn't take its CPU at once, so it's given up here.
            std::thread::yield_now();
            while !stop.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
            thread_cpu() - from
        }
    });
    let worker = worker.recv().unwrap();
    // the trace ends only once the worker has been off its CPU for 3 ms.
    let counters = || std::fs::read(format!("/proc/self/task/{worker}/schedstat")).unwrap();
    let (mut last, mut since) = (counters(), Instant::now());
    while since.elapsed() < Duration::from_millis(3) {
        std::thread::sleep(Duration::from_micros(200));
        let now = counters();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
    let finished = trace.finish().unwrap();
    stop.store(true, Ordering::Relaxed);
    drop(spinners);
    let worked = runtime.block_on(polled).unwrap();
    drop(waking);
    let held = shikumi_trace::held(&finished.spans, &finished.wakes, &finished.waits)
        .into_iter()
        .map(|held| (held.holding, held.line.clone()))
        .collect();
    (held, worked)
}

// a poll that worked a millisecond and then lost its CPU is still under way, long past the late
// bound, as its trace ends. its wait isn't over, so no counter holds it. the poll fails no build. a
// machine that gave it enough of the CPU meanwhile to pass the bound by its own work starved
// nothing, so that run says nothing and another is set up.
#[test]
fn a_short_poll_kept_off_its_cpu_as_its_trace_ends_fails_no_build() {
    let bound = Duration::from_nanos(shikumi_trace::SCHEDULING_BOUND_NS);
    let held = (0..20)
        .map(|_| finished_over_a_starved_poll(Duration::from_millis(1)))
        .find_map(|(held, worked)| (worked < bound).then_some(held))
        .expect("a poll that shares its CPU with 31 others is starved in one run of 20");
    assert!(
        held.iter().all(|(holding, _)| !holding.fails()),
        "a poll that worked 1 ms failed its build for its wait for a CPU: {held:?}"
    );
}

// a poll past the bound by its own work, starved as the trace ends just the same, is surely past it
// whatever its unfinished wait comes to.
#[test]
fn a_poll_past_the_bound_by_its_own_work_as_its_trace_ends_is_held() {
    let (held, _) = finished_over_a_starved_poll(Duration::from_millis(12));
    assert!(
        matches!(&held[..], [(shikumi_trace::Holding::Past, _)]),
        "a poll that worked 12 ms isn't surely past the bound: {held:?}"
    );
}
