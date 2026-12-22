//! the system calls the slot's processes make, each a safe function over one libc call: those
//! whose failure a setup step reports, and the clock they read. those processes share Shikumi's
//! memory and may only make system calls on what was prepared before they use it, so every
//! argument here is a reference to prepared memory or a plain value, and nothing here allocates. a
//! setup call's failure is its return value. [`errno`] says why, and goes through the report pipe.

use std::ffi::CStr;
use std::os::fd::RawFd;

use super::MountAttr;

pub(super) fn errno() -> i32 {
    // SAFETY: __errno_location takes nothing and returns this thread's errno, which lives as long
    // as the thread.
    let at = unsafe { libc::__errno_location() };
    // SAFETY: `at` is this thread's errno, aligned and always readable.
    unsafe { *at }
}

pub(super) fn set_errno(value: i32) {
    // SAFETY: as in `errno`.
    let at = unsafe { libc::__errno_location() };
    // SAFETY: `at` is this thread's errno, aligned and always writable.
    unsafe { *at = value }
}

fn ok(status: libc::c_int) -> bool {
    status == 0
}

fn pointer(string: Option<&CStr>) -> *const libc::c_char {
    string.map_or(std::ptr::null(), CStr::as_ptr)
}

pub(super) fn unshare(flags: libc::c_int) -> bool {
    // SAFETY: unshare takes no memory.
    ok(unsafe { libc::unshare(flags) })
}

pub(super) fn setns(fd: RawFd, kind: libc::c_int) -> bool {
    // SAFETY: setns takes a descriptor and a flag, no memory.
    ok(unsafe { libc::setns(fd, kind) })
}

pub(super) fn mount(
    source: Option<&CStr>,
    target: &CStr,
    kind: Option<&CStr>,
    flags: libc::c_ulong,
    data: Option<&CStr>,
) -> bool {
    // SAFETY: every string is NUL-terminated or null, which mount takes as absent.
    ok(unsafe {
        libc::mount(
            pointer(source),
            target.as_ptr(),
            pointer(kind),
            flags,
            pointer(data).cast(),
        )
    })
}

/// `clock`'s reading in nanoseconds, with one call. rustix's `clock_gettime` can't stand in: its
/// first call in a process finds the vDSO's function, writing a static and reading the auxiliary
/// vector, perhaps into an allocation or through /proc/self/auxv, and it panics on a failed read,
/// none of which a slot's process may do.
pub(super) fn clock_ns(clock: libc::clockid_t) -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into a live local.
    unsafe { libc::clock_gettime(clock, &mut now) };
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

pub(super) fn umount2(target: &CStr, flags: libc::c_int) -> bool {
    // SAFETY: the target is NUL-terminated.
    ok(unsafe { libc::umount2(target.as_ptr(), flags) })
}

pub(super) fn mkdir(path: &CStr, mode: libc::mode_t) -> bool {
    // SAFETY: the path is NUL-terminated.
    ok(unsafe { libc::mkdir(path.as_ptr(), mode) })
}

pub(super) fn rmdir(path: &CStr) -> bool {
    // SAFETY: the path is NUL-terminated.
    ok(unsafe { libc::rmdir(path.as_ptr()) })
}

pub(super) fn rename(from: &CStr, to: &CStr) -> bool {
    // SAFETY: both paths are NUL-terminated.
    ok(unsafe { libc::rename(from.as_ptr(), to.as_ptr()) })
}

pub(super) fn unlink(path: &CStr) -> bool {
    // SAFETY: the path is NUL-terminated.
    ok(unsafe { libc::unlink(path.as_ptr()) })
}

/// makes a link at `path` that says `text`.
pub(super) fn symlink(text: &CStr, path: &CStr) -> bool {
    // SAFETY: both strings are NUL-terminated.
    ok(unsafe { libc::symlink(text.as_ptr(), path.as_ptr()) })
}

pub(super) fn chdir(path: &CStr) -> bool {
    // SAFETY: the path is NUL-terminated.
    ok(unsafe { libc::chdir(path.as_ptr()) })
}

