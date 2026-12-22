//! the sandbox on Linux, built from unprivileged namespaces in the order bubblewrap 0.11.2 and
//! Bazel 9.3.2's linux-sandbox take them: namespaces, `setgroups` denied, the identity maps, then a
//! private root and `pivot_root`.
//!
//! a slot's process, its namespaces and what a run sees, outlives and ends with are in
//! docs/architecture/sandbox.md. the run namespace is pivoted into the slot's root, a tmpfs the
//! control namespace mounted at the root directory and shares with it. so every mount the control
//! namespace makes under the root reaches the run namespace too, and the host's tree is nowhere in
//! it. [`slot`] works out what a run changes there.
//!
//! a run is the slot's process taking a command, changing the root, and starting the run's first
//! process into the run namespace, in namespaces of the run's own, where it's PID 1. that process
//! maps itself and execs the program.
//!
//! neither process is a fork: each shares its parent's memory, as a `posix_spawn` child does, for
//! the reason at [`spawn_and_wait`]. the slot's process never execs, so it shares Shikumi's memory
//! for its whole life. so the two processes may only make system calls on memory prepared before
//! they use it, through [`sys`] or, in [`Changes`], rustix, and write nothing but their own
//! stacks and the slot's [`Life`].
//!
//! the slot's setup is built when it starts, each run's when the run is sent, and both stay alive
//! until the slot's process has ended. they report back through a pipe with fixed-size messages
//! written in one call each. no signal handler of Shikumi's runs in them. every signal stays
//! blocked, and every handled one is reset before the first can arrive.
//!
//! it needs Linux 5.12 or later, for `mount_setattr` and `close_range`'s close-on-exec flag.

mod slot;
mod sys;

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI32, Ordering};

use rustix::event::{PollFd, PollFlags, Timespec};
use rustix::fs::inotify::{self, WatchFlags};
use rustix::io::Errno;
use tokio::io::AsyncReadExt;

use crate::{Cause, LOG_TAIL, Network, Setup, Watch, WatchLimit};

pub(crate) use slot::{Slot, probe};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// set up and exec the program.
    Run,
    /// set up as a run does, then end there, for [`crate::Sandbox::probe`].
    Probe,
}

/// one message on the slot's report pipe: a tag byte, then a body whose size the tag sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Message {
    /// a step failed: the step and its errno.
    Failed(Setup, i32),
    /// the run's setup finished: when it started and ended.
    Ready(u64, u64),
    /// the program couldn't be executed: the errno `execve` gave.
    ExecFailed(i32),
    /// the run's first process ended: its wait status.
    Exited(libc::c_int),
    /// a bind a program could reach isn't the one the slot made any more, so the slot's state is
    /// unknown. sent before the run's [`Message::Exited`].
    Changed,
    /// the run's output directory isn't the one the slot bound any more. the program removed or
    /// moved it, so what it wrote there isn't in its run directory. sent before the run's
    /// [`Message::Exited`].
    OutputMoved,
    /// the slot's process ran into an inotify limit, so it looked every bind up after the run.
    /// sent before the run's [`Message::Exited`].
    Unwatched(WatchLimit),
}

const FAILED: u8 = 1;
const READY: u8 = 2;
const EXITED: u8 = 3;
const EXEC_FAILED: u8 = 4;
const CHANGED: u8 = 5;
const UNWATCHED: u8 = 6;
const OUTPUT_MOVED: u8 = 7;

/// the longest message, its tag and its body.
const LONGEST: usize = 17;

impl Message {
    /// the size of the body that follows `tag`, or `None` for a tag no message has.
    fn body_size(tag: u8) -> Option<usize> {
        match tag {
            FAILED => Some(5),
            READY => Some(16),
            EXEC_FAILED | EXITED => Some(4),
            CHANGED | OUTPUT_MOVED => Some(0),
            UNWATCHED => Some(1),
            _ => None,
        }
    }

    /// the message as the pipe carries it, in a buffer of its own, since the slot's processes may
    /// not allocate. it gives the buffer and how much of it is the message.
    fn encode(self) -> ([u8; LONGEST], usize) {
        let mut bytes = [0u8; LONGEST];
        let tag = match self {
            Self::Failed(step, errno) => {
                bytes[1] = step.code();
                bytes[2..6].copy_from_slice(&errno.to_le_bytes());
                FAILED
            }
            Self::Ready(start, end) => {
                bytes[1..9].copy_from_slice(&start.to_le_bytes());
                bytes[9..17].copy_from_slice(&end.to_le_bytes());
                READY
            }
            Self::ExecFailed(errno) => {
                bytes[1..5].copy_from_slice(&errno.to_le_bytes());
                EXEC_FAILED
            }
            Self::Exited(status) => {
                bytes[1..5].copy_from_slice(&status.to_le_bytes());
                EXITED
            }
            Self::Changed => CHANGED,
            Self::OutputMoved => OUTPUT_MOVED,
            Self::Unwatched(limit) => {
                bytes[1] = match limit {
                    WatchLimit::Instances => 0,
                    WatchLimit::Watches => 1,
                };
                UNWATCHED
            }
        };
        bytes[0] = tag;
        let size = Self::body_size(tag).expect("every message's tag has a body");
        (bytes, 1 + size)
    }

    /// the message `tag` and its `body` make, or `None` where the body names no step there is.
    fn decode(tag: u8, body: &[u8]) -> Option<Self> {
        let word = |at: usize| i32::from_le_bytes(body[at..at + 4].try_into().expect("four bytes"));
        let long =
            |at: usize| u64::from_le_bytes(body[at..at + 8].try_into().expect("eight bytes"));
        match tag {
            FAILED => Some(Self::Failed(Setup::from_code(body[0])?, word(1))),
            READY => Some(Self::Ready(long(0), long(8))),
            EXEC_FAILED => Some(Self::ExecFailed(word(0))),
            EXITED => Some(Self::Exited(word(0))),
            CHANGED => Some(Self::Changed),
            OUTPUT_MOVED => Some(Self::OutputMoved),
            UNWATCHED => match body[0] {
                0 => Some(Self::Unwatched(WatchLimit::Instances)),
                1 => Some(Self::Unwatched(WatchLimit::Watches)),
                _ => None,
            },
            _ => None,
        }
    }
}

/// each of the two processes' stacks. they hold a few frames of system calls, so this is ample.
const STACK: usize = 128 * 1024;

/// the two processes' stacks, side by side in one reservation that's never initialized, so only
/// the pages their calls reach are ever faulted in.
struct Stacks(Vec<u8>);

impl Stacks {
    fn new() -> Self {
        Self(Vec::with_capacity(2 * STACK))
    }

    /// the top of the stack at `offset`. stacks grow down, from an address the ABI wants aligned
    /// to 16 bytes.
    fn top(&self, offset: usize) -> *mut libc::c_void {
        ((self.0.as_ptr() as usize + offset) & !15) as *mut libc::c_void
    }

    fn slot_top(&self) -> *mut libc::c_void {
        self.top(STACK)
    }

    fn first_top(&self) -> *mut libc::c_void {
        self.top(2 * STACK)
    }
}

/// one bind a run makes, prepared as C strings, with its target as the control namespace sees it.
struct Mount {
    source: CString,
    target: CString,
    /// the target's directories, outermost first, made right before the mount rather than with
    /// the root's, so a target under another bind lands inside that one.
    ancestors: Vec<CString>,
    /// whether the target is a directory, or a file the mount needs created first.
    directory: bool,
    /// made read-only with every mount below it, so a mount inside an input can't be written
    /// through it.
    read_only: bool,
}

/// a bind the slot takes down: its target, whether its mountpoint is a directory, and the name
/// an entry the run adds takes the mountpoint over at, if one does, rather than it being removed.
struct Unmount {
    target: CString,
    directory: bool,
    reuse: Option<CString>,
}

/// a bind whose mountpoint a program could reach through a writable bind above it. `target` is
/// below the slot's root, shared with the slot's record of the bind. `identity` is the device and
/// inode of its source, which looking the target up there finds while the bind is the slot's.
#[derive(Debug, Clone)]
struct Check {
    target: std::sync::Arc<CStr>,
    identity: (u64, u64),
}

/// the binds of a run a program could reach the mountpoints of, and the directories whose
/// entries decide where a lookup of one ends up. the slot's process looks up the entries the run
/// made after it, and every entry only when [`Changes`] heard something, so a run's cost here
/// follows what it bound differently, not its whole closure.
#[derive(Default)]
struct Reach {
    made: Vec<Check>,
    /// every entry the slot has bound, shared with the slot's record of them, which changes it
    /// only between runs.
    entries: std::sync::Arc<Vec<Check>>,
    /// the entries' names, which tell a change in the view to one of them from one to what the
    /// program writes there, shared as `entries` is.
    names: std::sync::Arc<std::collections::HashSet<Box<[u8]>>>,
    /// the names on the way to the view, from the root, which a change to is one on the way to
    /// every entry.
    way: Vec<Box<[u8]>>,
    /// every directory above one of the binds, as the control namespace has it under the root.
    /// the first `watched` are those the slot's process has watched since an earlier run and that
    /// no bind made since has changed. the rest are those this run has it start watching.
    dirs: Vec<std::sync::Arc<CStr>>,
    watched: usize,
    /// whether a directory the slot's process watches isn't among `watched` any more, so it lets
    /// go of every watch and takes `dirs` whole.
    renew: bool,
}

/// the argument `mount_setattr` takes (`struct mount_attr` in Linux 5.12
/// `include/uapi/linux/mount.h`), which the libc crate doesn't define.
#[repr(C)]
struct MountAttr {
    attr_set: u64,
    attr_clr: u64,
    propagation: u64,
    userns_fd: u64,
}

