//! what recording a blocking job's site costs the thread polling it, which is nothing allocated
//! however often the task's waker changes, since that thread is the runtime's. it's a binary of
//! its own because its allocator counts what one thread allocates.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::pin::pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::task::{Context, Wake, Waker};
use std::time::Duration;

thread_local! {
    /// whether this thread's allocations are counted.
    static COUNTED: Cell<bool> = const { Cell::new(false) };
}

/// the allocations counted threads made.
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

struct Counting;

fn allocating() {
    // a thread whose locals are already torn down allocates uncounted rather than panicking.
    if COUNTED.try_with(Cell::get).unwrap_or(false) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: every call goes straight to the system allocator with the caller's own arguments. the
// count is an atomic and the flag a const-initialized thread local, neither of which allocates.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        allocating();
        // SAFETY: the caller's layout is passed on unchanged.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        allocating();
        // SAFETY: the caller's layout is passed on unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the pointer came from this allocator with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        allocating();
        // SAFETY: the pointer came from this allocator with this layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// a task's waker, which reports each wake with the site its thread names then.
struct Task {
    woken: Mutex<mpsc::Sender<Option<(&'static str, u32)>>>,
}

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let site = shikumi_parallel::site().map(|site| (site.file(), site.line()));
        let _ = self.woken.lock().unwrap().send(site);
    }
}

// a task moved between workers, or a future moved between tasks, is polled under a new waker each
// time. the waker the job's wake fires is still the last one, and names the job's site.
#[test]
fn polling_a_recorded_job_under_a_changing_waker_allocates_nothing() {
    const WAKERS: usize = 8;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (open, gate) = mpsc::channel::<()>();
    runtime.block_on(async {
        let started = (file!(), line!() + 1);
        let job = shikumi_parallel::start_blocking(move || gate.recv().unwrap());
        let mut job = pin!(job);
        let (wakers, receivers): (Vec<_>, Vec<_>) = (0..WAKERS)
            .map(|_| {
                let (woken, receiver) = mpsc::channel();
                let task = Arc::new(Task {
                    woken: Mutex::new(woken),
                });
                (Waker::from(task), receiver)
            })
            .unzip();
        // the first poll sets the job's waiter up, and whatever the thread allocates once.
        assert!(
            job.as_mut()
                .poll(&mut Context::from_waker(&wakers[0]))
                .is_pending()
        );
        COUNTED.set(true);
        for _ in 0..4 {
            for waker in &wakers[1..] {
                assert!(
                    job.as_mut()
                        .poll(&mut Context::from_waker(waker))
                        .is_pending()
                );
            }
        }
        COUNTED.set(false);
        let allocated = ALLOCATIONS.load(Ordering::Relaxed);
        assert_eq!(
            allocated, 0,
            "polling a recorded job under a changing waker allocated {allocated} times"
        );
        open.send(()).unwrap();
        let (last, earlier) = receivers.split_last().unwrap();
        let site = last
            .recv_timeout(Duration::from_secs(60))
            .expect("the job's wake didn't reach the last waker it was polled with");
        assert_eq!(site, Some(started));
        assert!(
            earlier.iter().all(|receiver| receiver.try_recv().is_err()),
            "the job's wake reached a waker an earlier poll was given"
        );
        assert!(
            job.as_mut()
                .poll(&mut Context::from_waker(wakers.last().unwrap()))
                .is_ready()
        );
    });
}
