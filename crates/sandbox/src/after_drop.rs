//! runs the blocking work a drop leaves, such as removing a run's scratch or waiting for a slot's
//! processes to end, where nothing is left to await it.

use std::cell::Cell;

thread_local! {
    /// whether this thread runs work a drop left, or work its caller already runs where blocking
    /// is its own job, so a drop inside it does its work here rather than start a job of its own.
    static HERE: Cell<bool> = const { Cell::new(false) };
}

/// runs `work` on the runtime's blocking pool, off its workers. with no runtime, as at exit, or
/// inside work this module already runs, such as a slot's end, it runs here.
///
/// a runtime that's shutting down drops blocking work it hasn't started rather than run it (tokio
/// 1.54.1 runtime/blocking/pool.rs, `spawn_blocking` after shutdown). so the work runs from a
/// guard, and a guard dropped unstarted runs it on the thread dropping it. a runtime that's
/// dropped waits for its blocking pool, so the work ends with it either way. the job is named by
/// the call that left it, not by this one.
#[track_caller]
pub fn after_drop(work: impl FnOnce() + Send + 'static) {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(work) = self.0.take() {
                here(work);
            }
        }
    }
    let guard = Guard(Some(work));
    match tokio::runtime::Handle::try_current() {
        Ok(_) if !HERE.with(Cell::get) => {
            drop(shikumi_parallel::start_blocking(move || drop(guard)));
        }
        _ => drop(guard),
    }
}

/// runs `work` on this thread, with every [`after_drop`] inside it done here too. `work` is
/// already off the runtime's workers. a job for each thing its drops leave would only queue thread
/// starts behind it under the blocking pool's lock.
pub(crate) fn here<R>(work: impl FnOnce() -> R) -> R {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            HERE.with(|here| here.set(self.0));
        }
    }
    let _restore = Restore(HERE.with(|here| here.replace(true)));
    work()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    // a runtime that's shutting down drops the tasks it still holds, a build's among them. it
    // drops blocking work a drop then hands it unstarted. the work still runs, so a slot's view or
    // a build's run directories don't stay behind because their runtime ended first.
    #[test]
    fn work_a_drop_left_runs_even_when_its_runtime_is_shutting_down() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let ran = Arc::new(AtomicBool::new(false));
        {
            let _entered = handle.enter();
            let ran = ran.clone();
            after_drop(move || ran.store(true, Ordering::SeqCst));
        }
        assert!(
            ran.load(Ordering::SeqCst),
            "a runtime shutting down dropped work a drop left without running it"
        );
    }

    // work a drop leaves inside work a drop left, as a slot's view inside its ending, runs in the
    // job already running: a job of its own would start a blocking thread whenever the pool has
    // none idle.
    #[test]
    fn a_drop_inside_work_a_drop_left_runs_in_the_same_job() {
        let starts = Arc::new(AtomicUsize::new(0));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .on_thread_start({
                let starts = starts.clone();
                move || {
                    starts.fetch_add(1, Ordering::SeqCst);
                }
            })
            .build()
            .unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        runtime.block_on(async {
            after_drop(move || {
                let outer = std::thread::current().id();
                after_drop(move || sent.send(std::thread::current().id() == outer).unwrap());
            });
        });
        let same = received
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the inner work ran");
        drop(runtime);
        assert!(
            same,
            "the inner work ran on another thread than its outer job"
        );
        assert_eq!(
            starts.load(Ordering::SeqCst),
            1,
            "the inner work started a blocking thread of its own"
        );
    }
}