const MOUNT_ATTR_RDONLY: u64 = 0x1;
/// what makes a mount read-only, for the root and for each read-only bind.
const READ_ONLY: MountAttr = MountAttr {
    attr_set: MOUNT_ATTR_RDONLY,
    attr_clr: 0,
    propagation: 0,
    userns_fd: 0,
};
const AT_RECURSIVE: libc::c_int = 0x8000;
/// `open_tree`'s flag for a detached copy of the tree rather than the tree itself (Linux 5.2
/// `include/uapi/linux/mount.h`).
const OPEN_TREE_CLONE: libc::c_uint = 1;
/// `move_mount`'s flag for a source given as a descriptor (Linux 5.2).
const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 0x4;
/// `close_range` marks the descriptors close-on-exec rather than closing them (Linux 5.11).
const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;

const DOT: &CStr = c".";
const EMPTY: &CStr = c"";
const SLASH: &CStr = c"/";
const TMPFS: &CStr = c"tmpfs";
const TMPFS_OPTIONS: &CStr = c"mode=0755";
/// the view's mount flags. nothing reads a view's access times, so it keeps none, which also makes
/// its mount the one a test can refuse by its flags alone.
pub(crate) const VIEW_FLAGS: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOATIME;
const PROC: &CStr = c"/proc";
const MOUNT_NAMESPACE: &CStr = c"/proc/self/ns/mnt";
const SETGROUPS: &CStr = c"/proc/self/setgroups";
const UID_MAP: &CStr = c"/proc/self/uid_map";
const GID_MAP: &CStr = c"/proc/self/gid_map";
/// the same three, relative to `/proc`, for a run's first process, which has no `/proc` of its own
/// and reaches the slot's through a descriptor.
const OWN_SETGROUPS: &CStr = c"self/setgroups";
const OWN_UID_MAP: &CStr = c"self/uid_map";
const OWN_GID_MAP: &CStr = c"self/gid_map";
/// the slot's process's mounts, relative to `/proc`.
const OWN_MOUNTS: &CStr = c"self/mountinfo";

/// NUL-terminated strings and the null-terminated array of pointers to them that `execve` takes.
struct Strings {
    /// owned here, and never moved or changed once the pointers are taken.
    _owned: Vec<CString>,
    pointers: Vec<*const libc::c_char>,
}

// SAFETY: the pointers point into `_owned`'s heap buffers, which move with it and are never
// written, so the whole is as sendable and shareable as the strings themselves.
unsafe impl Send for Strings {}
// SAFETY: as for Send. nothing writes through the pointers.
unsafe impl Sync for Strings {}

impl Strings {
    fn new(owned: Vec<CString>) -> Self {
        let pointers = owned
            .iter()
            .map(|s| s.as_ptr())
            .chain(std::iter::once(std::ptr::null()))
            .collect();
        Self {
            _owned: owned,
            pointers,
        }
    }
}

/// what a test changes about a slot. most fields leave a defence out, so an escape test can show
/// it catches the leak that defence stops. the rest make the slot meet a refusal. only tests make
/// a slot with any.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Leaks {
    /// the run namespace's root stays writable.
    pub(crate) writable_root: bool,
    /// a run's scratch directories are mounted for the slot's first run and kept.
    pub(crate) shared_scratch: bool,
    /// the store view isn't emptied between runs.
    pub(crate) kept_view: bool,
    /// a run shares the slot's PID namespace, so what it starts outlives it.
    pub(crate) shared_pid: bool,
    /// the program runs as root in the slot's user namespace, with its capabilities over the
    /// slot's mounts.
    pub(crate) root_in_slot: bool,
    /// a run shares the slot's IPC namespace.
    pub(crate) shared_ipc: bool,
    /// a run shares the slot's user namespace and session keyring, and with them its keyrings.
    pub(crate) shared_keyrings: bool,
    /// the slot doesn't check, after a run, that the binds a program could reach are its own.
    pub(crate) unchecked_binds: bool,
    /// the slot doesn't check, after a run, that the output's bind is still the one it made.
    pub(crate) unchecked_output: bool,
    /// taking the output's bind down after a run is refused, as a kernel refusing it would.
    pub(crate) refused_output_unmount: bool,
    /// the slot doesn't hear a name change in a directory above a bind it kept.
    pub(crate) unheard_names: bool,
    /// the slot doesn't hear a mount leave its control namespace.
    pub(crate) unheard_mounts: bool,
    /// the slot's process is refused its inotify instance, as at the user's instance limit. it
    /// leaves no defence out. the slot then looks every bind up, and says which limit it met.
    pub(crate) refused_watches: bool,
    /// the slot's process is in its caller's PID namespace, so a run's processes outlive it. a test
    /// that leaves this out drops its slot only once the run's program has exec'd. without the
    /// namespace, nothing keeps a starting first process from outliving the memory it runs on.
    pub(crate) shared_slot_pid: bool,
    /// the slot's process has no death signal, so it outlives the process holding it.
    pub(crate) undying_slot: bool,
}

impl Leaks {
    /// whether a run gets a user namespace of its own, which owns its other namespaces and keeps
    /// its keyrings, and whose maps its first process writes.
    fn own_user_namespace(self) -> bool {
        !self.root_in_slot && !self.shared_keyrings
    }

    /// whether a run's first process joins a session keyring of its own.
    fn own_session_keyring(self) -> bool {
        !self.shared_keyrings
    }

    /// the namespaces a run's first process is cloned into. the network namespace is the slot's,
    /// made once with it, since making and tearing down one per run was most of a run's clone. a
    /// run has no capability over it, since the slot's user namespace owns it and the run's is a
    /// child. so its loopback stays down, and what a run can leave there is a socket, which goes
    /// with the run's processes.
    fn run_namespaces(self) -> libc::c_int {
        let mut namespaces = libc::CLONE_NEWUTS;
        if self.own_user_namespace() {
            namespaces |= libc::CLONE_NEWUSER;
        }
        if !self.shared_ipc {
            namespaces |= libc::CLONE_NEWIPC;
        }
        if !self.shared_pid {
            namespaces |= libc::CLONE_NEWPID;
        }
        namespaces
    }

    /// whether a run mounts its scratch directories fresh. every run does, but in a slot that
    /// keeps them only its first does.
    fn fresh_scratch(self, first_run: bool) -> bool {
        !self.shared_scratch || first_run
    }

    /// whether a run's scratch directories are taken down after it.
    fn scratch_taken_down(self) -> bool {
        !self.shared_scratch
    }

    /// the namespaces the slot's process is cloned into. a network namespace of its own is held by
    /// nothing but its processes, so it goes when the slot's process does.
    fn slot_namespaces(self, network: Network) -> libc::c_int {
        let mut namespaces = libc::CLONE_NEWUSER;
        if !self.shared_slot_pid {
            namespaces |= libc::CLONE_NEWPID;
        }
        match network {
            Network::Own => namespaces | libc::CLONE_NEWNET,
            Network::Callers => namespaces,
        }
    }

    /// the identities the slot's user namespace maps to the caller's: the run's, or root's in a
    /// slot whose program runs as root.
    fn slot_identity(self, uid: u32, gid: u32) -> (u32, u32) {
        if self.root_in_slot {
            (0, 0)
        } else {
            (uid, gid)
        }
    }
}

/// what the slot's process needs for its whole life, built before it starts. the descriptors are
/// [`Descriptors`]', kept open until the process has ended.
struct Prepared {
    /// where the processes report, where commands arrive, and the program's standard input.
    report: RawFd,
    commands: RawFd,
    stdin: RawFd,
    stacks: Stacks,
    root: CString,
    /// the slot's maps, from its user namespace to the caller's.
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
    /// each run's maps, from its own user namespace to the slot's, the same ids on both sides.
    run_uid_map: Vec<u8>,
    run_gid_map: Vec<u8>,
    /// the directories the view is in, under the root, outermost first, the view's own path
    /// there, and the options its tmpfs is mounted with, its bound among them.
    view_dirs: Vec<CString>,
    view: CString,
    view_options: CString,
    network: Network,
    leaks: Leaks,
}

/// one line of a user namespace's map: `inside` there is `outside` in the namespace above.
fn id_map(inside: u32, outside: u32) -> Vec<u8> {
    format!("{inside} {outside} 1\n").into_bytes()
}

/// one run: the changes to the slot's root and the program, built before the run is sent.
struct Run {
    mode: Mode,
    unmounts: Vec<Unmount>,
    /// files that go, and files written, with the directories they need first.
    stale_files: Vec<CString>,
    file_dirs: Vec<CString>,
    files: Vec<(CString, Vec<u8>)>,
    mounts: Vec<Mount>,
    /// the run's own empty directories, each a tmpfs mounted for the run and taken down after it,
    /// after the directories it needs, and the binds made inside them.
    scratch: Vec<(Vec<CString>, CString)>,
    /// whether the scratch directories are mounted fresh for this run, as [`Leaks::fresh_scratch`]
    /// decides.
    fresh_scratch: bool,
    scratch_mounts: Vec<Mount>,
    /// where the view goes in the run's scratch, for a slot whose view lies in one of the run's
    /// scratch directories.
    view_in_scratch: Option<InScratch>,
    output: Option<Output>,
    /// the links standing for inputs that are links, each after the directories it needs, its
    /// target and what it says, made once every mount is.
    links: Vec<(Vec<CString>, CString, CString)>,
    /// the binds a program could reach, checked once the run's processes are gone.
    reach: Reach,
    hostname: Vec<u8>,
    cwd: CString,
    program: CString,
    argv: Strings,
    envp: Strings,
    /// the limit on open descriptors the program starts with, when Shikumi raised its own.
    descriptor_limit: Option<libc::rlimit>,
    /// see [`Spec::file_bytes`].
    file_limit: Option<libc::rlimit>,
    /// when each of [`crate::SETUP_STEPS`] ended, written by the slot's process, which shares
    /// this memory, with a store each, so with no allocation and no lock.
    stamps: [std::sync::atomic::AtomicU64; crate::SETUP_STEPS.len()],
    /// the slot's process's CPU time across its unmounts, written as `stamps` are.
    unmounts_cpu_ns: std::sync::atomic::AtomicU64,
}

