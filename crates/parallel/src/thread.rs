//! every thread a Shikumi process starts outside its pools. each is named `shikumi-<name>`,
//! carries the call that started it as its site, is counted as started and live for the readers,
//! and is joined by its owner, so none outlives what started it.

use std::panic::{Location, resume_unwind};
use std::sync::atomic::{AtomicU64, Ordering};

use super::Named;

static STARTED: AtomicU64 = AtomicU64::new(0);
static LIVE: AtomicU64 = AtomicU64::new(0);

/// the threads started through this module since the process began, and those running now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    pub started: u64,
    pub live: u64,
}

pub fn counts() -> Counts {
    Counts {
        started: STARTED.load(Ordering::Relaxed),
        live: LIVE.load(Ordering::Relaxed),
    }
}

/// counts a thread as started and live from before its spawn, and as ended when its work has
/// returned or unwound. one whose spawn failed is dropped with its closure, unstarted work and
/// all.
struct Running;

impl Running {
    fn count() -> Self {
        STARTED.fetch_add(1, Ordering::Relaxed);
        LIVE.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// `work` as the body of a thread started at `site`, counted, and named by its site for as long
/// as it runs.
fn body<T>(site: &'static Location<'static>, work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let running = Running::count();
    move || {
        let _running = running;
        let _named = Named::to(site);
        work()
    }
}

/// a thread to start, as [`named`] makes it.
#[derive(Debug, Clone)]
pub struct Spec {
    name: String,
    stack: Option<usize>,
}

/// a thread named `shikumi-<name>`, with the platform's default stack.
pub fn named(name: &str) -> Spec {
    Spec {
        name: format!("shikumi-{name}"),
        stack: None,
    }
}

impl Spec {
    /// the thread's stack, in bytes.
    pub fn stack_size(self, bytes: usize) -> Self {
        Self {
            stack: Some(bytes),
            ..self
        }
    }

    fn builder(self) -> std::thread::Builder {
        let builder = std::thread::Builder::new().name(self.name);
        match self.stack {
            Some(bytes) => builder.stack_size(bytes),
            None => builder,
        }
    }

    /// starts `work` on this thread, for work with a reason not to be on a pool, such as one that
    /// waits on a pipe, a child or a peer for as long as its owner lives. the owner joins it.
    #[track_caller]
    pub fn dedicated<T: Send + 'static>(
        self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<Dedicated<T>> {
        let handle = self.builder().spawn(body(Location::caller(), work))?;
        Ok(Dedicated {
            handle: Some(handle),
        })
    }

    /// starts `work` on this thread inside `scope`, which joins it as the scope ends, as
    /// [`Spec::dedicated`] does outside one.
    #[track_caller]
    pub fn scoped<'scope, 'env, T: Send + 'scope>(
        self,
        scope: Scope<'scope, 'env>,
        work: impl FnOnce() -> T + Send + 'scope,
    ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>> {
        self.builder()
            .spawn_scoped(scope.0, body(Location::caller(), work))
    }
}

/// [`Spec::dedicated`] on a thread [`named`] `name`.
#[track_caller]
pub fn dedicated<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<Dedicated<T>> {
    named(name).dedicated(work)
}

/// a scope [`beside`] opens. the one way to start a thread in it is [`Scope::start`] or
/// [`Spec::scoped`], each named and counted.
#[derive(Debug, Clone, Copy)]
pub struct Scope<'scope, 'env>(&'scope std::thread::Scope<'scope, 'env>);

impl<'scope> Scope<'scope, '_> {
    /// [`Spec::scoped`] on a thread [`named`] `name`.
    #[track_caller]
    pub fn start<T: Send + 'scope>(
        self,
        name: &str,
        work: impl FnOnce() -> T + Send + 'scope,
    ) -> std::io::Result<std::thread::ScopedJoinHandle<'scope, T>> {
        named(name).scoped(self, work)
    }
}

/// runs `work` with a scope its threads may borrow from, every thread started in it joined
/// before this returns, as std's `thread::scope` does, whose threads it starts.
pub fn beside<'env, T>(work: impl for<'scope> FnOnce(Scope<'scope, 'env>) -> T) -> T {
    std::thread::scope(|scope| work(Scope(scope)))
}

