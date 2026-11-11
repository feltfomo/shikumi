//! the sandbox on Linux, built from unprivileged namespaces in the order bubblewrap 0.11.2 and
//! Bazel 9.3.2's linux-sandbox take them: namespaces, `setgroups` denied, the identity maps, then a
//! private root of binds and `pivot_root`.
//!
//! a run is three processes. Shikumi starts the sandbox's process, which makes the namespaces, the
//! maps and the root's mounts, then starts the run's first process into the new PID namespace,
//! where it's PID 1. that one ties its life to the sandbox's process with `PR_SET_PDEATHSIG`,
//! switches to the root and execs the program, and the sandbox's process only waits for it and
//! reports how it ended. what a run sees and what outlives it are in
//! docs/explanation/architecture.md, under Execution.
//!
//! neither process is a fork: each shares its parent's memory, as a `posix_spawn` child does, for
//! the reason at [`spawn_and_wait`]. the sandbox's process never execs, so it shares Shikumi's
//! memory for the whole run. so the two processes may only make system calls on memory prepared
//! before they start, and write nothing but their own stacks and the run's [`Life`]. everything
//! they need, the program's arguments and environment included, is built in [`prepare`], and they
//! report back through a pipe with fixed-size messages written in one call each. no signal handler
//! of Shikumi's runs in them: every signal stays blocked and every handled one is reset before the
//! first can arrive.
//!
//! it needs Linux 5.12 or later, for `mount_setattr` and `close_range`'s close-on-exec flag; an
//! older kernel fails the probe, and every unit runs as a derivation.

use std::collections::BTreeSet;
use std::ffi::{CString, OsString};
use std::io;
use std::ops::Bound;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::AsyncReadExt;

use crate::cause::Restrictions;
use crate::{Bind, Cause, Exit, LOG_TAIL, Ran, SandboxError, Setup, Spec, Times, Watch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// set up and exec the program.
    Run,
    /// set up as a run does, then end there, for [`crate::Sandbox::probe`].
    Probe,
}

/// a step failed: its [`Setup::code`] and its errno.
const FAILED: u8 = 1;
/// the setup finished: when it started and ended.
const READY: u8 = 2;
/// the run's first process ended: its wait status.
const EXITED: u8 = 3;
/// the program couldn't be executed: the errno `execve` gave.
const EXEC_FAILED: u8 = 4;

/// each of the two processes' stacks. they hold a few frames of system calls, so this is ample.
const STACK: usize = 128 * 1024;

/// the two processes' stacks, side by side in one reservation that's never initialized, so only
/// the pages their calls reach are ever faulted in.
struct Stacks(Vec<u8>);

impl Stacks {
    fn new() -> Self {
        Self(Vec::with_capacity(2 * STACK))
    }

    /// the top of the stack at `offset`: stacks grow down, from an address the ABI wants aligned
    /// to 16 bytes.
    fn top(&self, offset: usize) -> *mut libc::c_void {
        ((self.0.as_ptr() as usize + offset) & !15) as *mut libc::c_void
    }

    fn sandbox_top(&self) -> *mut libc::c_void {
        self.top(STACK)
    }

    fn first_top(&self) -> *mut libc::c_void {
        self.top(2 * STACK)
    }
}

/// one mount a sandbox makes, prepared as C strings.
struct Mount {
    source: CString,
    target: CString,
    /// the target's directories, outermost first, made right before the mount rather than with
    /// the root's, so a target under another bind lands inside that bind.
    ancestors: Vec<CString>,
    /// whether the target is a directory, or a file the mount needs created first.
    directory: bool,
    /// made read-only with every mount below it, so a mount inside an input can't be written
    /// through it.
    read_only: bool,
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
const AT_RECURSIVE: libc::c_int = 0x8000;
/// `close_range` marks the descriptors close-on-exec rather than closing them (Linux 5.11).
const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;

/// NUL-terminated strings and the null-terminated array of pointers to them that `execve` takes.
struct Strings {
    /// owned here, and never moved or changed once the pointers are taken.
    _owned: Vec<CString>,
    pointers: Vec<*const libc::c_char>,
}

// SAFETY: the pointers point into `_owned`'s heap buffers, which move with it and are never
// written, so the whole is as sendable and shareable as the strings themselves.
unsafe impl Send for Strings {}
// SAFETY: as for Send; nothing writes through the pointers.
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

/// everything the sandbox's processes need, built before they start. the descriptors are
/// [`Descriptors`]', kept open until the processes have ended.
struct Prepared {
    mode: Mode,
    /// where the processes report, and the program's standard input and output.
    report: RawFd,
    stdin: RawFd,
    log: RawFd,
    program: CString,
    argv: Strings,
    envp: Strings,
    stacks: Stacks,
    root: CString,
    dirs: Vec<CString>,
    files: Vec<(CString, Vec<u8>)>,
    mounts: Vec<Mount>,
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
    hostname: Vec<u8>,
    cwd: CString,
    dot: CString,
    tmpfs: CString,
    tmpfs_options: CString,
    slash: CString,
    setgroups: CString,
    uid_map_path: CString,
    gid_map_path: CString,
}

fn cstr(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a sandbox path holds a NUL"))
}

fn nul_free(bytes: Vec<u8>, what: &str) -> Result<CString, SandboxError> {
    CString::new(bytes).map_err(|_| {
        SandboxError::Run(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the program's {what} holds a NUL"),
        ))
    })
}