/// where a run's scratch shows the slot's view: its target, as the control namespace has it, and
/// the directories it needs there first.
struct InScratch {
    ancestors: Vec<CString>,
    target: CString,
}

/// a run's output directory: its source on the host, its target in the view as the control
/// namespace has it, and the check that it's still the slot's bind there after the run.
struct Output {
    source: CString,
    target: CString,
    check: Check,
}

impl Run {
    /// execs the program with its arguments and environment. it returns only if that failed.
    fn exec(&self) {
        // SAFETY: the program is NUL-terminated, and both arrays are [`Strings`]: null-terminated
        // arrays of pointers to NUL-terminated strings, alive as long as the run is.
        unsafe {
            libc::execve(
                self.program.as_ptr(),
                self.argv.pointers.as_ptr(),
                self.envp.pointers.as_ptr(),
            )
        };
    }
}

fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a sandbox path holds a NUL"))
}

/// the descriptors the slot's process is given: the report pipe's writing end, its end of the
/// command socket, and the programs' standard input.
struct Descriptors {
    _report: OwnedFd,
    _commands: OwnedFd,
    _stdin: OwnedFd,
}

/// the monotonic clock, the one a trace times its spans on.
fn now_ns() -> u64 {
    sys::clock_ns(libc::CLOCK_MONOTONIC)
}

/// writes one message in one call, which a pipe keeps whole below `PIPE_BUF`.
fn say(fd: RawFd, message: Message) {
    let (bytes, size) = message.encode();
    sys::write(fd, &bytes[..size]);
}

/// reports a failed step and ends the process without running anything of the parent's.
fn fail(p: &Prepared, step: Setup) -> ! {
    say(p.report, Message::Failed(step, sys::errno()));
    sys::exit(127)
}

/// writes a whole buffer to the file at `path` under `at`, opened with `flags`, with system calls
/// only.
fn write_file(at: RawFd, path: &CStr, bytes: &[u8], flags: libc::c_int) -> bool {
    let fd = sys::openat(at, path, flags | libc::O_CLOEXEC, 0o644);
    if fd < 0 {
        return false;
    }
    let mut written = 0;
    while written < bytes.len() {
        let n = sys::write(fd, &bytes[written..]);
        if n <= 0 {
            sys::close(fd);
            return false;
        }
        written += n as usize;
    }
    sys::close(fd)
}

/// closes every descriptor above the standard three but `keep`, so the slot's process holds
/// nothing Shikumi waits on, such as the end of a run's log pipe it got with Shikumi's
/// descriptors, which would keep that run's reader waiting until the slot ended. the probe has
/// checked for a kernel with `close_range`, so a failure here ends the slot rather than leaving
/// descriptors open.
fn close_all_but(p: &Prepared, mut keep: [RawFd; 2]) {
    keep.sort_unstable();
    let [low, high] = keep;
    let ranges = [
        (3, low - 1),
        (low + 1, high - 1),
        (high + 1, libc::c_int::MAX),
    ];
    for (first, last) in ranges {
        if first <= last && !sys::close_range(first as libc::c_uint, last as libc::c_uint, 0) {
            fail(p, Setup::Descriptors);
        }
    }
}

/// opens a namespace or directory for the slot's own use, never the program's.
fn open_own(p: &Prepared, path: &CStr, flags: libc::c_int, step: Setup) -> RawFd {
    let fd = sys::open(path, flags | libc::O_CLOEXEC, 0);
    if fd < 0 {
        fail(p, step);
    }
    fd
}

/// what the slot's process holds between runs: its two mount namespaces, the control
/// namespace's `/proc` and the slot's root as the control namespace has it, each a descriptor.
struct Held {
    control: RawFd,
    run: RawFd,
    proc: RawFd,
    root: RawFd,
    /// the view's mount, which a run whose scratch hides it takes a copy of into the scratch.
    view: RawFd,
}

/// what tells the slot's process, after a run, that a lookup of a bind it kept may end somewhere
/// else than before the run. a lookup walks names and crosses mounts, so it hears both:
///
/// - `names`, an inotify instance watching every directory above such a bind for an entry moved
///   out, moved in or removed, and for the directory itself moved or removed. a rename, an
///   unlink or a rmdir reports to the inode of the directory it changes, whatever mount or
///   namespace it came through (Linux 5.12 and 7.3 fs/namei.c, `vfs_rename`, `vfs_unlink` and
///   `vfs_rmdir`, each calling `fsnotify_move` or `fsnotify_unlink` and `fsnotify_rmdir`, which
///   7.3 reaches through `d_delete_notify`). an event the kernel couldn't queue, for want of
///   room or memory, leaves an overflow event in its place (fs/notify/inotify/inotify_fsnotify.c,
///   `inotify_handle_inode_event`), and any event at all counts here.
/// - `mounts`, the control namespace's `mountinfo`, which polls as changed once a mount has
///   left the namespace (fs/namespace.c, `umount_tree` calling `__touch_mnt_namespace`;
///   fs/proc_namespace.c, `mounts_poll`). a mountpoint removed from any namespace takes its
///   mounts out of every one that way (`__detach_mounts`). the poll compares the low 32 bits of
///   a counter every mount change on the machine moves, so alone it could be wound back to
///   where it stood. a program can only take a kept bind's mount away by removing its
///   mountpoint's name, which `names` hears.
///
/// neither says what changed, only that the binds have to be looked up again. it lives on the
/// slot's process's stack, the one memory that process may write. a failure of its calls only
/// decides what's looked up, so no setup step reports it. they go through rustix, whose raw
/// system calls report failure in their return and leave errno alone. that process shares errno
/// with the thread it was cloned from.
struct Changes {
    /// none before the first run, and while no instance could be made.
    names: Option<OwnedFd>,
    /// none where `/proc` has no such file.
    mounts: Option<OwnedFd>,
    /// whether every directory of the last run's [`Reach`] is watched. while one isn't, every
    /// bind is looked up after every run, and the next run takes the watches whole again.
    whole: bool,
    /// the inotify limit taking the watches up last ran into, which every run it holds for
    /// reports.
    limit: Option<WatchLimit>,
}

/// what a watch on a directory reports. the directory has to be one, reached without following
/// a link at its name.
const WATCHED: WatchFlags = WatchFlags::MOVED_FROM
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MOVE_SELF)
    .union(WatchFlags::DELETE_SELF)
    .union(WatchFlags::ONLYDIR)
    .union(WatchFlags::DONT_FOLLOW);

impl Changes {
    /// opened in the control namespace, whose mounts `mountinfo` then follows wherever the
    /// process goes. the first run makes the inotify instance.
    fn open(proc: RawFd) -> Self {
        let mounts = sys::openat(proc, OWN_MOUNTS, libc::O_RDONLY | libc::O_CLOEXEC, 0);
        Self {
            names: None,
            // SAFETY: a descriptor openat just returned is open, and nothing else owns it.
            mounts: (mounts >= 0).then(|| unsafe { OwnedFd::from_raw_fd(mounts) }),
            whole: false,
            limit: None,
        }
    }

    /// watches each of `dirs`, and says whether every one is watched.
    fn watch(&mut self, dirs: &[std::sync::Arc<CStr>]) -> bool {
        let (Some(names), Some(_)) = (&self.names, &self.mounts) else {
            return false;
        };
        for dir in dirs {
            if let Err(error) = inotify::add_watch(names, &**dir, WATCHED) {
                self.limit = (error == Errno::NOSPC).then_some(WatchLimit::Watches);
                return false;
            }
        }
        self.limit = None;
        true
    }

    /// takes up a run's directories once its binds are made, then forgets what the slot's own
    /// changes and Shikumi's emptying of the view made it hear, so only what happens from here
    /// to the run's end is left to hear.
    fn follow(&mut self, reach: &Reach, leaks: Leaks) {
        let dirs = if reach.renew || !self.whole {
            // the old instance goes first, so the slot never holds two against the user's limit.
            self.names = None;
            self.limit = None;
            // a run with nothing to watch makes no instance, so it can't run into the limit.
            if !reach.dirs.is_empty() {
                let made = if leaks.refused_watches {
                    Err(Errno::MFILE)
                } else {
                    inotify::init(inotify::CreateFlags::NONBLOCK | inotify::CreateFlags::CLOEXEC)
                };
                match made {
                    Ok(names) => self.names = Some(names),
                    Err(error) => {
                        self.limit = (error == Errno::MFILE).then_some(WatchLimit::Instances);
                    }
                }
            }
            &reach.dirs[..]
        } else {
            &reach.dirs[reach.watched..]
        };
        self.whole = self.watch(dirs);
        let mut events = [0u8; EVENTS];
        while let Some(names) = &self.names {
            match rustix::io::read(names, &mut events) {
                Ok(read) if read > 0 => {}
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                Ok(_) | Err(_) => {
                    self.whole = false;
                    break;
                }
            }
        }
        // a poll also takes the event in: `mounts_poll` keeps the namespace's count as of each
        // poll (Linux 5.12 and 7.3 fs/proc_namespace.c), so this one forgets the slot's own mount
        // changes.
        self.whole &= self.mounts.as_ref().and_then(exceptional).is_some();
    }

