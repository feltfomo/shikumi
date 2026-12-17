//! stands in for rustc in the bench's comparison toolchain, under Shikumi and under Cargo alike, so
//! one instrument outside rustc times both tools' runs the same way.
//!
//! it runs `rustc.real` beside it with the same arguments and environment. then it writes one line
//! of its own to stderr, `shikumi_bench::rustc_runs::MARK` and the run as JSON, and exits as rustc
//! did.

use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

use shikumi_bench::rustc_runs::RustcRun;

fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into the pointer, which points at a live local,
    // and CLOCK_MONOTONIC exists on every platform the bench runs on.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    debug_assert_eq!(status, 0, "CLOCK_MONOTONIC is always readable");
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

fn ns(time: libc::timeval) -> u64 {
    u64::try_from(time.tv_sec).unwrap_or(0) * 1_000_000_000
        + u64::try_from(time.tv_usec).unwrap_or(0) * 1_000
}

fn main() -> ExitCode {
    let Some(real) = shikumi_bench::rustc_runs::real_rustc(std::env::args_os().next(), || {
        std::env::current_exe().ok()
    }) else {
        eprintln!("rustc-timer: can't find where it runs from");
        return ExitCode::FAILURE;
    };
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let start_ns = monotonic_ns();
    let child = match Command::new(&real).arg0("rustc").args(&args).spawn() {
        Ok(child) => child,
        Err(error) => {
            eprintln!("rustc-timer: running {}: {error}", real.display());
            return ExitCode::FAILURE;
        }
    };
    let pid = libc::pid_t::try_from(child.id()).unwrap_or(libc::pid_t::MAX);
    let mut status: libc::c_int = 0;
    // SAFETY: rusage is plain integers and timevals, for which all zeroes is a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // the child is reaped here rather than by std's `wait`, since only wait4 gives back its CPU;
    // std never waits for a child it's dropped.
    // SAFETY: wait4 writes the status and the rusage into the two pointers, which point at live
    // locals, for the child this process started and hasn't reaped.
    let reaped = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    let wall_ns = monotonic_ns() - start_ns;
    if reaped != pid {
        eprintln!(
            "rustc-timer: waiting for rustc: {}",
            std::io::Error::last_os_error()
        );
        return ExitCode::FAILURE;
    }
    let code = libc::WIFEXITED(status).then(|| libc::WEXITSTATUS(status));
    let run = RustcRun {
        args: args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect(),
        env: std::env::vars_os()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.to_string_lossy().into_owned(),
                )
            })
            .collect(),
        start_ns,
        wall_ns,
        user_ns: ns(usage.ru_utime),
        system_ns: ns(usage.ru_stime),
        code,
    };
    eprintln!("{}", run.line());
    match code {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        // a rustc a signal ended ends this the same way, so the tool above sees what it would
        // have seen of rustc.
        None => {
            let signal = libc::WTERMSIG(status);
            // SAFETY: raise sends a signal to this process. any signal number rustc died of is
            // one the kernel takes.
            unsafe { libc::raise(signal) };
            ExitCode::FAILURE
        }
    }
}