/// the descriptors a run's processes are given: the report pipe's and the log pipe's writing ends,
/// and the program's standard input.
struct Descriptors {
    _report: OwnedFd,
    _log: OwnedFd,
    _stdin: OwnedFd,
}

/// the directories `path` needs that `made` lacks, outermost first, now counted in `made`. a
/// directory is made only with every one above it, so the walk up from `path` stops at the first
/// one already there.
fn unmade<'a>(path: &'a Path, made: &mut BTreeSet<PathBuf>) -> Vec<&'a Path> {
    let mut missing: Vec<&Path> = path
        .ancestors()
        .take_while(|ancestor| *ancestor != Path::new("/") && !made.contains(*ancestor))
        .collect();
    missing.reverse();
    made.extend(missing.iter().map(|ancestor| ancestor.to_path_buf()));
    missing
}

fn prepare(
    root: &Path,
    spec: &Spec,
    mode: Mode,
    report: OwnedFd,
    log: OwnedFd,
) -> Result<(Prepared, Descriptors), SandboxError> {
    let io = |path: &Path| {
        let path = path.to_owned();
        move |source| SandboxError::Io { path, source }
    };
    // a target is made before the switch to the root, as the caller's user on the host's
    // filesystem, so one that climbed out with `..` would make files beside the root.
    let inside = |target: &Path| -> Result<PathBuf, SandboxError> {
        let mut components = target.components();
        let plain = components.next() == Some(std::path::Component::RootDir)
            && components.all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain {
            return Err(SandboxError::Io {
                path: target.to_owned(),
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "a sandbox target has to be an absolute path without `.` or `..`",
                ),
            });
        }
        Ok(root.join(target.strip_prefix("/").expect("an absolute path")))
    };
    let mut dirs = Vec::new();
    let mut seen = BTreeSet::new();
    // every directory a target or an extra directory needs, outermost first, each once.
    let mut want = |path: &Path, dirs: &mut Vec<CString>| -> Result<(), SandboxError> {
        for ancestor in unmade(path, &mut seen) {
            dirs.push(cstr(&inside(ancestor)?).map_err(io(ancestor))?);
        }
        Ok(())
    };
    for dir in &spec.dirs {
        want(dir, &mut dirs)?;
    }
    let mut mounts = Vec::with_capacity(spec.binds.len());
    // the directories the mounts so far have made and that no later mount hides: a unit's
    // thousands of inputs share their ancestors, and each skipped one is a system call less on
    // the run's waiting path.
    let mut made = BTreeSet::new();
    for Bind {
        source,
        target,
        writable,
    } in &spec.binds
    {
        let meta = std::fs::metadata(source).map_err(io(source))?;
        let mut ancestors = Vec::new();
        if let Some(parent) = target.parent() {
            for ancestor in unmade(parent, &mut made) {
                ancestors.push(cstr(&inside(ancestor)?).map_err(io(ancestor))?);
            }
        }
        // the mount hides whatever was made at its target or below it, so a later target there
        // makes its ancestors again, inside the mount. paths order by component, so those are
        // the ones from the target up to its first path that isn't below it.
        while let Some(hidden) = made
            .range::<Path, _>((Bound::Included(target.as_path()), Bound::Unbounded))
            .next()
            .filter(|made| made.starts_with(target))
            .cloned()
        {
            made.remove(&hidden);
        }
        mounts.push(Mount {
            source: cstr(source).map_err(io(source))?,
            target: cstr(&inside(target)?).map_err(io(target))?,
            ancestors,
            directory: meta.is_dir(),
            read_only: !writable,
        });
    }
    let mut files = Vec::with_capacity(spec.files.len());
    for (target, contents) in &spec.files {
        if let Some(parent) = target.parent() {
            want(parent, &mut dirs)?;
        }
        files.push((
            cstr(&inside(target)?).map_err(io(target))?,
            contents.clone(),
        ));
    }
    let argv = std::iter::once(&spec.arg0)
        .chain(&spec.args)
        .map(|arg| nul_free(arg.as_bytes().to_vec(), "argument"))
        .collect::<Result<_, _>>()?;
    let envp = spec
        .env
        .iter()
        .map(|(name, value)| {
            let mut entry = Vec::with_capacity(name.len() + value.len() + 1);
            entry.extend_from_slice(name.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            nul_free(entry, "environment")
        })
        .collect::<Result<_, _>>()?;
    let null = Path::new("/dev/null");
    let stdin = OwnedFd::from(std::fs::File::open(null).map_err(io(null))?);
    // SAFETY: geteuid and getegid can't fail.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let fixed = |text: &str| CString::new(text).expect("a constant holds no NUL");
    let prepared = Prepared {
        mode,
        report: report.as_raw_fd(),
        stdin: stdin.as_raw_fd(),
        log: log.as_raw_fd(),
        program: cstr(&spec.program).map_err(io(&spec.program))?,
        argv: Strings::new(argv),
        envp: Strings::new(envp),
        stacks: Stacks::new(),
        root: cstr(root).map_err(io(root))?,
        dirs,
        files,
        mounts,
        uid_map: format!("{} {uid} 1\n", spec.uid).into_bytes(),
        gid_map: format!("{} {gid} 1\n", spec.gid).into_bytes(),
        hostname: spec.hostname.as_bytes().to_vec(),
        cwd: cstr(&spec.cwd).map_err(io(&spec.cwd))?,
        dot: fixed("."),
        tmpfs: fixed("tmpfs"),
        tmpfs_options: fixed("mode=0755"),
        slash: fixed("/"),
        setgroups: fixed("/proc/self/setgroups"),
        uid_map_path: fixed("/proc/self/uid_map"),
        gid_map_path: fixed("/proc/self/gid_map"),
    };
    Ok((
        prepared,
        Descriptors {
            _report: report,
            _log: log,
            _stdin: stdin,
        },
    ))
}

