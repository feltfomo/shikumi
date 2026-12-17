//! the build's runtime, as `shikumi build` makes it, records its workers' parks into the trace of
//! the build it runs, and tells a park a worker blocked in from one it didn't. each test reads
//! the written trace back through the trace's own reader. only Linux counts a thread's voluntary
//! switches, which tell the two apart. elsewhere every wake is "unmeasured".
#![cfg(target_os = "linux")]

use std::sync::{Arc, Condvar, Mutex};
use std::task::Poll;

use shikumi_trace::{Line, Trace, WakeSource, monotonic_ns};

/// one worker, so the thread a test watches is the one the build's future runs on.
const ONE: std::num::NonZeroUsize = std::num::NonZeroUsize::MIN;

/// the trace's wake lines, each as its source and its time on the monotonic clock.
fn wakes(trace: Arc<Trace>) -> Vec<(WakeSource, u64)> {
    let mut bytes = Vec::new();
    Arc::try_unwrap(trace)
        .unwrap()
        .finish()
        .unwrap()
        .write(&mut bytes)
        .unwrap();
    let lines = shikumi_trace::read(std::str::from_utf8(&bytes).unwrap()).unwrap();
    let Some(Line::Header(header)) = lines.first() else {
        panic!("a trace starts with its header: {lines:?}");
    };
    let start = header.started_at_monotonic_ns;
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Wake(wake) => Some((wake.source, start + wake.at_ns)),
            _ => None,
        })
        .collect()
}

// a task waiting on a send from another thread parks the runtime's thread until the send. that park
// blocks, so the thread's coming back is a "woke" between the send and the task going on. the send
// waits for the park hook and then for the thread to sleep, which after the hook is only the park's
// epoll wait, so it never comes before the thread blocks, however long the park takes to start.
#[test]
fn a_park_the_thread_blocks_in_comes_back_as_woke() {
    let parks = Arc::new((Mutex::new(0u64), Condvar::new()));
    let runtime = shikumi_rust::cli::runtime_then(ONE, {
        let parks = Arc::clone(&parks);
        move || {
            *parks.0.lock().unwrap() += 1;
            parks.1.notify_all();
        }
    })
    .unwrap();
    let trace = Arc::new(Trace::start());
    let (sent, received) = shikumi_rust::cli::on_workers(&runtime, {
        let trace = Arc::clone(&trace);
        async move {
            // the build's future runs on the runtime's one worker, this thread.
            let tid = shikumi_parallel::sched::thread_id().expect("the kernel names this thread");
            let _waking = trace.waking();
            let (send, receive) = tokio::sync::oneshot::channel();
            let before = *parks.0.lock().unwrap();
            let parks = Arc::clone(&parks);
            let sender = std::thread::spawn(move || {
                let (count, parked) = &*parks;
                drop(
                    parked
                        .wait_while(count.lock().unwrap(), |n| *n == before)
                        .unwrap(),
                );
                while shikumi_testing::scheduler_state(format!("/proc/self/task/{tid}")) != 'S' {
                    std::thread::yield_now();
                }
                let at = monotonic_ns();
                send.send(()).unwrap();
                at
            });
            receive.await.unwrap();
            let received = monotonic_ns();
            (sender.join().unwrap(), received)
        }
    });
    let wakes = wakes(trace);
    assert!(
        wakes
            .iter()
            .any(|&(source, at)| source == WakeSource::Woke && sent <= at && at <= received),
        "no woke between the send at {sent} ns and the task going on at {received} ns: {wakes:?}"
    );
}

// a park returns at once, without blocking, when the runtime's driver already has an event: here a
// read the future is waiting on has its data written before the runtime parks, so epoll finds it
// ready. each of those parks comes back as "ready", never as "woke", and the reading counts no
// blocked stretch for them.
//
// the rounds run past tokio 1.54.1's `event_interval`, 61 ticks (runtime/builder.rs,
// `new_multi_thread`), so they meet the worker's maintenance, which polls the driver with a zero
// timeout and no hooks (runtime/scheduler/multi_thread/worker.rs, `Context::maintenance`). a round
// whose data that poll finds never parks, and writes no line. that's right, since no park
// happened, and the late rule reads a step's worker and its wait for a CPU from the thread's own
// counters, never from park lines. so most rounds park, and none comes back as "woke" or leaves a
// park unended.
#[test]
fn a_park_that_doesn_t_block_comes_back_as_ready() {
    use std::io::Write;
    let runtime = shikumi_rust::cli::runtime(ONE).unwrap();
    let trace = Arc::new(Trace::start());
    let parks = 200;
    shikumi_rust::cli::on_workers(&runtime, {
        let trace = Arc::clone(&trace);
        async move {
            let _waking = trace.waking();
            let (ours, mut theirs) = std::os::unix::net::UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            let ours = tokio::net::UnixStream::from_std(ours).unwrap();
            let mut buffer = [0; 16];
            for _ in 0..parks {
                std::future::poll_fn(|cx| match ours.poll_read_ready(cx) {
                    Poll::Ready(ready) => Poll::Ready(ready),
                    Poll::Pending => {
                        // the interest is registered, so the data lands before the runtime parks.
                        theirs.write_all(b"x").unwrap();
                        Poll::Pending
                    }
                })
                .await
                .unwrap();
                // read until it would block, which clears the readiness for the next round.
                while ours.try_read(&mut buffer).is_ok() {}
            }
        }
    });
    let wakes = wakes(trace);
    let count = |which: WakeSource| wakes.iter().filter(|(source, _)| *source == which).count();
    assert!(
        count(WakeSource::Ready) > parks / 2,
        "only half of {parks} rounds or fewer parked: {wakes:?}"
    );
    assert_eq!(
        count(WakeSource::Woke),
        0,
        "a park that didn't block came back as woke: {wakes:?}"
    );
    assert_eq!(
        count(WakeSource::Park),
        count(WakeSource::Ready),
        "{wakes:?}"
    );
}