/// a descriptor for `path`, or -1.
pub(super) fn open(path: &CStr, flags: libc::c_int, mode: libc::mode_t) -> RawFd {
    // SAFETY: the path is NUL-terminated, and the mode is read only with O_CREAT.
    unsafe { libc::open(path.as_ptr(), flags, mode) }
}

/// a descriptor for `path` under `at`, or -1.
pub(super) fn openat(at: RawFd, path: &CStr, flags: libc::c_int, mode: libc::mode_t) -> RawFd {
    // SAFETY: the path is NUL-terminated, and the mode is read only with O_CREAT.
    unsafe { libc::openat(at, path.as_ptr(), flags, mode) }
}

pub(super) fn close(fd: RawFd) -> bool {
    // SAFETY: close takes a descriptor, no memory. its callers close each one once.
    ok(unsafe { libc::close(fd) })
}

/// how much of `bytes` one write took, or -1.
pub(super) fn write(fd: RawFd, bytes: &[u8]) -> isize {
    // SAFETY: the buffer is valid for its length.
    unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) }
}

pub(super) fn pivot_root(new_root: &CStr, put_old: &CStr) -> bool {
    // SAFETY: both paths are NUL-terminated.
    let status =
        unsafe { libc::syscall(libc::SYS_pivot_root, new_root.as_ptr(), put_old.as_ptr()) };
    status == 0
}

pub(super) fn mount_setattr(at: RawFd, path: &CStr, flags: libc::c_int, attr: &MountAttr) -> bool {
    // SAFETY: the path is NUL-terminated, and the attributes are a live struct of the size given.
    let status = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            at,
            path.as_ptr(),
            flags,
            attr as *const MountAttr,
            std::mem::size_of::<MountAttr>(),
        )
    };
    status == 0
}

/// a descriptor for a detached copy of the mount tree at `path`, or -1.
pub(super) fn open_tree(path: &CStr, flags: libc::c_uint) -> RawFd {
    open_tree_at(libc::AT_FDCWD, path, flags)
}

/// [`open_tree`] of `path` under `at`, which an empty path with `AT_EMPTY_PATH` makes `at` itself.
pub(super) fn open_tree_at(at: RawFd, path: &CStr, flags: libc::c_uint) -> RawFd {
    // SAFETY: the path is NUL-terminated.
    let fd = unsafe { libc::syscall(libc::SYS_open_tree, at, path.as_ptr(), flags) };
    fd as RawFd
}

pub(super) fn move_mount(from: RawFd, from_path: &CStr, to: &CStr, flags: libc::c_uint) -> bool {
    // SAFETY: both paths are NUL-terminated.
    let status = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            from,
            from_path.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            flags,
        )
    };
    status == 0
}

/// the wait status of `pid`, a child, once it has ended, waiting through interruptions.
pub(super) fn wait(pid: libc::pid_t) -> Option<libc::c_int> {
    let mut status = 0;
    loop {
        // SAFETY: waitpid writes the status into a live local.
        if unsafe { libc::waitpid(pid, &mut status, 0) } >= 0 {
            return Some(status);
        }
        if errno() != libc::EINTR {
            return None;
        }
    }
}

pub(super) fn set_descriptor_limit(limit: &libc::rlimit) -> bool {
    // SAFETY: setrlimit reads one rlimit, which lives as long as the run.
    ok(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) })
}

pub(super) fn set_file_limit(limit: &libc::rlimit) -> bool {
    // SAFETY: setrlimit reads one rlimit, which lives as long as the run.
    ok(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, limit) })
}

pub(super) fn prctl(option: libc::c_int, value: libc::c_ulong) -> bool {
    // SAFETY: the options this module uses take plain values, no memory.
    ok(unsafe { libc::prctl(option, value, 0, 0, 0) })
}

/// a descriptor naming what's at `path` under `at`, found without following a link at any
/// component of the path, its last included, or -1 (`openat2` with `RESOLVE_NO_SYMLINKS`, Linux
/// 5.6).
pub(super) fn open_beneath(at: RawFd, path: &CStr) -> RawFd {
    // SAFETY: open_how is plain data, and a zeroed one asks for nothing, filled in below.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS;
    // SAFETY: the path is NUL-terminated, and the how is a live struct of the size given.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            at,
            path.as_ptr(),
            &how as *const libc::open_how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    fd as RawFd
}