/// a thread [`dedicated`] started, which its owner joins.
#[derive(Debug)]
#[must_use = "a dedicated thread is joined by its owner, or as it's dropped"]
pub struct Dedicated<T: Send + 'static> {
    handle: Option<std::thread::JoinHandle<T>>,
}

impl<T: Send + 'static> Dedicated<T> {
    /// waits for the thread and gives back what it returned, its panic resumed here.
    pub fn join(mut self) -> T {
        let handle = self.handle.take().expect("a thread is joined once");
        handle.join().unwrap_or_else(|panic| resume_unwind(panic))
    }

    /// waits for the thread here, whatever thread this is, and gives back what it returned or
    /// its panic, for an owner that decides what a panic means.
    pub fn wait(mut self) -> std::thread::Result<T> {
        let handle = self.handle.take().expect("a thread is joined once");
        handle.join()
    }

    pub fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .is_none_or(std::thread::JoinHandle::is_finished)
    }
}

impl<T: Send + 'static> Drop for Dedicated<T> {
    /// joins the thread. on a thread of a Tokio runtime, a worker among them, the join is handed to
    /// that runtime's blocking pool rather than made here, so no worker waits for the thread, and
    /// the runtime's shutdown waits for it as for any blocking job. its panic ends that job. a
    /// drop made while its owner is already unwinding joins without resuming the thread's panic,
    /// since a second panic then would abort the process.
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        // a thread that drops its own handle, as a committer's last user can inside its own
        // work, can't wait for its own end. it's already on its way out.
        if handle.thread().id() == std::thread::current().id() {
            return;
        }
        let unwinding = std::thread::panicking();
        let join = move || {
            if let Err(panic) = handle.join()
                && !unwinding
            {
                resume_unwind(panic);
            }
        };
        match tokio::runtime::Handle::try_current() {
            // dropping the job's handle lets it run on.
            Ok(_) => drop(crate::start_blocking(join)),
            Err(_) => join(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a dedicated thread is counted while it runs and named as asked, and its join gives back
    // what it returned. one that panics has its panic resumed by `join`.
    #[test]
    fn a_dedicated_thread_is_counted_named_and_joined() {
        let before = counts();
        let (go, gate) = std::sync::mpsc::channel::<()>();
        let thread = dedicated("probe", move || {
            gate.recv().unwrap();
            std::thread::current().name().map(str::to_owned)
        })
        .unwrap();
        let during = counts();
        assert!(during.started > before.started && during.live > before.live);
        go.send(()).unwrap();
        assert_eq!(thread.join().as_deref(), Some("shikumi-probe"));
        let panicked = dedicated("probe", || panic!("the thread's own")).unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| panicked.join()));
        assert!(caught.is_err(), "join didn't resume the thread's panic");
    }

    // a dedicated thread dropped on a runtime worker doesn't hold the worker until the thread
    // ends. the thread waits for word the task sends only after the drop has returned, so a drop
    // that joined on the worker would never return.
    #[test]
    fn dropping_a_dedicated_thread_on_a_worker_doesnt_block_it() {
        let runtime =
            crate::runtime(std::num::NonZeroUsize::new(2).unwrap(), |builder| builder).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let task = runtime.spawn(async move {
            let (go, gate) = std::sync::mpsc::channel::<()>();
            let thread = dedicated("waiting", move || gate.recv().unwrap()).unwrap();
            drop(thread);
            go.send(()).unwrap();
            done.send(()).unwrap();
        });
        assert!(
            finished
                .recv_timeout(std::time::Duration::from_secs(10))
                .is_ok(),
            "the drop on the worker waited for its thread"
        );
        runtime.block_on(task).unwrap();
    }

    // a dedicated thread that panicked, dropped while its owner unwinds from a panic of its own,
    // lets the owner's panic go on rather than aborting the process with a second.
    #[test]
    fn a_drop_while_unwinding_doesnt_resume_the_thread_s_panic() {
        let caught = std::panic::catch_unwind(|| {
            let thread = dedicated("probe", || panic!("the thread's own")).unwrap();
            while !thread.is_finished() {
                std::hint::spin_loop();
            }
            panic!("the owner's");
        });
        let payload = caught.expect_err("the owner's panic was lost");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"the owner's"));
    }
}
