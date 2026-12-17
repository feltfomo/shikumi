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

/// how long the workers run beside the churn: past every forced operation's end.
const RUN: Duration = Duration::from_secs(2);

/// the bytes one poll faults: a buffer past mimalloc's small pages, whose pages the poll touches
/// one by one. mimalloc keeps it in its own segments between polls, so a poll doesn't map it.
const TOUCHED: usize = 1 << 20;

/// what each worker's poll does, over and over until the run ends, yielding after each.
#[derive(Debug, Clone, Copy)]
enum Polls {
    /// allocates and touches a fresh buffer, as a build's polls fault fresh memory.
    Touch,
    /// maps a region and unmaps it, each of which takes the process's memory map for writing
    /// (Linux v7.3.1, mm/util.c, `vm_mmap_pgoff`; mm/vma.c, `__vm_munmap`).
    Map,
}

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

/// the held wait lines of a traced runtime's workers while `churn` runs on a thread of its own.
/// each worker's task allocates and touches a fresh buffer every poll and yields, so a fault that
/// waits for the memory map holds its poll. `first`, where given, is what one worker's first poll
/// does before that. it plants the polls every reading here rests on.
fn held_beside(churn: impl FnOnce() + Send + 'static, first: Option<fn()>) -> Vec<WaitLine> {
    polled_beside(churn, first, Polls::Touch).0
}