/// what `fd` holds, read into a stat on the caller's stack, or `None`.
pub(super) fn fstat(fd: RawFd) -> Option<libc::stat> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: fstat writes one stat into the live local.
    let status = unsafe { libc::fstat(fd, stat.as_mut_ptr()) };
    // SAFETY: fstat filled it, and a zeroed stat is a valid one anyway.
    ok(status).then(|| unsafe { stat.assume_init() })
}

/// joins the caller to a new anonymous session keyring, and gives its serial, or -1.
pub(super) fn join_session_keyring() -> libc::c_long {
    /// `keyctl`'s operation for it (`include/uapi/linux/keyctl.h`).
    const KEYCTL_JOIN_SESSION_KEYRING: libc::c_long = 1;
    // SAFETY: a null name asks for an anonymous keyring. nothing else is read.
    unsafe { libc::syscall(libc::SYS_keyctl, KEYCTL_JOIN_SESSION_KEYRING, 0) }
}

pub(super) fn sethostname(name: &[u8]) -> bool {
    // SAFETY: the name is valid for its length.
    ok(unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) })
}

pub(super) fn dup2(from: RawFd, to: RawFd) -> bool {
    // SAFETY: dup2 takes descriptors, no memory.
    unsafe { libc::dup2(from, to) >= 0 }
}

pub(super) fn close_range(first: libc::c_uint, last: libc::c_uint, flags: libc::c_uint) -> bool {
    // SAFETY: close_range takes plain values, and closes or marks only descriptors in the range.
    let status = unsafe { libc::syscall(libc::SYS_close_range, first, last, flags) };
    status == 0
}

/// ends the calling process without running anything of Shikumi's: no atexit handler, no
/// destructor, no flush of a buffer it shares.
pub(super) fn exit(code: libc::c_int) -> ! {
    // SAFETY: _exit takes a plain value and never returns.
    unsafe { libc::_exit(code) }
}

/// sets the calling thread's signal mask to `mask`, and returns the one it replaced.
pub(super) fn set_signal_mask(mask: &libc::sigset_t) -> libc::sigset_t {
    let mut before = empty_signal_set();
    // SAFETY: both sets are live. the new one is read and the old one written.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, mask, &mut before) };
    before
}

pub(super) fn empty_signal_set() -> libc::sigset_t {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();
    // SAFETY: sigemptyset initializes the set it's given, a live local.
    unsafe { libc::sigemptyset(set.as_mut_ptr()) };
    // SAFETY: sigemptyset initialized it, and a zeroed sigset_t is a valid one anyway.
    unsafe { set.assume_init() }
}

pub(super) fn full_signal_set() -> libc::sigset_t {
    let mut set = empty_signal_set();
    // SAFETY: sigfillset fills a live, initialized set.
    unsafe { libc::sigfillset(&mut set) };
    set
}

/// puts every handled signal, and SIGPIPE, back to its default action.
pub(super) fn reset_signal_handlers() {
    for signal in 1..=libc::SIGRTMAX() {
        let mut action = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
        // SAFETY: a null new action only reads the current one into a live local.
        if unsafe { libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) } != 0 {
            continue;
        }
        // SAFETY: sigaction filled the struct, and a zeroed sigaction is a valid one anyway.
        let handler = unsafe { action.assume_init() }.sa_sigaction;
        if (handler != libc::SIG_IGN && handler != libc::SIG_DFL) || signal == libc::SIGPIPE {
            // SAFETY: a zeroed sigaction is a valid one, with no flags and an empty mask.
            let mut default: libc::sigaction = unsafe { std::mem::zeroed() };
            default.sa_sigaction = libc::SIG_DFL;
            // SAFETY: the new action is a live local, and the old one isn't asked for.
            unsafe { libc::sigaction(signal, &default, std::ptr::null_mut()) };
        }
    }
}
