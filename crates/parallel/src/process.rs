//! starting a program from async code. Tokio's `Command::spawn` is std's spawn on the thread that
//! calls it, which waits there for the child's exec, and its `output` and `status` call it as their
//! futures are made (tokio 1.54.1, `tokio/src/process/mod.rs`, `Command::spawn`, `status` and
//! `output`), so a spawn on one of the runtime's workers holds every task queued there for as long
//! as the exec takes. a command with a hook between fork and exec makes std fork the whole process
//! rather than spawn it (Rust 1.99.0, `library/std/src/sys/process/unix/unix.rs`,
//! `Command::posix_spawn`, which steps aside for a command with closures, and `spawn`), a copy of
//! its page tables that takes milliseconds in a large one. every program a Shikumi process starts
//! from async code is started here instead, on the blocking pool, with the call that started it
//! recorded as every blocking job's is.

use std::future::Future;
use std::io;
use std::process::{ExitStatus, Output, Stdio};

pub use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};

/// whether dropping the child kills it, as Tokio's `kill_on_drop` has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnDrop {
    Kill,
    Leave,
}

/// starts `command` and gives back its child, on the runtime polling the future.
#[track_caller]
pub fn spawn(
    command: std::process::Command,
    on_drop: OnDrop,
) -> impl Future<Output = io::Result<Child>> + Send + 'static {
    let spawning = spawn_after(command, on_drop, || ());
    async move { spawning.await.1 }
}

/// [`spawn`], with `before` run on the thread that spawns, just before the spawn, and what it
/// gives back beside the child: a timer read there starts where one around std's synchronous
/// spawn starts, after any wait for a pool thread.
#[track_caller]
pub fn spawn_after<T: Send + 'static>(
    command: std::process::Command,
    on_drop: OnDrop,
    before: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = (T, io::Result<Child>)> + Send + 'static {
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(on_drop == OnDrop::Kill);
    crate::blocking(move || (before(), command.spawn()))
}

/// runs `command` to its end with its output and errors read, as Tokio's `output` does.
#[track_caller]
pub fn output(
    mut command: std::process::Command,
) -> impl Future<Output = io::Result<Output>> + Send + 'static {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = spawn(command, OnDrop::Leave);
    async move { child.await?.wait_with_output().await }
}

/// runs `command` to its end and gives back how it exited, its pipes closed as Tokio's `status`
/// closes them.
#[track_caller]
pub fn status(
    command: std::process::Command,
) -> impl Future<Output = io::Result<ExitStatus>> + Send + 'static {
    let child = spawn(command, OnDrop::Leave);
    async move {
        let mut child = child.await?;
        drop(child.stdin.take());
        drop(child.stdout.take());
        drop(child.stderr.take());
        child.wait().await
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;

    // the spawn's job names the call that asked for it, through `output` and `spawn` alike, so its
    // wake and its wait in a trace point at the caller's line, not at this file.
    #[test]
    fn a_spawn_s_job_names_the_call_that_asked_for_it() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let asked = Some((file!(), line!() + 1));
            let output = output(std::process::Command::new("true"));
            let seen = crate::tests::seen_by(output).await;
            assert!(
                seen.contains(&asked) && seen.iter().flatten().all(|site| Some(*site) == asked),
                "the spawn's wakes named {seen:?}, not {asked:?}"
            );
        });
    }

    // a reading taken before a spawn is taken on the spawning thread, once a pool thread is free
    // for it, as a timer around std's synchronous spawn starts: with the pool's one thread busy
    // until the spawn has been asked for, the reading comes after the busy job has ended, not
    // before it.
    #[test]
    fn a_reading_before_a_spawn_comes_after_the_wait_for_a_pool_thread() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (started, start) = std::sync::mpsc::channel::<()>();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let busy = crate::start_blocking({
                let ended = Arc::clone(&ended);
                move || {
                    started.send(()).unwrap();
                    released.recv().unwrap();
                    ended.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            });
            start.recv().unwrap();
            let spawning = tokio::spawn({
                let ended = Arc::clone(&ended);
                spawn_after(
                    std::process::Command::new("true"),
                    OnDrop::Leave,
                    move || ended.load(std::sync::atomic::Ordering::SeqCst),
                )
            });
            // the spawn is asked for, and waits for the pool's one thread, before the busy job
            // is let go.
            tokio::task::yield_now().await;
            release.send(()).unwrap();
            let (after_the_wait, child) = spawning.await.unwrap();
            assert!(child.unwrap().wait().await.unwrap().success());
            busy.await.unwrap();
            assert!(
                after_the_wait,
                "the reading was taken before the pool's busy thread was free for the spawn"
            );
        });
    }

    /// how long the planted child waits before its exec.
    const EXEC_AFTER: Duration = Duration::from_millis(300);

    // a child slow to exec holds whatever thread spawns it until the exec, so a spawn started
    // on the runtime's one worker must leave it free: a task queued beside it runs while the
    // spawn is still waiting for the child, which it can only do if the spawn yielded the worker.
    #[test]
    fn a_spawn_leaves_the_worker_that_started_it_free() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut command = std::process::Command::new("true");
            let wait_to_exec = || {
                let wait = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: EXEC_AFTER.as_nanos() as libc::c_long,
                };
                // SAFETY: `wait` is a valid timespec that lives across the call, and a null
                // remainder is allowed.
                unsafe { libc::nanosleep(&wait, std::ptr::null_mut()) };
                Ok(())
            };
            // SAFETY: the hook runs in the child between fork and exec, where only
            // async-signal-safe calls may be made; it makes one, `nanosleep`, and touches no
            // memory the parent shares.
            unsafe { command.pre_exec(wait_to_exec) };
            let started = Instant::now();
            let returned = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let beside = tokio::spawn({
                let returned = Arc::clone(&returned);
                async move { returned.load(std::sync::atomic::Ordering::SeqCst) }
            });
            let status = status(command).await.unwrap();
            returned.store(true, std::sync::atomic::Ordering::SeqCst);
            let spawned = started.elapsed();
            let ran_after_the_spawn = beside.await.unwrap();
            assert!(status.success());
            assert!(spawned >= EXEC_AFTER, "the child execed in {spawned:?}");
            assert!(
                !ran_after_the_spawn,
                "the task beside the spawn first ran once the spawn had returned, held by its \
                 wait for the child's exec"
            );
        });
    }
}