fn errno() -> i32 {
    // SAFETY: errno is thread-local and always readable.
    unsafe { *libc::__errno_location() }
}

/// the monotonic clock, read with one system call, which is all a child may do. it's the clock
/// a trace times its spans on.
fn now_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into a live local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

/// writes one message in one call, which a pipe keeps whole below `PIPE_BUF`.
fn say(fd: RawFd, message: &[u8]) {
    // SAFETY: the buffer is valid for its length and the descriptor is the report pipe.
    unsafe { libc::write(fd, message.as_ptr().cast(), message.len()) };
}

/// reports a failed step and ends the process without running anything of the parent's.
fn fail(p: &Prepared, step: Setup) -> ! {
    let errno = errno();
    let mut message = [0u8; 6];
    message[0] = FAILED;
    message[1] = step.code();
    message[2..].copy_from_slice(&errno.to_le_bytes());
    say(p.report, &message);
    // SAFETY: _exit ends the process without running atexit handlers or destructors.
    unsafe { libc::_exit(127) }
}

/// writes a whole buffer to a file, with system calls only.
fn write_file(path: &CString, bytes: &[u8], create: bool) -> bool {
    let flags = if create {
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC
    } else {
        libc::O_WRONLY | libc::O_CLOEXEC
    };
    // SAFETY: the path is NUL-terminated; open returns a descriptor or -1.
    let fd = unsafe { libc::open(path.as_ptr(), flags, 0o644) };
    if fd < 0 {
        return false;
    }
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: the rest of the buffer is valid for its length; fd is open.
        let n = unsafe { libc::write(fd, bytes[written..].as_ptr().cast(), bytes.len() - written) };
        if n <= 0 {
            // SAFETY: fd is open and closed once.
            unsafe { libc::close(fd) };
            return false;
        }
        written += n as usize;
    }
    // SAFETY: fd is open and closed once.
    unsafe { libc::close(fd) == 0 }
}

/// closes every descriptor but `keep`, so the sandbox's process holds nothing Shikumi waits on,
/// such as the end of another run's log pipe it got with Shikumi's descriptors, which would keep
/// that run's reader waiting until this one ended. the probe has checked for a kernel with
/// `close_range`, so a failure here ends the run rather than leaving descriptors open.
fn close_all_but(p: &Prepared, keep: [RawFd; 2]) {
    let (low, high) = (keep[0].min(keep[1]), keep[0].max(keep[1]));
    let ranges = [
        (0, low - 1),
        (low + 1, high - 1),
        (high + 1, libc::c_int::MAX),
    ];
    for (first, last) in ranges {
        if first > last {
            continue;
        }
        // SAFETY: close_range only closes descriptors in the range.
        let closed = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                first as libc::c_uint,
                last as libc::c_uint,
                0,
            )
        };
        if closed != 0 {
            fail(p, Setup::Descriptors);
        }
    }
}

