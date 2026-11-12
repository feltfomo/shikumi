//! blocking work a drop leaves, such as removing a run's scratch or waiting for a slot's processes
//! to end, where nothing is left to await it.

/// runs `work` on the runtime's blocking pool, off its workers, or here with no runtime, as at
/// exit. a runtime that's shutting down drops blocking work it hasn't started rather than run it
/// (tokio 1.54.1 runtime/blocking/pool.rs, `spawn_blocking` after shutdown), so the work runs from
/// a guard, wherever that's dropped: unstarted, it runs on the thread dropping it. a runtime that's
/// dropped waits for its blocking pool, so the work ends with it either way.
pub fn after_drop(work: impl FnOnce() + Send + 'static) {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(work) = self.0.take() {
                work();
            }
        }
    }
    let guard = Guard(Some(work));
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(move || drop(guard))),
        Err(_) => drop(guard),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // a runtime that's shutting down drops the tasks it still holds, a build's among them, and
    // blocking work a drop then hands it is dropped unstarted; the work still runs, so a slot's
    // view or a build's run directories don't stay behind because their runtime ended first.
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
}