    /// whether a change to `reach`'s entries was heard since the run's directories were taken
    /// up, or could have gone unheard. what the program does to its own files in the view, such
    /// as writing its output there, is heard too, and isn't one. only an event naming an entry or
    /// a name on the way to the view counts, or one that says a watch or events were lost. it
    /// stops reading at the first that counts, and leaves the rest for the next run to forget.
    fn heard(&self, reach: &Reach, leaks: Leaks) -> bool {
        let names = || {
            let Some(names) = &self.names else {
                return true;
            };
            let mut events = [std::mem::MaybeUninit::uninit(); EVENTS];
            let mut reader = inotify::Reader::new(names, &mut events);
            loop {
                match reader.next() {
                    Err(Errno::AGAIN) => return false,
                    Err(Errno::INTR) => {}
                    Ok(event) => {
                        let name = event.file_name().map_or(&[][..], CStr::to_bytes);
                        if counts(event.events(), name, reach) {
                            return true;
                        }
                    }
                    Err(_) => return true,
                }
            }
        };
        let mounts = || self.mounts.as_ref().and_then(exceptional) != Some(false);
        !self.whole || (!leaks.unheard_names && names()) || (!leaks.unheard_mounts && mounts())
    }

    /// watches a run's directories again, after a run that changed something there and left
    /// every bind where it was. a directory the program put in another's place isn't watched
    /// yet. every bind was just looked up without following a link, so each path names the
    /// directory a lookup goes through.
    fn renew(&mut self, reach: &Reach) {
        self.whole = self.watch(&reach.dirs);
    }
}

/// whether `fd` has anything but ordinary data to report right now, without waiting, or `None`
/// if it couldn't be asked.
fn exceptional(fd: &OwnedFd) -> Option<bool> {
    let mut asked = [PollFd::new(fd, PollFlags::PRI)];
    let now = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    rustix::event::poll(&mut asked, Some(&now))
        .ok()
        .map(|_| !asked[0].revents().is_empty())
}

/// whether an event with `flags`, about `name` in a watched directory or about the directory
/// itself where `name` is empty, counts as a change to `reach`'s entries: one naming an entry, or a
/// name on the way to the view, one on a watched directory itself, or one saying events or a watch
/// were lost.
fn counts(flags: inotify::ReadFlags, name: &[u8], reach: &Reach) -> bool {
    use inotify::ReadFlags;
    let lost = ReadFlags::QUEUE_OVERFLOW
        | ReadFlags::IGNORED
        | ReadFlags::UNMOUNT
        | ReadFlags::MOVE_SELF
        | ReadFlags::DELETE_SELF;
    flags.intersects(lost)
        || name.is_empty()
        || reach.names.contains(name)
        || reach.way.iter().any(|on| **on == *name)
}

/// room for one read of the watch's events. one event with the longest name is well under it
/// (`struct inotify_event`, 16 bytes, then a name of up to `NAME_MAX` and its NUL, in Linux 5.12
/// and 7.3 include/uapi/linux/inotify.h).
const EVENTS: usize = 4096;

/// the slot's process, from its start in [`spawn_and_wait`] to its own end. it maps its user
/// namespace, makes the slot's mount namespaces and root, then runs each command it's sent until
/// the command socket closes. it runs only system calls on what was prepared, and never returns or
/// execs.
fn enter(p: &Prepared) -> ! {
    close_all_but(p, [p.report, p.commands]);
    if !sys::unshare(libc::CLONE_NEWNS) {
        fail(p, Setup::Unshare);
    }
    if !write_file(libc::AT_FDCWD, SETGROUPS, b"deny\n", libc::O_WRONLY) {
        fail(p, Setup::Groups);
    }
    if !write_file(libc::AT_FDCWD, UID_MAP, &p.uid_map, libc::O_WRONLY) {
        fail(p, Setup::UserMap);
    }
    if !write_file(libc::AT_FDCWD, GID_MAP, &p.gid_map, libc::O_WRONLY) {
        fail(p, Setup::GroupMap);
    }
    if !sys::mount(None, SLASH, None, libc::MS_REC | libc::MS_PRIVATE, None) {
        fail(p, Setup::PrivateMounts);
    }
    // the root holds the binds and nothing else. it has no `/proc`, since the program needs none
    // to compile, and mounting one is refused under container runtimes that mask parts of the
    // host's, which would make the sandbox unavailable there for nothing. it's the one mount the
    // two namespaces share, so a mount the control namespace makes in it reaches the run
    // namespace, and nothing else does.
    let tmpfs_flags = libc::MS_NOSUID | libc::MS_NODEV;
    if !sys::mount(
        Some(TMPFS),
        &p.root,
        Some(TMPFS),
        tmpfs_flags,
        Some(TMPFS_OPTIONS),
    ) || !sys::mount(None, &p.root, None, libc::MS_SHARED, None)
    {
        fail(p, Setup::Root);
    }
    let control = open_own(p, MOUNT_NAMESPACE, libc::O_RDONLY, Setup::Switch);
    let proc = open_own(p, PROC, libc::O_PATH | libc::O_DIRECTORY, Setup::Switch);
    let root = open_own(p, &p.root, libc::O_PATH | libc::O_DIRECTORY, Setup::Root);
    if !sys::unshare(libc::CLONE_NEWNS) {
        fail(p, Setup::Unshare);
    }
    let run = open_own(p, MOUNT_NAMESPACE, libc::O_RDONLY, Setup::Switch);
    // the run namespace's root takes the control namespace's mounts and gives none back, and
    // `pivot_root` refuses a shared one (Linux 5.12 fs/namespace.c, `pivot_root`).
    if !sys::mount(None, &p.root, None, libc::MS_SLAVE, None) {
        fail(p, Setup::Root);
    }
    if !sys::chdir(&p.root) || !sys::pivot_root(DOT, DOT) {
        fail(p, Setup::Pivot);
    }
    // the host's tree, now stacked on the root, is detached. every mount in it is private, made
    // so with the control namespace's before the copy, so its unmount reaches no other namespace.
    // the one shared mount was the root, which the pivot took out of it.
    if !sys::umount2(DOT, libc::MNT_DETACH) {
        fail(p, Setup::Pivot);
    }
    // read-only in the run namespace alone, where nothing but the control namespace's mounts
    // change it. a program that could write the root could leave a file for the next run.
    if !p.leaks.writable_root && !sys::mount_setattr(libc::AT_FDCWD, DOT, 0, &READ_ONLY) {
        fail(p, Setup::ReadOnlyRoot);
    }
    if !sys::setns(control, libc::CLONE_NEWNS) {
        fail(p, Setup::Switch);
    }
    let view = view(p);
    let held = Held {
        control,
        run,
        proc,
        root,
        view,
    };
    let mut changes = Changes::open(proc);
    loop {
        let (pointer, log) = receive(p);
        // SAFETY: the run a command names stays alive until this process has ended, held by the
        // thread waiting for it, and nothing writes it once it's sent.
        let run = unsafe { &*(pointer as *const Run) };
        apply(p, run, &held, &mut changes, log);
    }
}

/// mounts the slot's view, in the control namespace, under the root both namespaces share, so it
/// reaches the run namespace as every bind does. it hands Shikumi a descriptor of a detached copy
/// of it on the command socket. the copy is the same tmpfs without the binds the slot makes in it,
/// so Shikumi sees its entries' mountpoints as the empty directories and files they are. the copy
/// keeps the tmpfs alive until Shikumi lets go of it.
fn view(p: &Prepared) -> RawFd {
    make_dirs(p, &p.view_dirs);
    if !sys::mkdir(&p.view, 0o755) && sys::errno() != libc::EEXIST {
        fail(p, Setup::View);
    }
    if !sys::mount(
        Some(TMPFS),
        &p.view,
        Some(TMPFS),
        VIEW_FLAGS,
        Some(&p.view_options),
    ) {
        fail(p, Setup::View);
    }
    let copy = sys::open_tree(&p.view, OPEN_TREE_CLONE | libc::O_CLOEXEC as libc::c_uint);
    if copy < 0 {
        fail(p, Setup::View);
    }
    if let Err(error) = hand_over(p.commands, copy) {
        sys::set_errno(error.raw_os_error());
        fail(p, Setup::View);
    }
    sys::close(copy);
    open_own(p, &p.view, libc::O_PATH | libc::O_DIRECTORY, Setup::View)
}

/// sends `fd` on the command socket, in one message whose one byte says nothing. rustix builds
/// the message on this process's stack, as `receive_view` reads it on the other end.
fn hand_over(commands: RawFd, fd: RawFd) -> Result<(), Errno> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    // SAFETY: the slot's process holds the command socket open for its whole life.
    let commands = unsafe { BorrowedFd::borrow_raw(commands) };
    // SAFETY: the caller holds `fd` open until this returns.
    let descriptors = [unsafe { BorrowedFd::borrow_raw(fd) }];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !control.push(SendAncillaryMessage::ScmRights(&descriptors)) {
        return Err(Errno::NOBUFS);
    }
    loop {
        let byte = [0u8];
        match rustix::net::sendmsg(
            commands,
            &[io::IoSlice::new(&byte)],
            &mut control,
            SendFlags::NOSIGNAL,
        ) {
            Ok(1) => return Ok(()),
            Ok(_) => return Err(Errno::MSGSIZE),
            Err(Errno::INTR) => {}
            Err(error) => return Err(error),
        }
    }
}