/// the sandbox's process, from its start in [`spawn_and_wait`] to its own end. it runs only system
/// calls on what [`prepare`] built, and never returns: it never execs, and the run's first process
/// execs the program from what was prepared.
fn enter(p: &Prepared, life: &Life) -> ! {
    let start = now_ns();
    let null = std::ptr::null();
    let ok = |status: libc::c_int| status == 0;
    // SAFETY: each call below is a plain system call on NUL-terminated strings and buffers
    // [`prepare`] built in the memory this process shares with Shikumi, which stay alive because
    // CLONE_VFORK holds the thread that owns them until this process ends.
    unsafe {
        if !ok(libc::unshare(
            libc::CLONE_NEWUSER
                | libc::CLONE_NEWNS
                | libc::CLONE_NEWPID
                | libc::CLONE_NEWNET
                | libc::CLONE_NEWIPC
                | libc::CLONE_NEWUTS,
        )) {
            fail(p, Setup::Unshare);
        }
        if !write_file(&p.setgroups, b"deny\n", false) {
            fail(p, Setup::Groups);
        }
        if !write_file(&p.uid_map_path, &p.uid_map, false) {
            fail(p, Setup::UserMap);
        }
        if !write_file(&p.gid_map_path, &p.gid_map, false) {
            fail(p, Setup::GroupMap);
        }
        if !ok(libc::sethostname(
            p.hostname.as_ptr().cast(),
            p.hostname.len(),
        )) {
            fail(p, Setup::Hostname);
        }
        if !ok(libc::mount(
            null,
            p.slash.as_ptr(),
            null,
            libc::MS_REC | libc::MS_PRIVATE,
            null.cast(),
        )) {
            fail(p, Setup::PrivateMounts);
        }
        // the root holds the binds and nothing else: no `/proc`, since the program needs none to
        // compile, and mounting one is refused under container runtimes that mask parts of the
        // host's, which would make the sandbox unavailable there for nothing.
        if !ok(libc::mount(
            p.tmpfs.as_ptr(),
            p.root.as_ptr(),
            p.tmpfs.as_ptr(),
            libc::MS_NOSUID | libc::MS_NODEV,
            p.tmpfs_options.as_ptr().cast(),
        )) {
            fail(p, Setup::Root);
        }
        for dir in &p.dirs {
            if !ok(libc::mkdir(dir.as_ptr(), 0o755)) && errno() != libc::EEXIST {
                fail(p, Setup::Directory);
            }
        }
        for (path, contents) in &p.files {
            if !write_file(path, contents, true) {
                fail(p, Setup::File);
            }
        }
        for mount in &p.mounts {
            for dir in &mount.ancestors {
                if !ok(libc::mkdir(dir.as_ptr(), 0o755)) && errno() != libc::EEXIST {
                    fail(p, Setup::Directory);
                }
            }
            let made = if mount.directory {
                ok(libc::mkdir(mount.target.as_ptr(), 0o755)) || errno() == libc::EEXIST
            } else {
                let fd = libc::open(
                    mount.target.as_ptr(),
                    libc::O_WRONLY | libc::O_CREAT | libc::O_CLOEXEC,
                    0o644,
                );
                fd >= 0 && ok(libc::close(fd))
            };
            if !made {
                fail(p, Setup::Bind);
            }
            if !ok(libc::mount(
                mount.source.as_ptr(),
                mount.target.as_ptr(),
                null,
                libc::MS_BIND | libc::MS_REC,
                null.cast(),
            )) {
                fail(p, Setup::Bind);
            }
            // read-only through every mount below too; a remount would reach only the top one.
            // adding a restriction needs none of the flags the host's mounts are locked with.
            let attr = MountAttr {
                attr_set: MOUNT_ATTR_RDONLY,
                attr_clr: 0,
                propagation: 0,
                userns_fd: 0,
            };
            if mount.read_only
                && libc::syscall(
                    libc::SYS_mount_setattr,
                    libc::AT_FDCWD,
                    mount.target.as_ptr(),
                    AT_RECURSIVE,
                    &attr as *const MountAttr,
                    std::mem::size_of::<MountAttr>(),
                ) != 0
            {
                fail(p, Setup::Remount);
            }
        }
        // the run's first process reads the end of this pipe the sandbox's process holds open:
        // if that process dies before the first one has asked for its death signal, the read sees
        // the pipe close and the first process ends, rather than outliving it unwatched.
        let mut ends = [0; 2];
        if !ok(libc::pipe2(ends.as_mut_ptr(), libc::O_CLOEXEC)) {
            fail(p, Setup::FirstProcess);
        }
        let [life_read, life_write] = ends;
        let first = First {
            p,
            start,
            life_read,
            life_write,
        };
        // CLONE_VFORK holds this process until the first one has exec'd or ended, so nothing
        // writes the memory they share meanwhile but the first process, on its own stack. a
        // run dropped meanwhile doesn't kill this process, see [`Life`]; it's told instead, and
        // ends once the first process no longer uses Shikumi's memory.
        let me = libc::getpid();
        if life.mark(me, -me).is_err() {
            libc::_exit(127);
        }
        let pid = libc::clone(
            first_process,
            p.stacks.first_top(),
            libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
            &first as *const First as *mut libc::c_void,
        );
        if life.mark(-me, me).is_err() {
            // the run was dropped while the first process started. if it execs, its death signal
            // ends it with this process.
            libc::_exit(127);
        }
        if pid < 0 {
            fail(p, Setup::FirstProcess);
        }
        libc::close(life_read);
        close_all_but(p, [p.report, life_write]);
        let mut status = 0;
        while libc::waitpid(pid, &mut status, 0) < 0 && errno() == libc::EINTR {}
        let mut message = [0u8; 5];
        message[0] = EXITED;
        message[1..].copy_from_slice(&status.to_le_bytes());
        say(p.report, &message);
        libc::_exit(0);
    }
}

