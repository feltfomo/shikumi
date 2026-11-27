//! keeps the gate alive through the signals that end its Nix, so it still relays Nix's last lines
//! and exits with Nix's status. Ctrl-C, Ctrl-\ and a terminal's hangup reach Nix from the terminal
//! anyway, since it runs in the gate's process group; a SIGTERM aimed at the gate alone is passed
//! on to Nix. the calls are declared here rather than taken from libc, since the gate's entry
//! is built with no dependencies (see `log.rs`'s reader), and the numbers are the same on Linux
//! and macOS.

use std::ffi::c_int;
use std::io;
use std::sync::atomic::{AtomicI32, Ordering};

const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGQUIT: c_int = 3;
const SIGTERM: c_int = 15;

/// `SIG_ERR`, the all-ones handler `signal` returns on failure.
const SIG_ERR: usize = usize::MAX;

/// Nix's pid once it's started, 0 before, -1 once it's reaped.
static CHILD: AtomicI32 = AtomicI32::new(0);

/// a signal that came before Nix started, which Nix couldn't have received, for `started` to send.
static PENDING: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" {
    /// glibc's and macOS's `signal` keep the handler installed and restart an interrupted read.
    fn signal(signum: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: i32, sig: c_int) -> c_int;
}

extern "C" fn on_signal(sig: c_int) {
    let child = CHILD.load(Ordering::SeqCst);
    if child == 0 {
        PENDING.store(sig, Ordering::SeqCst);
    } else if child > 0 && sig == SIGTERM {
        send(child, sig);
    }
}

fn send(pid: i32, sig: c_int) {
    // SAFETY: `kill` reads no memory of this process, and it's async-signal-safe, so a handler may
    // call it.
    unsafe { kill(pid, sig) };
}

/// installed before Nix starts, so no signal falls between; a handler, unlike an ignored signal,
/// goes back to the default in Nix when it execs, so Nix still gets Ctrl-C.
pub(crate) fn install() -> io::Result<()> {
    for sig in [SIGHUP, SIGINT, SIGQUIT, SIGTERM] {
        // SAFETY: `on_signal` only touches atomics and calls `kill`, all async-signal-safe.
        if unsafe { signal(sig, on_signal) } == SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

pub(crate) fn started(pid: u32) {
    let pid = i32::try_from(pid).expect("a pid fits the kernel's pid_t");
    CHILD.store(pid, Ordering::SeqCst);
    let pending = PENDING.swap(0, Ordering::SeqCst);
    if pending != 0 {
        send(pid, pending);
    }
}

/// after Nix is reaped its pid may name another process, so nothing more is sent to it.
pub(crate) fn reaped() {
    CHILD.store(-1, Ordering::SeqCst);
}