/// the descriptor of the view a slot's process sent on its command socket, or `None` where the
/// process ended first, as one whose setup failed does, which closes the socket. it blocks.
fn receive_view(commands: &OwnedFd) -> io::Result<Option<OwnedFd>> {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags};
    let mut byte = [0u8; 1];
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let received = loop {
        match rustix::net::recvmsg(
            commands,
            &mut [std::io::IoSliceMut::new(&mut byte)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Err(Errno::INTR) => {}
            other => break other?,
        }
    };
    if received.bytes == 0 {
        return Ok(None);
    }
    let mut handed = None;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            for fd in fds {
                handed.get_or_insert(fd);
            }
        }
    }
    handed
        .map(Some)
        .ok_or_else(|| io::Error::other("the slot's process sent its view without a descriptor"))
}

/// the next command: the address of the run it sends, and the descriptor the run's program writes
/// its output to. a command socket that's closed ends the slot.
fn receive(p: &Prepared) -> (usize, RawFd) {
    let mut pointer = [0u8; 8];
    // room for one descriptor's control message, aligned as `cmsghdr` wants.
    let mut control = [0u64; 4];
    let mut io = libc::iovec {
        iov_base: pointer.as_mut_ptr().cast(),
        iov_len: pointer.len(),
    };
    // SAFETY: msghdr is plain data, and a zeroed one is a valid empty message, filled in below.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &mut io;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = std::mem::size_of_val(&control) as _;
    let received = loop {
        // SAFETY: every buffer the message names is a live local of the size it gives.
        let n = unsafe { libc::recvmsg(p.commands, &mut message, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 || sys::errno() != libc::EINTR {
            break n;
        }
    };
    if received == 0 {
        sys::exit(0);
    }
    // SAFETY: the message names its control buffer, a live local the macro reads within.
    let header = unsafe { libc::CMSG_FIRSTHDR(&message) };
    if received != 8 || header.is_null() {
        fail(p, Setup::Descriptors);
    }
    // SAFETY: the header isn't null, so it's the first one in the control buffer recvmsg filled,
    // which is a live local. it's read whole without assuming the buffer's alignment.
    let header_read = unsafe { std::ptr::read_unaligned(header) };
    let (level, kind) = (header_read.cmsg_level, header_read.cmsg_type);
    if level != libc::SOL_SOCKET || kind != libc::SCM_RIGHTS {
        fail(p, Setup::Descriptors);
    }
    // SAFETY: the header is in the control buffer, and its data follows it there.
    let data = unsafe { libc::CMSG_DATA(header) };
    // SAFETY: an SCM_RIGHTS message carries a descriptor at its data, which needn't be aligned.
    let log = unsafe { std::ptr::read_unaligned(data as *const RawFd) };
    (usize::from_le_bytes(pointer), log)
}

/// makes the directories `dirs`, and any that's there already is fine.
fn make_dirs(p: &Prepared, dirs: &[CString]) {
    for dir in dirs {
        if !sys::mkdir(dir, 0o755) && sys::errno() != libc::EEXIST {
            fail(p, Setup::Directory);
        }
    }
}

/// makes one bind, in the control namespace, under the root both namespaces share. a read-only
/// bind is made read-only as a detached copy, before it's attached. a mount's flags are its own,
/// so ones set once it's attached would never reach the copy the run namespace gets.
fn bind(p: &Prepared, mount: &Mount) {
    make_dirs(p, &mount.ancestors);
    let made = if mount.directory {
        sys::mkdir(&mount.target, 0o755) || sys::errno() == libc::EEXIST
    } else {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC;
        let fd = sys::open(&mount.target, flags, 0o644);
        fd >= 0 && sys::close(fd)
    };
    if !made {
        fail(p, Setup::Bind);
    }
    if !mount.read_only {
        let flags = libc::MS_BIND | libc::MS_REC;
        if !sys::mount(
            Some(mount.source.as_c_str()),
            &mount.target,
            None,
            flags,
            None,
        ) {
            fail(p, Setup::Bind);
        }
        return;
    }
    let clone = OPEN_TREE_CLONE | AT_RECURSIVE as libc::c_uint | libc::O_CLOEXEC as libc::c_uint;
    let tree = sys::open_tree(&mount.source, clone);
    if tree < 0 {
        fail(p, Setup::Bind);
    }
    // read-only through every mount below too. a remount would reach only the top one. adding a
    // restriction needs none of the flags the host's mounts are locked with.
    let whole_tree = libc::AT_EMPTY_PATH | AT_RECURSIVE;
    if !sys::mount_setattr(tree, EMPTY, whole_tree, &READ_ONLY) {
        fail(p, Setup::Remount);
    }
    if !sys::move_mount(tree, EMPTY, &mount.target, MOVE_MOUNT_F_EMPTY_PATH) {
        fail(p, Setup::Bind);
    }
    sys::close(tree);
}

/// one run, in the slot's process. it changes the root to the run's, starts the run's first
/// process in the run namespace and waits for it. then it checks the binds a program could reach,
/// takes the scratch down and reports the run's end. a step that fails ends the slot, whose state
/// is then unknown.
fn apply(p: &Prepared, run: &Run, held: &Held, changes: &mut Changes, log: RawFd) {
    let start = now_ns();
    let stamp =
        |step: usize| run.stamps[step].store(now_ns(), std::sync::atomic::Ordering::Relaxed);
    let cpu = sys::clock_ns(libc::CLOCK_THREAD_CPUTIME_ID);
    for unmount in &run.unmounts {
        if !sys::umount2(&unmount.target, libc::MNT_DETACH) {
            fail(p, Setup::Unmount);
        }
        let removed = match &unmount.reuse {
            Some(to) => sys::rename(&unmount.target, to),
            None if unmount.directory => sys::rmdir(&unmount.target),
            None => sys::unlink(&unmount.target),
        };
        // a mountpoint another bind is stacked on stays until that one goes too, and the entry
        // that would have taken it over makes its own.
        if !removed && sys::errno() != libc::ENOENT && sys::errno() != libc::EBUSY {
            fail(p, Setup::Unmount);
        }
    }
    run.unmounts_cpu_ns.store(
        sys::clock_ns(libc::CLOCK_THREAD_CPUTIME_ID).saturating_sub(cpu),
        std::sync::atomic::Ordering::Relaxed,
    );
    stamp(0);
    for file in &run.stale_files {
        if !sys::unlink(file) && sys::errno() != libc::ENOENT {
            fail(p, Setup::File);
        }
    }
    stamp(1);
    make_dirs(p, &run.file_dirs);
    for (path, contents) in &run.files {
        let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC;
        if !write_file(libc::AT_FDCWD, path, contents, flags) {
            fail(p, Setup::File);
        }
    }
    stamp(2);
    for mount in &run.mounts {
        bind(p, mount);
    }
    stamp(3);
    if let Some(output) = &run.output {
        // the view's own mount, so it lands in the view, and in its copy in a scratch with it.
        if !sys::mkdir(&output.target, 0o755) && sys::errno() != libc::EEXIST {
            fail(p, Setup::Bind);
        }
        if !sys::mount(
            Some(&output.source),
            &output.target,
            None,
            libc::MS_BIND,
            None,
        ) {
            fail(p, Setup::Bind);
        }
    }
    stamp(4);
    for (ancestors, dir) in run.scratch.iter().filter(|_| run.fresh_scratch) {
        make_dirs(p, ancestors);
        if !sys::mkdir(dir, 0o755) && sys::errno() != libc::EEXIST {
            fail(p, Setup::Scratch);
        }
        let flags = libc::MS_NOSUID | libc::MS_NODEV;
        if !sys::mount(Some(TMPFS), dir, Some(TMPFS), flags, Some(TMPFS_OPTIONS)) {
            fail(p, Setup::Scratch);
        }
    }
    stamp(5);
    // a view in a scratch directory is hidden by the scratch made fresh for the run, so the run
    // gets a copy of it, entries and all, in the scratch, which goes with the scratch.
    if let Some(InScratch { ancestors, target }) =
        run.view_in_scratch.as_ref().filter(|_| run.fresh_scratch)
    {
        make_dirs(p, ancestors);
        if !sys::mkdir(target, 0o755) && sys::errno() != libc::EEXIST {
            fail(p, Setup::View);
        }
        let clone =
            OPEN_TREE_CLONE | AT_RECURSIVE as libc::c_uint | libc::O_CLOEXEC as libc::c_uint;
        let flags = clone | libc::AT_EMPTY_PATH as libc::c_uint;
        let copy = sys::open_tree_at(held.view, EMPTY, flags);
        if copy < 0 || !sys::move_mount(copy, EMPTY, target, MOVE_MOUNT_F_EMPTY_PATH) {
            fail(p, Setup::View);
        }
        sys::close(copy);
    }
    stamp(6);
    for mount in &run.scratch_mounts {
        bind(p, mount);
    }
    stamp(7);
    for (ancestors, target, text) in &run.links {
        make_dirs(p, ancestors);
        if !sys::unlink(target) && sys::errno() != libc::ENOENT {
            fail(p, Setup::Link);
        }
        if !sys::symlink(text, target) {
            fail(p, Setup::Link);
        }
    }
    stamp(8);
    changes.follow(&run.reach, p.leaks);
    stamp(9);
    let first = First {
        p,
        run,
        proc: held.proc,
        log,
        start,
    };
    // the first process starts in the run namespace, whose root it then has. the slot's process
    // goes back to the control namespace, where every host path still resolves.
    if !sys::setns(held.run, libc::CLONE_NEWNS) {
        fail(p, Setup::Switch);
    }
    // CLONE_VFORK holds this process until the first one has exec'd or ended, so nothing writes
    // the memory they share meanwhile but the first process, on its own stack. killed meanwhile,
    // this process can't be reaped before the first one has ended. it's the init of the PID
    // namespace the first one is in, and the kernel reaps an init only once every process in its
    // namespace is gone (Linux 5.12 kernel/pid_namespace.c, `zap_pid_ns_processes`).
    let flags = libc::CLONE_VM | libc::CLONE_VFORK | p.leaks.run_namespaces() | libc::SIGCHLD;
    // SAFETY: the first process runs `first_process` on the upper of the prepared stacks, which
    // nothing else uses, with `first`, a live local this process doesn't touch until the clone
    // returns, which CLONE_VFORK holds until the first one has exec'd or ended.
    let pid = unsafe {
        libc::clone(
            first_process,
            p.stacks.first_top(),
            flags,
            &first as *const First as *mut libc::c_void,
        )
    };
    let cloned = sys::errno();
    if !sys::setns(held.control, libc::CLONE_NEWNS) {
        fail(p, Setup::Switch);
    }
    if pid < 0 {
        sys::set_errno(cloned);
        fail(p, Setup::RunNamespaces);
    }
    sys::close(log);
    let Some(status) = sys::wait(pid) else {
        fail(p, Setup::FirstProcess);
    };
    // the first process was PID 1 of its namespace, so everything it started is gone, and nothing
    // holds the scratch or changes a bind any more. the output and the scratch come down after the
    // mounts are listened to, since their unmounts are changes to them.
    let heard = changes.heard(&run.reach, p.leaks);
    if let Some(output) = &run.output {
        take_down(p, held, output);
    }
    let taken_down = p.leaks.scratch_taken_down();
    for (_, dir) in run.scratch.iter().rev().filter(|_| taken_down) {
        if !sys::umount2(dir, libc::MNT_DETACH) {
            fail(p, Setup::Scratch);
        }
    }
    let kept = run.reach.entries.iter().filter(|_| heard);
    if run
        .reach
        .made
        .iter()
        .chain(kept)
        .any(|check| !intact(held.root, check))
    {
        say(p.report, Message::Changed);
    } else if heard {
        changes.renew(&run.reach);
    }
    if let Some(limit) = changes.limit {
        say(p.report, Message::Unwatched(limit));
    }
    say(p.report, Message::Exited(status));
}

/// checks a run's output is still the slot's bind of its directory, whatever was heard, since its
/// program can make the output's name anything it likes, and takes the bind down if it is. one
/// that isn't is somewhere in the view, under a name the slot never made, so the slot says so, and
/// Shikumi ends the slot's namespaces, the bind with them.
///
/// both come before a run's scratch goes. a view in a scratch is a copy `open_tree` made of the
/// view, and the copy keeps the view's peer group (Linux 7.3 fs/namespace.c, `clone_mnt` given
/// neither `CL_SLAVE` nor `CL_PRIVATE` by `__do_loopback`), so its bind of the output is a peer of
/// the slot's own. taking the scratch down takes the slot's bind with the copy's (fs/pnode.c,
/// `gather_candidates`), and the check would find the bind gone. the view's own `out` directory is
/// left for the next run's emptying of the view.
fn take_down(p: &Prepared, held: &Held, output: &Output) {
    if p.leaks.unchecked_output {
        sys::umount2(&output.target, libc::MNT_DETACH);
        return;
    }
    if !intact(held.root, &output.check) {
        say(p.report, Message::OutputMoved);
        return;
    }
    let refused = if p.leaks.refused_output_unmount {
        libc::MNT_EXPIRE
    } else {
        0
    };
    // a bind left up would show the run's directory, writable, to the next run.
    if !sys::umount2(&output.target, libc::MNT_DETACH | refused) {
        fail(p, Setup::Unmount);
    }
}

/// whether the target of a bind is still the slot's bind of its source. looked up from the slot's
/// root without following a link anywhere on the way, it's the source's own directory or file. a
/// link a program put on the way makes the lookup fail, where following it in the control
/// namespace, where host paths resolve, could find the source somewhere else. no two live inodes on
/// a device share a number, and the source is live while the slot binds it.
fn intact(root: RawFd, check: &Check) -> bool {
    let fd = sys::open_beneath(root, &check.target);
    if fd < 0 {
        return false;
    }
    let found = sys::fstat(fd).is_some_and(|stat| (stat.st_dev, stat.st_ino) == check.identity);
    sys::close(fd);
    found
}

/// what the first process is started with: the slot and the run, the control namespace's `/proc`,
/// the program's output, and when the run started.
struct First<'a> {
    p: &'a Prepared,
    run: &'a Run,
    proc: RawFd,
    log: RawFd,
    start: u64,
}

/// the run's first process, PID 1 of its namespace, until it execs the program. it runs on its own
/// stack in Shikumi's memory, so like the slot's process it only makes system calls on what was
/// prepared, and it never returns.
extern "C" fn first_process(arg: *mut libc::c_void) -> libc::c_int {
    // SAFETY: `arg` is the `First` the slot's process passed, which stays alive since that process
    // is held until this one execs or ends.
    let first = unsafe { &*(arg as *const First<'_>) };
    let (p, run) = (first.p, first.run);
    // the run's own user namespace, which owns its other namespaces. a run's keyrings and
    // everything else a user namespace keeps start empty, and the program runs as the same ids it
    // would in the slot's, with no capability over the slot's mounts.
    if p.leaks.own_user_namespace() {
        if !write_file(first.proc, OWN_SETGROUPS, b"deny\n", libc::O_WRONLY) {
            fail(p, Setup::Groups);
        }
        if !write_file(first.proc, OWN_UID_MAP, &p.run_uid_map, libc::O_WRONLY) {
            fail(p, Setup::UserMap);
        }
        if !write_file(first.proc, OWN_GID_MAP, &p.run_gid_map, libc::O_WRONLY) {
            fail(p, Setup::GroupMap);
        }
    }
    // a session keyring of the run's own. the one it would inherit is the slot's, which every run
    // in it would share. a kernel built without keys has none to share.
    if p.leaks.own_session_keyring()
        && sys::join_session_keyring() < 0
        && sys::errno() != libc::ENOSYS
    {
        fail(p, Setup::Keyring);
    }
    if !sys::sethostname(&run.hostname) {
        fail(p, Setup::Hostname);
    }
    if !sys::dup2(first.log, 1) || !sys::dup2(first.log, 2) {
        fail(p, Setup::Descriptors);
    }
    if !sys::chdir(&run.cwd) {
        fail(p, Setup::WorkingDirectory);
    }
    if !sys::prctl(libc::PR_SET_NO_NEW_PRIVS, 1) {
        fail(p, Setup::NoNewPrivileges);
    }
    // a descriptor Shikumi holds without close-on-exec would reach the program and let it read
    // what no bind gives it. they're marked here rather than closed, so the report pipe still
    // works until the exec, which closes them all.
    if !sys::close_range(3, libc::c_uint::MAX, CLOSE_RANGE_CLOEXEC) {
        fail(p, Setup::Descriptors);
    }
    if let Some(limit) = &run.descriptor_limit
        && !sys::set_descriptor_limit(limit)
    {
        fail(p, Setup::DescriptorLimit);
    }
    if let Some(limit) = &run.file_limit
        && !sys::set_file_limit(limit)
    {
        fail(p, Setup::FileLimit);
    }
    say(p.report, Message::Ready(first.start, now_ns()));
    if run.mode == Mode::Probe {
        sys::exit(0);
    }
    // the program starts with no signal blocked, as a spawned process does. every handler was
    // reset in the slot's process, so none of Shikumi's can run here meanwhile.
    sys::set_signal_mask(&sys::empty_signal_set());
    run.exec();
    let errno = sys::errno();
    say(p.report, Message::ExecFailed(errno));
    sys::exit(127)
}

/// what the slot's process is started with. `outer` is its PID as its caller sees it, which the
/// kernel writes before the process runs, since in its own PID namespace it's 1.
struct Start<'a> {
    p: &'a Prepared,
    life: &'a Life,
    outer: AtomicI32,
}

/// the slot's process from its first instruction. it ties its life to the thread holding it,
/// publishes its PID, unless the slot was dropped before it started, takes its standard streams,
/// resets every signal handler, and enters the slot.
extern "C" fn slot_process(arg: *mut libc::c_void) -> libc::c_int {
    // SAFETY: `arg` is the `Start` the spawning thread passed, which stays alive since that thread
    // is held until this process ends.
    let Start { p, life, outer } = unsafe { &*(arg as *const Start<'_>) };
    // the thread that started it is held until it ends, so its death signal comes only when
    // Shikumi's process dies, killed or crashed. one that died before this was set has closed the
    // command socket, which ends this process at its first command, before any run.
    if !p.leaks.undying_slot && !sys::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong)
    {
        fail(p, Setup::DeathSignal);
    }
    if life
        .mark(NOT_STARTED, outer.load(Ordering::SeqCst))
        .is_err()
    {
        sys::exit(127);
    }
    // the slot's own standard streams hold nothing of Shikumi's. each run's first process points
    // its output at the run's log.
    if !sys::dup2(p.stdin, 0) || !sys::dup2(p.stdin, 1) || !sys::dup2(p.stdin, 2) {
        fail(p, Setup::Descriptors);
    }
    // this process shares Shikumi's memory, so none of Shikumi's handlers may ever run in it or in
    // a first process. every signal stays blocked here, and every handled one goes back to its
    // default, as `posix_spawn` does for the same reason. SIGPIPE, which Rust ignores, goes back
    // too, so the program starts with it as any spawned process does.
    sys::reset_signal_handlers();
    enter(p)
}

/// the slot's process hasn't started.
const NOT_STARTED: libc::pid_t = 0;
/// the slot was dropped before its process started, which then ends at once.
const CANCELLED: libc::pid_t = -1;
/// the slot's process has ended, and it's being reaped or was.
const ENDED: libc::pid_t = -2;
/// the slot was dropped while its process ran, and it was killed.
const KILLED: libc::pid_t = -3;

/// a [`Life`]'s state, read from the one integer the slot's process may change. a PID is never
/// below 1, so each value is one state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    NotStarted,
    /// the process's PID, as Shikumi sees it.
    Running(libc::pid_t),
    Cancelled,
    Ended,
    Killed,
}

impl State {
    fn of(raw: libc::pid_t) -> Self {
        match raw {
            NOT_STARTED => Self::NotStarted,
            CANCELLED => Self::Cancelled,
            ENDED => Self::Ended,
            KILLED => Self::Killed,
            pid if pid > 0 => Self::Running(pid),
            other => unreachable!("a slot's life holds no state {other}"),
        }
    }
}

/// the life of a slot's process, which the slot, the thread that started it and the process itself
/// share. it holds [`NOT_STARTED`], then the process's PID, and in the end [`ENDED`], or
/// [`CANCELLED`] or [`KILLED`] when the slot was dropped. the process may be killed at any moment
/// it runs, a run's first process's start included. the kernel ends that one, which shares
/// Shikumi's memory until it execs, before the slot's process can be reaped and its thread can
/// free that memory.
#[derive(Debug, Default)]
struct Life {
    state: AtomicI32,
    /// held while the process is killed or marked ended, so a kill never reaches a PID that was
    /// reaped and may have been reused.
    reap: Mutex<()>,
}

impl Life {
    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.reap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// moves the state from `from` to `to`, or says what it is instead. the slot's process calls
    /// this with nothing but atomics, which is all it may use.
    fn mark(&self, from: libc::pid_t, to: libc::pid_t) -> Result<(), libc::pid_t> {
        self.state
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst)
            .map(drop)
    }

    /// ends the slot's processes, for a slot that was dropped.
    fn cancel(&self) {
        let _reap = self.lock();
        let mut raw = self.state.load(Ordering::SeqCst);
        loop {
            let to = match State::of(raw) {
                State::NotStarted => CANCELLED,
                State::Running(_) => KILLED,
                State::Cancelled | State::Ended | State::Killed => return,
            };
            match self.mark(raw, to) {
                Ok(()) => {
                    if let State::Running(pid) = State::of(raw) {
                        // SAFETY: kill takes plain values. the process isn't reaped while the lock
                        // is held, so the PID is still its.
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                    return;
                }
                Err(now) => raw = now,
            }
        }
    }

    /// marks the process ended, before it's reaped.
    fn end(&self) {
        let _reap = self.lock();
        self.state.store(ENDED, Ordering::SeqCst);
    }
}

/// starts the slot's process and waits for it to end. it shares this thread's memory, as a
/// `posix_spawn` child does, so no copy of Shikumi's page tables is made or torn down for it, and
/// nothing Shikumi writes while a program runs faults on a page it shares. CLONE_VFORK holds this
/// thread until the process lets go of its memory as it exits, which leaves it the only writer of
/// this thread's state meanwhile. a starting first process can still run on that memory after,
/// until the kernel has ended it. so nothing the processes read is freed before the slot's process
/// has been waited for. a clone the kernel refuses is reported as the slot's first step failing,
/// which is where a restriction on user namespaces shows.
fn spawn_and_wait(p: &Prepared, life: &Life) -> io::Result<()> {
    let start = Start {
        p,
        life,
        outer: AtomicI32::new(0),
    };
    let before = sys::set_signal_mask(&sys::full_signal_set());
    let flags = libc::CLONE_VM
        | libc::CLONE_VFORK
        | libc::CLONE_PARENT_SETTID
        | p.leaks.slot_namespaces(p.network)
        | libc::SIGCHLD;
    // SAFETY: the slot's process runs `slot_process` on the lower of the prepared stacks, which
    // nothing else uses, with `start`, a live local that outlives it, since CLONE_VFORK holds this
    // thread until the process ends. the kernel writes the process's PID into `start.outer` before
    // the process runs.
    let pid = unsafe {
        libc::clone(
            slot_process,
            p.stacks.slot_top(),
            flags,
            &start as *const Start as *mut libc::c_void,
            start.outer.as_ptr(),
        )
    };
    let cloned = io::Error::last_os_error();
    sys::set_signal_mask(&before);
    if pid < 0 {
        say(
            p.report,
            Message::Failed(Setup::Unshare, cloned.raw_os_error().unwrap_or(0)),
        );
        return Err(cloned);
    }
    // the process has ended once a wait says so. it's marked so, under the lock a kill takes,
    // before it's reaped.
    let waited = exited(pid, || {});
    life.end();
    waited?;
    let pid = rustix::process::Pid::from_raw(pid).expect("a cloned process has a PID");
    loop {
        match rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty()) {
            Err(rustix::io::Errno::INTR) => {}
            reaped => return reaped.map(drop).map_err(Into::into),
        }
    }
}

/// waits until the slot's process `pid` has ended, leaving it to be reaped. a starting first
/// process that hasn't ended yet runs on this thread's thread-local storage, errno included, and
/// can leave there what its own calls failed with. so why a wait failed is read from the call's
/// own return, which rustix gives without errno, never from errno. `failed` runs after each wait
/// that fails, before why is looked at. it's where a test has another clone sharing errno write
/// it.
fn exited(pid: libc::pid_t, mut failed: impl FnMut()) -> io::Result<()> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let pid = Pid::from_raw(pid).expect("a cloned process has a PID");
    loop {
        match waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
        ) {
            Ok(_) => return Ok(()),
            Err(error) => {
                failed();
                if error != rustix::io::Errno::INTR {
                    return Err(error.into());
                }
            }
        }
    }
}