/// what the first process is started with: the prepared run, when the setup started and the
/// life pipe's ends.
struct First<'a> {
    p: &'a Prepared,
    start: u64,
    life_read: RawFd,
    life_write: RawFd,
}

/// the run's first process, PID 1 of the new namespace, until it execs the program. it runs on
/// its own stack in Shikumi's memory, so like the sandbox's process it only makes system calls on
/// what [`prepare`] built, and it never returns.
extern "C" fn first_process(arg: *mut libc::c_void) -> libc::c_int {
    // SAFETY: `arg` is the `First` the sandbox's process passed, which stays alive since that
    // process is held until this one execs or ends.
    let First {
        p,
        start,
        life_read,
        life_write,
    } = unsafe { &*(arg as *const First<'_>) };
    let p = *p;
    let ok = |status: libc::c_int| status == 0;
    // SAFETY: each call below is a plain system call on NUL-terminated strings and buffers built
    // before the clone.
    unsafe {
        libc::close(*life_write);
        if !ok(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0)) {
            fail(p, Setup::DeathSignal);
        }
        let mut watch = libc::pollfd {
            fd: *life_read,
            events: libc::POLLIN,
            revents: 0,
        };
        if libc::poll(&mut watch, 1, 0) != 0 {
            // the sandbox's process is gone, so nothing would ever reap this one.
            libc::_exit(127);
        }
        libc::close(*life_read);
        if !ok(libc::chdir(p.root.as_ptr())) {
            fail(p, Setup::Pivot);
        }
        if !ok(libc::syscall(libc::SYS_pivot_root, p.dot.as_ptr(), p.dot.as_ptr()) as libc::c_int) {
            fail(p, Setup::Pivot);
        }
        if !ok(libc::umount2(p.dot.as_ptr(), libc::MNT_DETACH)) {
            fail(p, Setup::Pivot);
        }
        if !ok(libc::chdir(p.cwd.as_ptr())) {
            fail(p, Setup::WorkingDirectory);
        }
        if !ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)) {
            fail(p, Setup::NoNewPrivileges);
        }
        // a descriptor Shikumi holds without close-on-exec would reach the program and let it read
        // what no bind gives it. they're marked here rather than closed, so the report pipe still
        // works until the exec, which closes them all.
        if libc::syscall(
            libc::SYS_close_range,
            3 as libc::c_uint,
            libc::c_uint::MAX,
            CLOSE_RANGE_CLOEXEC,
        ) != 0
        {
            fail(p, Setup::Descriptors);
        }
    }
    let mut message = [0u8; 17];
    message[0] = READY;
    message[1..9].copy_from_slice(&start.to_le_bytes());
    message[9..].copy_from_slice(&now_ns().to_le_bytes());
    say(p.report, &message);
    // SAFETY: _exit ends the process without running anything of Shikumi's; execve takes the
    // prepared, null-terminated arrays and returns only on failure.
    unsafe {
        if p.mode == Mode::Probe {
            libc::_exit(0);
        }
        // the program starts with no signal blocked, as a spawned process does. every handler
        // was reset in the sandbox's process, so none of Shikumi's can run here meanwhile.
        let mut none = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();
        libc::sigemptyset(none.as_mut_ptr());
        libc::pthread_sigmask(libc::SIG_SETMASK, none.as_ptr(), std::ptr::null_mut());
        libc::execve(
            p.program.as_ptr(),
            p.argv.pointers.as_ptr(),
            p.envp.pointers.as_ptr(),
        );
        let mut message = [0u8; 5];
        message[0] = EXEC_FAILED;
        message[1..].copy_from_slice(&errno().to_le_bytes());
        say(p.report, &message);
        libc::_exit(127)
    }
}