/// [`held_beside`] with polls as `polls` says, and each mapping poll that took past the late
/// bound.
fn polled_beside(
    churn: impl FnOnce() + Send + 'static,
    first: Option<fn()>,
    polls: Polls,
) -> (Vec<WaitLine>, Vec<Mapped>) {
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
            for worker in 0..WORKERS {
                let (stop, mapped) = (Arc::clone(&stop), Arc::clone(&mapped));
                tasks.spawn(trace.watched(async move {
                    if let Some(first) = first.filter(|_| worker == 0) {
                        first();
                    }
                    while !stop.load(Ordering::Relaxed) {
                        match polls {
                            Polls::Touch => touch_fresh(),
                            Polls::Map => {
                                if let Some(slow) = map_and_unmap() {
                                    mapped.lock().unwrap().push(slow);
                                }
                            }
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

/// allocates a fresh buffer, touches each of its pages and frees it.
fn touch_fresh() {
    let mut fresh = vec![0u8; TOUCHED];
    for page in fresh.chunks_mut(4096) {
        page[0] = 1;
    }
    std::hint::black_box(&fresh);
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

/// how much a holder of the memory map populates at a time. it's enough that its hold outlasts
/// the late bound every time, and small enough that three tests beside each other hold under a
/// GiB.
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
// switched out waiting, and its held line still spans its map. the line and the map are the ones
// a workspace run's threads-started-and-ended case printed when it failed a check that asked the
// counts for a sleep, so the check meets them every time.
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
    let (held, mapped) = polled_beside(
        || with_the_memory_map_held(threads_started_and_ended),
        None,
        Polls::Map,
    );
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
// it's 64 MiB at a time, past mimalloc's huge-object size, so each is mapped for itself and
// unmapped as it's freed. one thread does it as fast as it can, beside the map's holder and
// workers whose every poll maps and unmaps.
#[test]
fn a_poll_the_memory_map_holds_beside_memory_the_allocator_maps_and_returns_is_a_held_line_spanning_it()
 {
    let (held, mapped) = polled_beside(
        || {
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
        },
        None,
        Polls::Map,
    );
    each_poll_the_lock_held_is_a_held_line_spanning_it(&held, &mapped);
}

// the same mapping and returning, with the thread doing it sharing its CPU with two threads that
// spin there, so it's preempted while it holds the memory map, as a busy machine preempts it.
#[test]
fn a_poll_the_memory_map_holds_beside_a_preempted_thread_mapping_is_a_held_line_spanning_it() {
    let cpu = rustix::thread::sched_getcpu();
    let spinners = Spinners::on(cpu, 2);
    let (held, mapped) = polled_beside(
        move || {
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
        },
        None,
        Polls::Map,
    );
    drop(spinners);
    each_poll_the_lock_held_is_a_held_line_spanning_it(&held, &mapped);
}

/// how long each planted poll holds its worker: four times the late bound.
const PLANTED: Duration = Duration::from_millis(20);

/// the longest held line of `held`, the planted poll's, with what its thread counted.
fn planted(held: &[WaitLine]) -> (u64, shikumi_trace::Usage) {
    let longest = held
        .iter()
        .max_by_key(|wait| wait.ended_ns() - wait.began_ns())
        .unwrap_or_else(|| panic!("the planted poll wasn't a held line: {held:?}"));
    let counts = longest
        .counts()
        .unwrap_or_else(|| panic!("the planted poll's line carries no counts: {longest:?}"));
    assert_eq!(
        counts.since,
        shikumi_trace::CountedSince::Poll,
        "{longest:?}"
    );
    (longest.ended_ns() - longest.began_ns(), counts.usage)
}

// the control the readings above rest on, and what a held line's counts say of a poll that
// waited. one worker's poll blocking its thread 20 ms, with nothing churning, is a held line, and
// its thread counted the wait as a voluntary switch.
#[test]
fn a_poll_that_blocks_its_worker_is_a_held_line_that_counts_its_wait() {
    let (held_ns, usage) = planted(&held_beside(|| {}, Some(|| std::thread::sleep(PLANTED))));
    assert!(
        u128::from(held_ns) >= PLANTED.as_nanos(),
        "held {held_ns} ns"
    );
    assert!(usage.voluntary_switches >= 1, "{usage:?}");
}

/// the worker thread the own-work poll ran on, by its id, so its held line is told from the
/// others'.
static PLANTED_ON: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

// a poll that holds its worker in its own work, spinning on its CPU, waited for nothing. its held
// line counts no voluntary switch. its CPU is shared with seven threads spinning there, as a busy
// machine shares it, so it works `PLANTED` of its own time on the CPU, since the held line's rule
// takes its wait for the CPU off. the memory map is held throughout, so anything the poll did that
// maps memory, a thread's start among them, would switch it out. this thread is pinned, and the
// spinners started, before the runtime, whose workers take the pin from it, so the poll only
// names its thread and spins.
#[test]
fn a_poll_held_by_its_own_work_counts_no_wait() {
    let cpu = rustix::thread::sched_getcpu();
    pin_to(cpu);
    let spinners = Spinners::on(cpu, 7);
    let held = with_the_memory_map_held(|| {
        held_beside(
            || {},
            Some(|| {
                PLANTED_ON.store(
                    shikumi_parallel::sched::thread_id().unwrap_or(0),
                    Ordering::Relaxed,
                );
                let from = thread_cpu();
                while thread_cpu() - from < PLANTED {
                    std::hint::spin_loop();
                }
            }),
        )
    });
    drop(spinners);
    let on = PLANTED_ON.load(Ordering::Relaxed);
    let held: Vec<WaitLine> = held
        .into_iter()
        .filter(|line| line.thread() == Some(on))
        .collect();
    let (held_ns, usage) = planted(&held);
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
    let (_, usage) = planted(&held_beside(
        || {},
        Some(|| {
            let mut fresh = vec![0u8; FAULTED];
            for page in fresh.chunks_mut(4096) {
                page[0] = 1;
            }
            std::hint::black_box(&fresh);
        }),
    ));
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
    fn on(cpu: usize, count: usize) -> Self {
        let spinning = Arc::new(AtomicBool::new(true));
        let threads = (0..count)
            .map(|_| {
                let spinning = Arc::clone(&spinning);
                std::thread::spawn(move || {
                    pin_to(cpu);
                    while spinning.load(Ordering::Relaxed) {
                        std::hint::spin_loop();
                    }
                })
            })
            .collect();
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

// a poll that stamps a step, as every poll of a build's unit task does, and then works its own 3
// ms on a CPU two other threads spin on, takes about three times that on the clock. the rest is
// its wait for the CPU, which the scheduler made, not the poll. less that wait it's under the
// late bound, so it's no held line, whenever its worker's counters were last read.
#[test]
fn a_poll_preempted_on_a_shared_cpu_is_no_held_line() {
    const WORKED: Duration = Duration::from_millis(3);
    let cpu = rustix::thread::sched_getcpu();
    let spinners = Spinners::on(cpu, 2);
    let runtime = shikumi_parallel::runtime(NonZeroUsize::MIN, shikumi_trace::watch_wakes).unwrap();
    let trace = Arc::new(Trace::start());
    let polled = runtime.spawn({
        let trace = Arc::clone(&trace);
        async move {
            let waking = trace.waking();
            let worked = tokio::spawn(trace.watched({
                let trace = Arc::clone(&trace);
                async move {
                    pin_to(cpu);
                    let _stamped = trace.now();
                    let from = thread_cpu();
                    while thread_cpu() - from < WORKED {
                        std::hint::spin_loop();
                    }
                }
            }));
            worked.await.unwrap();
            drop(waking);
        }
    });
    runtime.block_on(polled).unwrap();
    drop(spinners);
    let held: Vec<WaitLine> = trace
        .finish()
        .unwrap()
        .waits
        .into_iter()
        .filter(|wait| wait.kind() == WaitKind::Held)
        .collect();
    assert!(
        held.is_empty(),
        "a poll that worked {WORKED:?} on a shared CPU was a held line: {held:?}"
    );
}