/// reads the next message, or `None` once the slot's process has ended and the pipe closed.
async fn next_message(
    reports: &mut tokio::net::unix::pipe::Receiver,
) -> io::Result<Option<Message>> {
    let invalid = |what: String| io::Error::new(io::ErrorKind::InvalidData, what);
    let mut tag = [0u8; 1];
    if reports.read(&mut tag).await? == 0 {
        return Ok(None);
    }
    let size = Message::body_size(tag[0]).ok_or_else(|| {
        invalid(format!(
            "a sandbox report has an unknown message {}",
            tag[0]
        ))
    })?;
    let mut body = [0u8; LONGEST - 1];
    reports
        .read_exact(&mut body[..size])
        .await
        .map_err(|_| invalid("a sandbox report ends early".to_owned()))?;
    Message::decode(tag[0], &body[..size])
        .map(Some)
        .ok_or_else(|| invalid(format!("a sandbox report names no step {}", body[0])))
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    Ok(rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?)
}

/// a connected pair of sequenced-packet sockets, which keep each command whole.
fn socket_pair() -> io::Result<(OwnedFd, OwnedFd)> {
    use rustix::net::{AddressFamily, SocketFlags, SocketType};
    let flags = SocketFlags::CLOEXEC;
    Ok(rustix::net::socketpair(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        flags,
        None,
    )?)
}