/// what the sandbox's process is started with.
struct Start<'a> {
    p: &'a Prepared,
    life: &'a Life,
}

/// the sandbox's process from its first instruction: it publishes its PID, unless the run was
/// dropped before it started, takes its standard streams, resets every signal handler, and
/// enters the sandbox.
extern "C" fn sandbox_process(arg: *mut libc::c_void) -> libc::c_int {
    // SAFETY: `arg` is the `Start` the spawning thread passed, which stays alive since that thread
    // is held until this process ends.
    let Start { p, life } = unsafe { &*(arg as *const Start<'_>) };
    // SAFETY: getpid can't fail.
    let pid = unsafe { libc::getpid() };
    if life.mark(NOT_STARTED, pid).is_err() {
        // SAFETY: _exit ends the process without running anything of Shikumi's.
        unsafe { libc::_exit(127) }
    }
    // SAFETY: plain system calls on descriptors and structs prepared before the clone.
    unsafe {
        if libc::dup2(p.stdin, 0) < 0 || libc::dup2(p.log, 1) < 0 || libc::dup2(p.log, 2) < 0 {
            fail(p, Setup::Descriptors);
        }
        // this process shares Shikumi's memory, so none of Shikumi's handlers may ever run in it
        // or in the first process: every signal stays blocked here, and every handled one goes
        // back to its default, as `posix_spawn` does for the same reason. SIGPIPE, which Rust
        // ignores, goes back too, so the program starts with it as any spawned process does.
        let mut action = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
        for signal in 1..=libc::SIGRTMAX() {
            if libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) != 0 {
                continue;
            }
            let handler = (*action.as_ptr()).sa_sigaction;
            if (handler != libc::SIG_IGN && handler != libc::SIG_DFL) || signal == libc::SIGPIPE {
                let mut default = std::mem::MaybeUninit::<libc::sigaction>::zeroed();
                (*default.as_mut_ptr()).sa_sigaction = libc::SIG_DFL;
                libc::sigaction(signal, default.as_ptr(), std::ptr::null_mut());
            }
        }
    }
    enter(p, life)
}

/// the sandbox's process hasn't started.
const NOT_STARTED: libc::pid_t = 0;
/// the run was dropped before its sandbox's process started, which then ends at once.
const CANCELLED: libc::pid_t = libc::pid_t::MIN;
/// the run was dropped while the first process shared Shikumi's memory; the sandbox's process ends
/// once it no longer does.
const CANCEL_ONCE_STARTED: libc::pid_t = libc::pid_t::MIN + 1;
/// the sandbox's process has ended, and it's being reaped or was.
const ENDED: libc::pid_t = libc::pid_t::MIN + 2;
/// the run was dropped while the sandbox's process could be killed, and it was.
const KILLED: libc::pid_t = libc::pid_t::MIN + 3;

/// the life of a run's sandbox's process, which the run's future, the thread that started it and
/// the process itself share: [`NOT_STARTED`], then the process's PID while it may be killed, its
/// negated PID while the first process shares Shikumi's memory and it may not, and in the end
/// [`ENDED`], or [`CANCELLED`], [`KILLED`] or [`CANCEL_ONCE_STARTED`] when the run was dropped.
///
/// killed while the first process shares the memory, the sandbox's process would free its
/// starting thread, which would free the first process's stack and everything it reads while it
/// still runs. so a dropped run kills the sandbox's process only while that can't happen, and
/// otherwise leaves it to end itself once the first process has exec'd.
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

    /// moves the state from `from` to `to`, or says what it is instead. the sandbox's process
    /// calls this with nothing but atomics, which is all it may use.
    fn mark(&self, from: libc::pid_t, to: libc::pid_t) -> Result<(), libc::pid_t> {
        self.state
            .compare_exchange(from, to, Ordering::SeqCst, Ordering::SeqCst)
            .map(drop)
    }

    /// ends the run's processes as soon as that's safe, for a run that was dropped.
    fn cancel(&self) {
        let _reap = self.lock();
        let mut state = self.state.load(Ordering::SeqCst);
        loop {
            let to = match state {
                NOT_STARTED => CANCELLED,
                // marked before the kill, so the process can't start the first one after it was
                // told to die: it finds the mark changed and ends instead.
                pid if pid > 0 => KILLED,
                CANCELLED | CANCEL_ONCE_STARTED | ENDED | KILLED => return,
                _starting => CANCEL_ONCE_STARTED,
            };
            match self.mark(state, to) {
                Ok(()) if to == KILLED => {
                    // SAFETY: the process isn't reaped while the lock is held, so the PID is its.
                    unsafe { libc::kill(state, libc::SIGKILL) };
                    return;
                }
                Ok(()) => return,
                Err(now) => state = now,
            }
        }
    }

    /// marks the process ended, before it's reaped, and returns the state it ended in.
    fn end(&self) -> libc::pid_t {
        let _reap = self.lock();
        self.state.swap(ENDED, Ordering::SeqCst)
    }
}

