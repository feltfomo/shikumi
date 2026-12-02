//! keeps the gate alive through the signals that end its Nix builds, so it still relays their last
//! lines and exits with their status. Ctrl-C, Ctrl-\ and a terminal's hangup reach every Nix from
//! the terminal anyway, since each runs in the gate's process group; a SIGTERM aimed at the gate
//! alone is passed on to each. once any of them comes, the gate starts no more builds. the calls
//! are declared here rather than taken from libc, since the gate's entry is built with no
//! dependencies (see `log.rs`'s reader), and the numbers are the same on Linux and macOS.

use std::ffi::c_int;
use std::io;
use std::sync::atomic::{AtomicI32, Ordering};

const SIGHUP: c_int = 1;
const SIGINT: c_int = 2;
const SIGQUIT: c_int = 3;
const SIGTERM: c_int = 15;

/// `SIG_ERR`, the all-ones handler `signal` returns on failure.
const SIG_ERR: usize = usize::MAX;

/// the Nix builds running at once: one for the undeclared checks and one per declared check.
const SLOTS: usize = 64;

/// each running Nix's pid, 0 for a free slot. a handler can't allocate, so the set is fixed.
static CHILDREN: [AtomicI32; SLOTS] = [const { AtomicI32::new(0) }; SLOTS];

/// the first signal that came, 0 before any: a SIGTERM is sent to each Nix started after it.
static RECEIVED: AtomicI32 = AtomicI32::new(0);

unsafe extern "C" {
    /// glibc's and macOS's `signal` keep the handler installed and restart an interrupted read.
    fn signal(signum: c_int, handler: extern "C" fn(c_int)) -> usize;
    fn kill(pid: i32, sig: c_int) -> c_int;
}

extern "C" fn on_signal(sig: c_int) {
    let _ = RECEIVED.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
    if sig == SIGTERM {
        for child in &CHILDREN {
            let pid = child.load(Ordering::SeqCst);
            if pid > 0 {
                send(pid, sig);
            }
        }
    }
}

fn send(pid: i32, sig: c_int) {
    // SAFETY: `kill` reads no memory of this process, and it's async-signal-safe, so a handler may
    // call it.
    unsafe { kill(pid, sig) };
}

/// installed before any Nix starts, so no signal falls between; a handler, unlike an ignored
/// signal, goes back to the default in Nix when it execs, so Nix still gets Ctrl-C.
pub(crate) fn install() -> io::Result<()> {
    for sig in [SIGHUP, SIGINT, SIGQUIT, SIGTERM] {
        // SAFETY: `on_signal` only touches atomics and calls `kill`, all async-signal-safe.
        if unsafe { signal(sig, on_signal) } == SIG_ERR {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// whether a signal has come, after which the gate starts no more builds.
pub(crate) fn received() -> bool {
    RECEIVED.load(Ordering::SeqCst) != 0
}

/// records a started Nix, and sends it a signal that came before it could have received one.
pub(crate) fn started(pid: u32) {
    let pid = i32::try_from(pid).expect("a pid fits the kernel's pid_t");
    let held = CHILDREN.iter().any(|slot| {
        slot.compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    });
    assert!(held, "the gate runs at most {SLOTS} Nix builds at once");
    let received = RECEIVED.load(Ordering::SeqCst);
    if received != 0 {
        send(pid, received);
    }
}

/// after a Nix is reaped its pid may name another process, so nothing more is sent to it.
pub(crate) fn reaped(pid: u32) {
    let pid = i32::try_from(pid).expect("a pid fits the kernel's pid_t");
    for slot in &CHILDREN {
        let _ = slot.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}