/// sends a command: `pointer`, the address of the run, and `log`, the descriptor the program
/// writes to, which the slot's process gets a copy of.
fn send(commands: &OwnedFd, pointer: usize, log: &OwnedFd) -> io::Result<()> {
    use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
    let bytes = pointer.to_le_bytes();
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let descriptors = [log.as_fd()];
    control.push(SendAncillaryMessage::ScmRights(&descriptors));
    rustix::net::sendmsg(
        commands,
        &[std::io::IoSlice::new(&bytes)],
        &mut control,
        SendFlags::NOSIGNAL,
    )?;
    Ok(())
}

/// finds a watched line in a program's output as it arrives in pieces. a line can be split across
/// reads, and only a whole line equal to the watched one counts.
#[derive(Debug)]
struct LineMatch {
    line: Vec<u8>,
    /// the unfinished line so far, cut short once it's longer than the watched one, since then it
    /// can't be that line.
    partial: Vec<u8>,
    long: bool,
}

impl LineMatch {
    fn new(line: Vec<u8>) -> Self {
        Self {
            line,
            partial: Vec::new(),
            long: false,
        }
    }

    /// reads the next piece of output, and says whether a whole line in it was the watched one.
    fn feed(&mut self, piece: &[u8]) -> bool {
        let mut seen = false;
        for &byte in piece {
            if byte == b'\n' {
                seen |= !self.long && self.partial == self.line;
                self.partial.clear();
                self.long = false;
            } else if self.partial.len() < self.line.len() {
                self.partial.push(byte);
            } else {
                self.long = true;
            }
        }
        seen
    }
}