/// cancels the run's processes when the run is dropped before they ended.
struct Kill(Arc<Life>);

impl Drop for Kill {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// how the sandbox's process ended.
struct Ended {
    status: libc::c_int,
    /// whether the first process may still run on memory this thread was keeping for it: only
    /// when something else killed the sandbox's process while the first one started.
    abandoned: bool,
}

/// starts the sandbox's process and waits for it to end. it shares this thread's memory, as a
/// `posix_spawn` child does, so no copy of Shikumi's page tables is made or torn down for it, and
/// nothing Shikumi writes while the program runs faults on a page it shares. CLONE_VFORK holds
/// this thread until the process ends, which keeps everything the process reads alive and leaves
/// it the only writer of this thread's state.
fn spawn_and_wait(p: &Prepared, life: &Life) -> io::Result<Ended> {
    let start = Start { p, life };
    // SAFETY: the masks are live locals; clone runs `sandbox_process` on a stack of its own in
    // the prepared reservation, with `start`, which outlives it as this thread is held.
    let pid = unsafe {
        let mut all = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();
        let mut before = std::mem::MaybeUninit::<libc::sigset_t>::zeroed();
        libc::sigfillset(all.as_mut_ptr());
        libc::pthread_sigmask(libc::SIG_SETMASK, all.as_ptr(), before.as_mut_ptr());
        let pid = libc::clone(
            sandbox_process,
            p.stacks.sandbox_top(),
            libc::CLONE_VM | libc::CLONE_VFORK | libc::SIGCHLD,
            &start as *const Start as *mut libc::c_void,
        );
        let error = io::Error::last_os_error();
        libc::pthread_sigmask(libc::SIG_SETMASK, before.as_ptr(), std::ptr::null_mut());
        if pid < 0 {
            return Err(error);
        }
        pid
    };
    // the process has ended; it's marked so, under the lock a kill takes, before it's reaped.
    // SAFETY: waitid writes one siginfo into a live local; WNOWAIT leaves the process unreaped.
    unsafe {
        let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
        while libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT,
        ) != 0
        {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
    let state = life.end();
    let mut status = 0;
    // SAFETY: waitpid writes the status into a live local.
    while unsafe { libc::waitpid(pid, &mut status, 0) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    let starting = state < 0 && state > ENDED;
    let abandoned = starting || (state == CANCEL_ONCE_STARTED && libc::WIFSIGNALED(status));
    Ok(Ended { status, abandoned })
}

/// what the sandbox's processes reported.
#[derive(Debug, Default)]
struct Report {
    failed: Option<(Setup, i32)>,
    ready: Option<(u64, u64)>,
    exec_failed: Option<i32>,
    exited: Option<libc::c_int>,
}

fn parse(bytes: &[u8]) -> io::Result<Report> {
    let truncated = || io::Error::new(io::ErrorKind::InvalidData, "a sandbox report ends early");
    let mut report = Report::default();
    let mut rest = bytes;
    while let Some((&tag, after)) = rest.split_first() {
        let take = |n: usize| after.get(..n).ok_or_else(truncated);
        match tag {
            FAILED => {
                let body = take(5)?;
                let step = Setup::from_code(body[0]).ok_or_else(truncated)?;
                let errno = i32::from_le_bytes(body[1..5].try_into().expect("four bytes"));
                report.failed.get_or_insert((step, errno));
                rest = &after[5..];
            }
            READY => {
                let body = take(16)?;
                let word = |i: usize| {
                    u64::from_le_bytes(
                        body[i..i + 8]
                            .try_into()
                            .expect("a READY body is two 8-byte words"),
                    )
                };
                report.ready = Some((word(0), word(8)));
                rest = &after[16..];
            }
            EXEC_FAILED => {
                let body = take(4)?;
                report.exec_failed = Some(i32::from_le_bytes(body.try_into().expect("four bytes")));
                rest = &after[4..];
            }
            EXITED => {
                let body = take(4)?;
                report.exited = Some(i32::from_le_bytes(body.try_into().expect("four bytes")));
                rest = &after[4..];
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a sandbox report has an unknown message {other}"),
                ));
            }
        }
    }
    Ok(report)
}

fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 writes two descriptors into the array.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe2 just opened both, and each is owned once.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// finds a watched line in a program's output as it arrives in pieces: a line can be split across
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
            let _ = watching.seen.send(());
        }
        kept.extend_from_slice(&buffer[..read]);
        if kept.len() > 2 * LOG_TAIL {
            kept.drain(..kept.len() - LOG_TAIL);
        }
    }
}

