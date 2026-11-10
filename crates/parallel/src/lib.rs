//! the process's one data-parallel pool. waiting, on the daemon's socket, a child process or the
//! disk, stays on the Tokio runtime; Shikumi's own CPU-bound batch work, such as hashing and
//! serializing manifests, runs here instead, across every core the process may use, so it never
//! holds one of the runtime's threads and never runs on one core when the machine has more.
//!
//! the pool is Rayon's global one. Rayon sizes it from `available_parallelism` when it's first
//! used, which respects CPU affinity and cgroup quotas, so the size comes from the machine at run
//! time. [`limit`] lowers it for a user who wants fewer cores used, and has to come first.
//!
//! work that yields a contract, such as a manifest tree's addresses, keeps input order: Rayon's
//! indexed iterators collect in the order they were given, whatever order the work finishes in.

use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

pub use rayon;

/// limits the pool to at most `cores` threads, or to what the machine allows if that's fewer. it
/// works only before the pool's first use, since Rayon builds its global pool once, and says so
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

/// how many threads the pool runs.
pub fn threads() -> usize {
    rayon::current_num_threads()
}

/// starts `work` on the pool and returns a future that waits for it without holding the calling
/// thread, so async code hands its CPU-bound batches here. `work` parallelizes itself with Rayon's
/// iterators. a panic in it carries on in the caller, as it would have if the work had run there.
///
/// the work starts now, not at the future's first poll, so a caller can hand off a batch and go
/// on with its own work while the pool runs it. dropping the future doesn't stop the work: it's
/// CPU-bound and finishes on its own, and its result is dropped.
pub fn run<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = T> + Send + 'static {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    rayon::spawn(move || {
        let _ = sender.send(catch_unwind(AssertUnwindSafe(work)));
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

    #[test]
    fn a_panic_in_the_work_reaches_the_caller() {
        let caught = std::panic::catch_unwind(|| block_on(run(|| panic!("in the pool"))));
        let panic = caught.unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"in the pool"));
    }
}