/// keeps the last [`LOG_TAIL`] bytes a program wrote, and tells `watch` the first time a whole
/// line of it is the watched one.
async fn tail(log: OwnedFd, mut watch: Option<Watch>) -> io::Result<Vec<u8>> {
    let mut log = tokio::net::unix::pipe::Receiver::from_owned_fd(log)?;
    let mut kept = Vec::new();
    let mut buffer = vec![0; 16 * 1024];
    let mut matching = watch
        .as_ref()
        .map(|watch| LineMatch::new(watch.line.clone()));
    loop {
        let read = log.read(&mut buffer).await?;
        if read == 0 {
            return Ok(kept);
        }
        if let Some(matcher) = &mut matching
            && matcher.feed(&buffer[..read])
            && let Some(watching) = watch.take()
        {
            matching = None;
            // a run nobody is waiting on any more has nobody to tell.
            let _ = watching.seen.send(now_ns());
        }
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > 2 * LOG_TAIL {
            kept.drain(..kept.len() - LOG_TAIL);
        }
    }
}

/// a failure to set up, as the user reads it.
fn diagnosed(step: Setup, errno: i32) -> Cause {
    Cause::diagnose(step, errno, crate::cause::Restrictions::read())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64};

    // a pipe hands output over in whatever pieces it has, so the watched line can arrive split
    // across reads and still has to be seen once it's whole.
    #[test]
    fn a_line_split_across_reads_is_seen_once_whole() {
        let mut matcher = LineMatch::new(b"released".to_vec());
        assert!(!matcher.feed(b"noise\nrel"));
        assert!(!matcher.feed(b"eas"));
        assert!(matcher.feed(b"ed\nmore"));
    }

    // only the whole line counts: one that starts with the watched text and goes on, one that ends
    // with it, and one the program never finished are all something else.
    #[test]
    fn a_longer_line_or_an_unfinished_one_is_not_the_line() {
        let mut matcher = LineMatch::new(b"released".to_vec());
        assert!(!matcher.feed(b"released, and then some\n"));
        assert!(!matcher.feed(b"not released\n"));
        assert!(!matcher.feed(b"released"));
        assert!(matcher.feed(b"\nreleased\n"));
    }

    // what a program does to its own files in the view, as rustc writing its output there does,
    // isn't a change to an entry, so it doesn't have every entry looked up after the run. an
    // event naming an entry, or a name on the way to the view, does, as does one about a watched
    // directory itself, or one saying events or a watch were lost.
    #[test]
    fn only_an_event_naming_an_entry_counts_as_a_change_to_one() {
        use inotify::ReadFlags;
        let reach = Reach {
            names: std::sync::Arc::new([Box::from(&b"aaaa-a"[..])].into_iter().collect()),
            way: vec![Box::from(&b"nix"[..]), Box::from(&b"store"[..])],
            ..Reach::default()
        };
        for (flags, name) in [
            (ReadFlags::MOVED_TO, &b"out"[..]),
            (ReadFlags::DELETE, b".tmp-out"),
            (ReadFlags::MOVED_FROM, b"aaaa-ab"),
            (ReadFlags::DELETE | ReadFlags::ISDIR, b"out"),
        ] {
            assert!(
                !counts(flags, name, &reach),
                "the program's own {flags:?} of {name:?} counted"
            );
        }
        for (flags, name) in [
            (ReadFlags::DELETE, &b"aaaa-a"[..]),
            (ReadFlags::MOVED_FROM | ReadFlags::ISDIR, b"store"),
            (ReadFlags::QUEUE_OVERFLOW, b""),
            (ReadFlags::DELETE_SELF, b""),
            (ReadFlags::IGNORED, b""),
            (ReadFlags::UNMOUNT, b""),
            (ReadFlags::ATTRIB, b""),
        ] {
            assert!(
                counts(flags, name, &reach),
                "{flags:?} of {name:?} was missed"
            );
        }
    }

    // what the slot's processes write is what Shikumi reads back, for every message and every
    // step a failure can name, with values at both ends of their range.
    #[test]
    fn every_report_reads_back_as_it_was_written() {
        let mut messages = vec![
            Message::Ready(0, u64::MAX),
            Message::Ready(7, 9),
            Message::ExecFailed(libc::ENOENT),
            Message::ExecFailed(i32::MIN),
            Message::Exited(0),
            Message::Exited(i32::MAX),
            Message::Changed,
            Message::OutputMoved,
            Message::Unwatched(WatchLimit::Instances),
            Message::Unwatched(WatchLimit::Watches),
        ];
        messages.extend(Setup::ALL.iter().map(|&step| Message::Failed(step, -1)));
        for message in messages {
            let (bytes, size) = message.encode();
            let body_size = Message::body_size(bytes[0]).expect("an encoded tag is known");
            assert_eq!(size, 1 + body_size, "{message:?}");
            assert_eq!(
                Message::decode(bytes[0], &bytes[1..size]),
                Some(message),
                "{message:?}"
            );
        }
    }

    /// the signal the test below interrupts a wait with. its handler does nothing, and doesn't ask
    /// for the call to be restarted, so the wait fails with EINTR.
    extern "C" fn interrupted(_: libc::c_int) {}

    /// what the clone in the test below runs, sharing its thread's memory and errno. it makes a
    /// call that fails with EBADF, over and over, and counts each one once it's made.
    extern "C" fn clobber(made: *mut libc::c_void) -> libc::c_int {
        // SAFETY: `made` is the counter the thread passed, alive until it has killed this clone.
        let made = unsafe { &*(made as *const AtomicU64) };
        loop {
            // SAFETY: close takes a plain value, and -1 is no descriptor.
            unsafe { libc::syscall(libc::SYS_close, -1) };
            made.fetch_add(1, Ordering::SeqCst);
        }
    }

    // a starting first process shares the slot's thread's errno, and can write it between the
    // thread's wait failing and the thread looking at why, as can any clone of that thread. the
    // wait still ends only once the slot's process has. here the wait is interrupted by a signal,
    // and a clone sharing the thread's errno has written it again before the wait looks at it.
    #[test]
    fn a_wait_ends_with_its_process_whatever_a_clone_writes_in_errno_meanwhile() {
        let mut process = std::process::Command::new(shikumi_testing::busybox())
            .args(["sleep", "1000"])
            .spawn()
            .unwrap();
        let pid = process.id() as libc::pid_t;
        let signal = libc::SIGRTMAX() - 1;
        // SAFETY: a zeroed sigaction is a valid one, with no flags and an empty mask.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = interrupted as *const () as libc::sighandler_t;
        // SAFETY: the new action is a live local, and the old one isn't asked for.
        let set = unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
        assert_eq!(set, 0);
        let (failures, ended) = (
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (tid_sender, tid) = std::sync::mpsc::channel();
        let waiter = {
            let (failures, ended) = (failures.clone(), ended.clone());
            std::thread::spawn(move || {
                // SAFETY: gettid takes nothing.
                let _ = tid_sender.send(unsafe { libc::gettid() });
                let made = AtomicU64::new(0);
                let mut stack = vec![0u8; 64 * 1024];
                let top = (stack.as_mut_ptr() as usize + stack.len()) & !15;
                // SAFETY: the clone runs `clobber` on `stack`, which nothing else uses, with
                // `made`; both outlive it, since this thread kills and reaps it before either goes.
                let clone = unsafe {
                    libc::clone(
                        clobber,
                        top as *mut libc::c_void,
                        libc::CLONE_VM | libc::SIGCHLD,
                        &made as *const AtomicU64 as *mut libc::c_void,
                    )
                };
                let waited = (clone > 0).then(|| {
                    exited(pid, || {
                        failures.fetch_add(1, Ordering::SeqCst);
                        // the clone makes its call again after this, so errno is what it left.
                        let from = made.load(Ordering::SeqCst);
                        while made.load(Ordering::SeqCst) < from + 2 {
                            std::hint::spin_loop();
                        }
                    })
                });
                let after_its_end = ended.load(Ordering::SeqCst);
                if clone > 0 {
                    // SAFETY: kill and waitpid take plain values and a live local. the clone is
                    // this thread's own child.
                    unsafe { libc::kill(clone, libc::SIGKILL) };
                    let mut status = 0;
                    // SAFETY: as above.
                    unsafe { libc::waitpid(clone, &mut status, libc::__WALL) };
                }
                drop(stack);
                (
                    waited.map(|waited| waited.map_err(|e| e.to_string())),
                    after_its_end,
                )
            })
        };
        let tid = tid.recv().unwrap();
        // the wait is interrupted until it has failed twice, or has ended at its first failure.
        let interrupting = std::time::Instant::now();
        while failures.load(Ordering::SeqCst) < 2
            && !waiter.is_finished()
            && interrupting.elapsed() < std::time::Duration::from_secs(30)
        {
            // SAFETY: tgkill takes plain values. the thread is this test's own.
            unsafe {
                libc::syscall(
                    libc::SYS_tgkill,
                    std::process::id() as libc::pid_t,
                    tid,
                    signal,
                )
            };
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        ended.store(true, Ordering::SeqCst);
        process.kill().unwrap();
        let (waited, after_its_end) = waiter.join().unwrap();
        let _ = process.wait();
        assert!(
            failures.load(Ordering::SeqCst) > 0,
            "the wait was never interrupted, so the test can't fail"
        );
        assert!(
            matches!(waited, Some(Ok(()))) && after_its_end,
            "the wait ended before its process did: {waited:?}"
        );
    }

    // each value the slot's process can leave in its life reads as one state, so the end of a
    // slot is never taken for a running process to kill.
    #[test]
    fn every_life_reads_as_one_state() {
        let cases = [
            (NOT_STARTED, State::NotStarted),
            (CANCELLED, State::Cancelled),
            (ENDED, State::Ended),
            (KILLED, State::Killed),
            (1, State::Running(1)),
            (4_194_304, State::Running(4_194_304)),
        ];
        for (raw, state) in cases {
            assert_eq!(State::of(raw), state, "{raw}");
        }
    }
}