pub(crate) async fn run(
    root: &Path,
    spec: Spec,
    mode: Mode,
    watch: Option<Watch>,
) -> Result<Ran, SandboxError> {
    let failed = SandboxError::Run;
    let joined = |e: tokio::task::JoinError| SandboxError::Run(io::Error::other(e));
    let (report_read, report_write) = pipe().map_err(failed)?;
    let (log_read, log_write) = pipe().map_err(failed)?;
    let ((prepared, descriptors), spec) = {
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || {
            prepare(&root, &spec, mode, report_write, log_write).map(|prepared| (prepared, spec))
        })
        .await
        .map_err(joined)??
    };
    let life = Arc::new(Life::default());
    let kill = Kill(life.clone());
    let spawn_ns = now_ns();
    // the thread is held for the whole run, see [`spawn_and_wait`]. a run dropped meanwhile has
    // the process ended, and the thread then reaps it, drops what was prepared and its ends of the
    // pipes, and comes back.
    let waited = {
        let life = life.clone();
        tokio::task::spawn_blocking(move || {
            let ended = spawn_and_wait(&prepared, &life);
            drop(descriptors);
            if let Ok(Ended {
                abandoned: true, ..
            }) = ended
            {
                // the first process may still be running on its stack and reading what was
                // prepared, so they're left to it: freed, they could be reused under it. this
                // happens only when something else kills the sandbox's process during the first
                // one's start.
                std::mem::forget(prepared);
            }
            ended.map(|ended| ended.status)
        })
    };
    let reported = async {
        let mut bytes = Vec::new();
        tokio::net::unix::pipe::Receiver::from_owned_fd(report_read)?
            .read_to_end(&mut bytes)
            .await?;
        Ok::<_, io::Error>(bytes)
    };
    let (log, status, reported) = tokio::join!(tail(log_read, watch), waited, reported);
    let exit_ns = now_ns();
    drop(kill);
    let status = status.map_err(joined)?.map_err(failed)?;
    let report = parse(&reported.map_err(failed)?).map_err(failed)?;
    if let Some((step, errno)) = report.failed {
        return Err(SandboxError::Setup(Cause::diagnose(
            step,
            errno,
            Restrictions::read(),
        )));
    }
    if let Some(errno) = report.exec_failed {
        let error = io::Error::from_raw_os_error(errno);
        return Err(SandboxError::Run(io::Error::new(
            error.kind(),
            format!("executing {}: {error}", spec.program.display()),
        )));
    }
    let succeeded = libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0;
    let (Some((setup_start_ns, setup_end_ns)), true) = (report.ready, succeeded) else {
        return Err(SandboxError::Run(io::Error::other(format!(
            "the sandbox's process ended with wait status {status} before its setup finished"
        ))));
    };
    let exit = match (mode, report.exited) {
        (Mode::Probe, _) => Exit::Code(0),
        (Mode::Run, Some(raw)) if libc::WIFEXITED(raw) => Exit::Code(libc::WEXITSTATUS(raw)),
        (Mode::Run, Some(raw)) if libc::WIFSIGNALED(raw) => Exit::Signal(libc::WTERMSIG(raw)),
        (Mode::Run, other) => {
            return Err(SandboxError::Run(io::Error::other(format!(
                "the sandbox's process ended without saying how the program did ({other:?})"
            ))));
        }
    };
    Ok(Ran {
        exit,
        times: Times {
            spawn_ns,
            setup_start_ns,
            setup_end_ns,
            exit_ns,
        },
        log: log.map_err(failed)?,
    })
}

/// sets up a sandbox as a run does, with one read-only bind and one writable device, and stops
/// before any program. the read-only bind is the root's own parent, which exists wherever the
/// root does.
pub(crate) async fn probe(root: &Path) -> Result<(), Cause> {
    let spec = Spec {
        program: PathBuf::from("/"),
        arg0: OsString::from("probe"),
        args: Vec::new(),
        env: Vec::new(),
        binds: vec![
            Bind {
                source: root.parent().unwrap_or(Path::new("/")).to_owned(),
                target: PathBuf::from("/probe"),
                writable: false,
            },
            Bind {
                source: PathBuf::from("/dev/null"),
                target: PathBuf::from("/dev/null"),
                writable: true,
            },
        ],
        files: vec![(PathBuf::from("/etc/probe"), b"probe\n".to_vec())],
        dirs: vec![PathBuf::from("/build")],
        cwd: PathBuf::from("/build"),
        hostname: "localhost".to_owned(),
        uid: 1000,
        gid: 100,
    };
    match run(root, spec, Mode::Probe, None).await {
        Ok(_) => Ok(()),
        Err(SandboxError::Setup(cause)) => Err(cause),
        Err(other) => Err(Cause::Failed(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
