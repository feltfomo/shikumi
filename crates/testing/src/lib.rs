//! what Shikumi's tests share, and only its tests:
//!
//! - the static program that sandboxed units run;
//! - a runtime to drive async code with;
//! - a way to tell that every process a test started is gone;
//! - bounded waits;
//! - a test binary run again as one of its own ignored tests, and what it printed;
//! - a command run with a memory filesystem of its own size;
//! - the process's peak memory;
//! - a process's or thread's scheduler state and the futex word it sleeps on;
//! - which of the process's other threads aren't asleep;
//! - a file's mtime set by hand;
//! - the line a call was made from in a test's own source.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// the variable a test puts in a program's environment so its processes can be found later,
/// whatever they were started by.
pub const MARKER: &str = "SHIKUMI_TEST_MARKER";

/// a static busybox, whose whole closure is its own store path, so binding that one path is
/// everything a program run from it needs. the dev shell and the gate's nextest check name it in
/// `SHIKUMI_TEST_BUSYBOX`. a test that needs it fails without it rather than skipping.
pub fn busybox() -> PathBuf {
    PathBuf::from(std::env::var_os("SHIKUMI_TEST_BUSYBOX").expect(
        "SHIKUMI_TEST_BUSYBOX names a static busybox; the dev shell and the gate's nextest check set it",
    ))
}

/// the store path busybox is in.
pub fn busybox_package() -> PathBuf {
    package_of(&busybox())
}

fn package_of(program: &Path) -> PathBuf {
    program
        .ancestors()
        .nth(2)
        .expect("busybox is at <package>/bin/busybox")
        .to_owned()
}

/// a runtime on the test's own thread, with timers.
pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a test can start a runtime")
}

/// the processes on this machine whose environment holds `marker`, which every process a test's
/// program starts inherits, however it was started.
pub fn running(marker: &str) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .expect("/proc lists the machine's processes")
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let environ = std::fs::read(entry.path().join("environ")).ok()?;
            carries(&environ, marker).then_some(pid)
        })
        .collect()
}

/// whether a process's environment, as `/proc/<pid>/environ` holds it, carries `marker` as the
/// whole value of [`MARKER`], since one marker can be a prefix of another run's.
fn carries(environ: &[u8], marker: &str) -> bool {
    let entry = format!("{MARKER}={marker}");
    environ
        .split(|&byte| byte == 0)
        .any(|candidate| candidate == entry.as_bytes())
}

/// the processes on this machine one of whose command-line arguments is `argument` whole, for a
/// process whose environment a test can't set, such as a shell it starts from inside a script. a
/// longer argument that holds `argument`, or starts with it, doesn't match.
pub fn running_with_argument(argument: &std::ffi::OsStr) -> Vec<u32> {
    let argument = argument.as_encoded_bytes();
    std::fs::read_dir("/proc")
        .expect("/proc lists the machine's processes")
        .flatten()
        .filter_map(|entry| {
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let line = std::fs::read(entry.path().join("cmdline")).ok()?;
            line.split(|&byte| byte == 0)
                .any(|candidate| candidate == argument)
                .then_some(pid)
        })
        .collect()
}

/// how often a bounded wait looks again.
const POLL: Duration = Duration::from_millis(20);

/// whether a lock request on the file with inode `inode` is waiting, as `/proc/locks` lists it. a
/// blocked request's line has `->` before its type. a test forces an order on two holders by it.
pub fn lock_waited_on(inode: u64) -> bool {
    let locks = std::fs::read_to_string("/proc/locks").expect("Linux lists its locks");
    locks.lines().any(|line| {
        line.contains("->")
            && line
                .split_whitespace()
                .any(|field| field.rsplit(':').next() == Some(&inode.to_string()))
    })
}

/// whether `done` holds within `limit`, looked at every 20 ms.
pub fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let tries = limit.as_millis() / POLL.as_millis();
    (0..tries.max(1)).any(|_| {
        std::thread::sleep(POLL);
        done()
    })
}

/// drives `run` until `done` holds, looking every 20 ms, and fails if `run` ends first. a test
/// that acts on a run while it's under way waits for it this way.
pub async fn while_running<F>(mut run: std::pin::Pin<&mut F>, mut done: impl FnMut() -> bool)
where
    F: std::future::Future,
    F::Output: std::fmt::Debug,
{
    while !done() {
        tokio::select! {
            ended = &mut run => panic!("the run ended before the test could act on it: {ended:?}"),
            () = tokio::time::sleep(POLL) => {}
        }
    }
}

/// waits up to ten seconds for every process carrying `marker` to be gone, and fails naming the
/// ones that outlived what should have ended them.
pub fn assert_all_gone(marker: &str) {
    let gone = within(Duration::from_secs(10), || running(marker).is_empty());
    assert!(
        gone,
        "processes outlived their owner: {:?}",
        running(marker)
    );
}

/// whether a process carrying `marker` is still there after `limit`, as one that outlives what
/// should have ended it is. any still there are killed, and must then go.
pub fn outlived(marker: &str, limit: Duration) -> bool {
    let gone = within(limit, || running(marker).is_empty());
    for pid in running(marker) {
        // SAFETY: kill takes plain values. the pid carries the test's own marker.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
    assert_all_gone(marker);
    !gone
}

/// the arguments that make a libtest binary run only its ignored test `name`, alone on one thread
/// and printing what it prints. it's how a test runs part of itself in a process of its own, or
/// as a sandboxed program.
pub fn only_ignored(name: &str) -> [&str; 5] {
    [
        "--exact",
        name,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]
}

/// the part of a child test's `stdout` from `prefix` on, in the first line that holds it. a child
/// test's line can follow its own test header on one line. libtest writes the header before a
/// test's output when it runs one test thread, as on one CPU.
pub fn line_from<'a>(stdout: &'a str, prefix: &str) -> Option<&'a str> {
    stdout
        .lines()
        .find_map(|line| line.find(prefix).map(|at| &line[at..]))
}

/// this test binary, set to run only its ignored test `name`.
pub fn rerun(name: &str) -> std::process::Command {
    let mut command = std::process::Command::new(
        std::env::current_exe().expect("a test binary knows where it is"),
    );
    command.args(only_ignored(name));
    command
}

/// where Linux mounts the memory filesystem a Shikumi memory root is made on, as Shikumi names it.
pub use shikumi_state::memory::MOUNT as MEMORY;

/// has `command` run in a user and mount namespace of its own, where the user is root and a
/// memory filesystem of `bytes` is mounted over [`MEMORY`], so a test gives Shikumi's memory root
/// a size of its choosing without touching the machine's. root there is the user outside it, so
/// what the user owns stays theirs, and root can [`resize_memory`] later. a non-root uid would
/// lose the namespace's capabilities at its exec, and with them the mount.
pub fn with_memory(command: &mut std::process::Command, bytes: u64) {
    in_namespace(command, Some(bytes));
}

/// has `command` run in a user and mount namespace of its own, where the user is root, as
/// [`with_memory`] says, with a memory filesystem of `memory` bytes mounted over [`MEMORY`] if
/// it's given. it's the namespace a test that mounts or unshares as root starts from.
pub fn in_namespace(command: &mut std::process::Command, memory: Option<u64>) {
    use rustix::mount::{MountFlags, MountPropagationFlags};
    use std::os::unix::process::CommandExt;
    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    // made before the fork, so the hook between fork and exec allocates nothing.
    let uid_map = format!("0 {uid} 1");
    let gid_map = format!("0 {gid} 1");
    let mount_point = std::ffi::CString::new(MEMORY).expect("the mount point holds no NUL");
    let size = memory.map(|bytes| {
        std::ffi::CString::new(format!("size={bytes},mode=1777")).expect("a size holds no NUL")
    });
    let hook = move || {
        let namespaces =
            rustix::thread::UnshareFlags::NEWUSER | rustix::thread::UnshareFlags::NEWNS;
        // SAFETY: the flags don't unshare the file table, which is all unshare_unsafe asks of
        // its caller, and the child is single-threaded, as a new user namespace needs.
        unsafe { rustix::thread::unshare_unsafe(namespaces) }?;
        write_proc(c"/proc/self/uid_map", uid_map.as_bytes())?;
        write_proc(c"/proc/self/setgroups", b"deny")?;
        write_proc(c"/proc/self/gid_map", gid_map.as_bytes())?;
        // private, so a mount here never reaches the parent's namespace.
        rustix::mount::mount_change(
            c"/",
            MountPropagationFlags::REC | MountPropagationFlags::PRIVATE,
        )?;
        if let Some(size) = &size {
            rustix::mount::mount(
                c"tmpfs",
                mount_point.as_c_str(),
                c"tmpfs",
                MountFlags::empty(),
                size.as_c_str(),
            )?;
        }
        Ok(())
    };
    // SAFETY: the hook runs between fork and exec and makes only system calls, unshare, open,
    // write, close and mount, which are async-signal-safe, on data made before the fork, passed
    // as C strings so none is copied.
    unsafe { command.pre_exec(hook) };
}

/// in a test [`rerun_with_memory`] runs, mounts a memory filesystem of `bytes` at `at`, an
/// empty directory, beside the one over [`MEMORY`]. it's for a test that hands Shikumi a memory
/// root other than the one at [`MEMORY`], and checks nothing reaches that one. the mount goes with
/// the namespace.
pub fn mount_memory(at: &std::path::Path, bytes: u64) -> std::io::Result<()> {
    let size =
        std::ffi::CString::new(format!("size={bytes},mode=0700")).expect("a size holds no NUL");
    rustix::mount::mount(
        "tmpfs",
        at,
        "tmpfs",
        rustix::mount::MountFlags::empty(),
        size.as_c_str(),
    )
    .map_err(std::io::Error::from)
}

/// in a test [`rerun_with_memory`] runs, makes `/proc` read-only for the test and what it starts,
/// so a user namespace can be made and never mapped, as where a machine refuses its capabilities.
/// the mount goes with the namespace.
pub fn read_only_proc() -> std::io::Result<()> {
    use rustix::mount::MountFlags;
    // with what's mounted below it, which a namespace of less privilege can't take apart.
    rustix::mount::mount_bind_recursive("/proc", "/proc")?;
    rustix::mount::mount_remount(
        "/proc",
        MountFlags::BIND
            | MountFlags::RDONLY
            | MountFlags::NOSUID
            | MountFlags::NODEV
            | MountFlags::NOEXEC,
        c"",
    )?;
    Ok(())
}

/// in a test [`rerun_with_memory`] runs, the size of the memory filesystem its namespace mounted
/// over [`MEMORY`], which [`in_memory_of_its_own`] checks for.
const MEMORY_GIVEN: &str = "SHIKUMI_TESTING_MEMORY";

/// this test binary, set to run only its ignored test `name`, in the namespace [`with_memory`]
/// makes, told the size it was given.
pub fn rerun_with_memory(name: &str, bytes: u64) -> std::process::Command {
    let mut command = rerun(name);
    with_memory(&mut command, bytes);
    command.env(MEMORY_GIVEN, bytes.to_string());
    command
}

/// stops the test that calls it, saying why, unless it runs where [`rerun_with_memory`] runs it,
/// with [`MEMORY`] the memory filesystem of its own it was given. run any other way, as
/// `--run-ignored all` runs every ignored test, [`MEMORY`] is the machine's, which the test would
/// write. the size is checked as well as the variable, since a memory filesystem the size of the
/// one asked for is the namespace's own, and the variable alone could reach a test from a shell.
pub fn in_memory_of_its_own() {
    let test = std::thread::current()
        .name()
        .unwrap_or("this test")
        .to_owned();
    let given = std::env::var(MEMORY_GIVEN).ok();
    let Some(given) = given.as_deref().and_then(|given| given.parse::<u64>().ok()) else {
        panic!(
            "{test} runs only in a namespace with a memory filesystem of its own over {MEMORY}, \
             as the test that names it runs it through `passes_with_memory`; run any other way, \
             {MEMORY} is the machine's, so it stops before writing there"
        );
    };
    let size =
        shikumi_state::memory::space_at(std::path::Path::new(MEMORY)).map(|space| space.size);
    assert_eq!(
        size,
        Some(given),
        "{test} was told it has a {given}-byte memory filesystem over {MEMORY}, and that isn't \
         what's mounted there, so it stops before writing the machine's"
    );
}

/// runs this test binary's ignored test `test` as [`rerun_with_memory`] does, and fails with what
/// it printed if it fails, or if it didn't run, as a name that matches no test wouldn't.
pub fn passes_with_memory(test: &str, bytes: u64) {
    passes(rerun_with_memory(test, bytes), test);
}

/// runs this test binary's ignored test `test` in a process of its own, with `marker` set in its
/// environment, which the test checks for so it runs only there, and fails as
/// [`passes_with_memory`] does. for a test that changes its process, such as its limits.
pub fn passes_alone(test: &str, marker: &str) {
    let mut command = rerun(test);
    command.env(marker, "1");
    passes(command, test);
}

/// runs this test binary's ignored test `test` as [`passes_with_memory`] does, its home and XDG
/// directories in `home` too. for a test of a whole command, which finds the user's directories and
/// memory root itself.
pub fn passes_at_home(test: &str, home: &std::path::Path, bytes: u64) {
    let mut command = rerun_with_memory(test, bytes);
    command
        // cargo reads every config above where it's run from.
        .current_dir(home)
        .env("HOME", home)
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"));
    passes(command, test);
}

/// runs `command`, a rerun of the ignored test `test`, and fails with what it printed unless it
/// ran that one test and it passed.
fn passes(mut command: std::process::Command, test: &str) {
    let ran = command
        .output()
        .unwrap_or_else(|error| panic!("{test} couldn't start in a process of its own: {error}"));
    let (stdout, stderr) = (
        String::from_utf8_lossy(&ran.stdout),
        String::from_utf8_lossy(&ran.stderr),
    );
    assert!(
        ran.status.success() && stdout.contains("1 passed"),
        "{test} failed in a process of its own, {}:\n{stdout}\n{stderr}",
        ran.status
    );
    // what the test reports, as its own output would be shown.
    print!("{stdout}");
}

/// sets this process's limit on open descriptors, soft and hard, none being no limit.
pub fn set_descriptor_limit(soft: Option<u64>, hard: Option<u64>) {
    rustix::process::setrlimit(
        rustix::process::Resource::Nofile,
        rustix::process::Rlimit {
            current: soft,
            maximum: hard,
        },
    )
    .expect("a process may lower its own limit, and raise its soft one to its hard one");
}

/// mounts the memory filesystem [`with_memory`] made again at `bytes`, from inside its namespace,
/// as a machine whose memory ran short would have it. it can't go below what's in it.
pub fn resize_memory(bytes: u64) -> std::io::Result<()> {
    rustix::mount::mount_remount(
        MEMORY,
        rustix::mount::MountFlags::empty(),
        format!("size={bytes}"),
    )?;
    Ok(())
}

/// writes `bytes` to the file at `path` with the system calls alone, for a hook between fork and
/// exec.
fn write_proc(path: &std::ffi::CStr, bytes: &[u8]) -> std::io::Result<()> {
    use rustix::fs::{Mode, OFlags};
    let file = rustix::fs::open(path, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())?;
    // a short write fails without allocating its error, as the hook has to.
    if rustix::io::write(&file, bytes)? != bytes.len() {
        return Err(std::io::ErrorKind::WriteZero.into());
    }
    Ok(())
}

/// set in a test binary's environment once it has execed itself, as [`exec_again`] says.
const EXECED: &str = "SHIKUMI_TEST_EXECED_AGAIN";

/// execs `exe`, this test binary, again with the arguments it was run with, once, and returns in
/// the process that did. a death signal belongs to the thread a program was execed as, and libtest
/// runs a test on another of its threads, so a test that has to be the thread its process runs as,
/// such as a probe that clears a death signal, execs itself from there.
pub fn exec_again(exe: &std::ffi::OsStr) {
    if std::env::var_os(EXECED).is_some() {
        return;
    }
    let error = std::os::unix::process::CommandExt::exec(
        std::process::Command::new(exe)
            .args(std::env::args_os().skip(1))
            .env(EXECED, "1"),
    );
    panic!("the test binary couldn't exec itself again: {error}");
}

/// the most memory this process has held at once, in bytes. it says something about one test only
/// where each test is a process of its own, as under nextest. tests sharing a process share it.
pub fn peak_rss() -> u64 {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage fills the rusage it's given, which is zeroed and as large as it needs.
    let read = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    assert_eq!(
        read,
        0,
        "getrusage failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: getrusage returned 0, so it filled the struct.
    let usage = unsafe { usage.assume_init() };
    // getrusage reports kilobytes on Linux.
    u64::try_from(usage.ru_maxrss).expect("a peak is never negative") * 1024
}

/// each other thread of this process that isn't asleep, by its name and scheduler state. one that's
/// ready and has no CPU yet is among them.
pub fn awake() -> Vec<String> {
    let own = rustix::thread::gettid().to_string();
    std::fs::read_dir("/proc/self/task")
        .expect("/proc lists this process's threads")
        .flatten()
        .filter(|task| task.file_name() != own.as_str())
        // a thread that has ended since it was listed is doing nothing.
        .filter_map(|task| {
            let stat = std::fs::read(task.path().join("stat")).ok()?;
            let state = state_in(&stat).filter(|&state| state != 'S')?;
            let name = std::fs::read_to_string(task.path().join("comm")).ok()?;
            Some(format!("{} ({state})", name.trim_end()))
        })
        .collect()
}

/// the scheduler state in `stat`, a process's or thread's.
fn state_in(stat: &[u8]) -> Option<char> {
    shikumi_parallel::sched::stat_fields(stat)
        .and_then(|(_, mut fields)| fields.next()?.first().copied())
        .map(char::from)
}

/// the scheduler state of the process or thread whose /proc directory is `dir`, such as
/// `/proc/<pid>` or `/proc/self/task/<tid>`, as proc(5)'s third field in its `stat`. `S` is asleep
/// in a blocking call, `T` stopped.
pub fn scheduler_state(dir: impl AsRef<Path>) -> char {
    let path = dir.as_ref().join("stat");
    let stat =
        std::fs::read(&path).unwrap_or_else(|error| panic!("reading {}: {error}", path.display()));
    state_in(&stat).unwrap_or_else(|| {
        panic!(
            "{} holds no state after its name: {}",
            path.display(),
            String::from_utf8_lossy(&stat)
        )
    })
}

/// the futex word the thread whose /proc directory is `dir` sleeps on, when it's in a futex wait.
/// it's read from proc(5)'s `syscall`, whose first field is the call's number and whose second
/// its first argument, the word's address. none for a thread in any other call, or running.
pub fn futex_word(dir: impl AsRef<Path>) -> Option<usize> {
    let syscall = std::fs::read_to_string(dir.as_ref().join("syscall")).ok()?;
    let mut fields = syscall.split_whitespace();
    let number = fields.next()?.parse::<libc::c_long>().ok()?;
    let word = fields.next()?.strip_prefix("0x")?;
    (number == libc::SYS_futex)
        .then(|| usize::from_str_radix(word, 16).ok())
        .flatten()
}

/// the one line of `source` that starts with `text`, past its indent. it's where a call a test
/// looks for in a trace was made, read from the source the test was compiled with. `text` that
/// starts more than one line is refused, since which of them the test meant would turn on their
/// order.
pub fn line_of(source: &str, text: &str) -> u32 {
    let mut starting = source
        .lines()
        .enumerate()
        .filter(|(_, line)| line.trim_start().starts_with(text))
        .map(|(at, _)| at + 1);
    let at = starting
        .next()
        .unwrap_or_else(|| panic!("no line starts with {text:?}"));
    if let Some(also) = starting.next() {
        panic!("lines {at} and {also} both start with {text:?}; name one by more of its text");
    }
    u32::try_from(at).expect("a source file has fewer lines than u32 holds")
}

/// [`line_of`] for a call that has to run off the runtime's thread, refused unless the line starts
/// a job on shikumi-parallel's pools, whose own tests show such a job runs there under its site. a
/// trace has a job's wait only where a task waited on it, and one that ends before its first poll
/// leaves none, so a test reads the routing here and holds the trace to at most one job a call.
pub fn job_line_of(source: &str, text: &str) -> u32 {
    let line = line_of(source, text);
    // each call that starts one job under its own call's site. `start_blocking_from` starts its
    // job under a site it's given, so the line it's on isn't the job's.
    let starts = source.lines().nth(line as usize - 1).is_some_and(|code| {
        [
            "shikumi_parallel::run(",
            "shikumi_parallel::free(",
            "shikumi_parallel::blocking(",
            "shikumi_parallel::start_blocking(",
            "shikumi_parallel::process::spawn(",
            "shikumi_parallel::process::spawn_after(",
            "shikumi_parallel::process::output(",
            "shikumi_parallel::process::status(",
        ]
        .iter()
        .any(|job| code.contains(job))
    });
    assert!(
        starts,
        "line {line}, starting {text:?}, starts no job on shikumi-parallel's pools"
    );
    line
}

/// sets the mtime of the file at `path` to `at`. its ctime becomes now, which no test can set.
pub fn set_mtime(path: &Path, at: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(at))
        .unwrap_or_else(|error| panic!("setting {}'s mtime: {error}", path.display()));
}

/// returns once a file written now in `directory` would take a time after both of `path`'s, its
/// mtime and its ctime. a file system stamps from a clock that ticks coarsely, so a write right
/// after another can take the same time, and a test that needs a later run to begin strictly
/// after a change waits for the clock instead of hoping it moved.
pub fn after(path: &Path, directory: &Path) {
    use std::os::unix::fs::MetadataExt;
    let times = |path: &Path| {
        let metadata = std::fs::symlink_metadata(path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        (
            (metadata.mtime(), metadata.mtime_nsec()),
            (metadata.ctime(), metadata.ctime_nsec()),
        )
    };
    let (mtime, ctime) = times(path);
    let probe = directory.join(format!(".shikumi-clock-{}", std::process::id()));
    loop {
        std::fs::write(&probe, []).unwrap_or_else(|error| panic!("{}: {error}", probe.display()));
        let (now, _) = times(&probe);
        if now > mtime && now > ctime {
            break;
        }
        std::thread::yield_now();
    }
    let _ = std::fs::remove_file(&probe);
}

#[cfg(test)]
mod tests {
    use super::*;

    // a thread parked in a blocking call reads as asleep however its name reads, one holding a
    // space and a `)` included. a parse that took the first `)` would read the name's tail.
    #[test]
    fn a_scheduler_state_is_read_after_the_name_whatever_the_name_holds() {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (tid_sent, tid) = std::sync::mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("a ) b".to_owned())
            .spawn(move || {
                tid_sent
                    .send(rustix::thread::gettid().as_raw_nonzero())
                    .unwrap();
                released.recv().ok();
            })
            .unwrap();
        let tid = tid.recv().unwrap();
        let dir = format!("/proc/self/task/{tid}");
        let name = std::fs::read_to_string(format!("{dir}/comm")).unwrap();
        assert_eq!(name.trim_end(), "a ) b");
        assert!(
            within(Duration::from_secs(10), || scheduler_state(&dir) == 'S'),
            "the parked thread never read as asleep: {}",
            scheduler_state(&dir)
        );
        drop(release);
        thread.join().unwrap();
    }

    // markers end in the test process's PID, and test runs share a machine. one whose PID is 123
    // must not find a process that carries 1234's marker, or a run reports processes that outlived
    // their owner when they belong to another run.
    #[test]
    fn a_marker_matches_only_its_own_entry() {
        let environ = format!("PATH=/bin\0{MARKER}=owned-1234\0HOME=/home\0");
        assert!(carries(environ.as_bytes(), "owned-1234"));
        assert!(
            !carries(environ.as_bytes(), "owned-123"),
            "a marker matched another run's marker it's a prefix of"
        );
        assert!(!carries(b"OTHER=owned-123\0", "owned-123"));
    }

    // a call is read as a job only where its line starts one on shikumi-parallel's pools. a call
    // moved back onto the runtime's thread fails its test by name.
    #[test]
    fn a_job_line_is_one_that_starts_a_pool_job() {
        let source =
            "fn f() {\n    let a = shikumi_parallel::run(|| 1);\n    let b = inline(|| 2);\n}\n";
        assert_eq!(job_line_of(source, "let a ="), 2);
        let inline = std::panic::catch_unwind(|| job_line_of(source, "let b ="));
        assert!(
            inline.is_err(),
            "a call that starts no pool job was read as one"
        );
    }

    // text that starts two lines names neither, whichever comes first.
    #[test]
    fn text_that_starts_two_lines_is_refused() {
        let source = "let a = shikumi_parallel::run(|| 1);\nlet a = 2;\n";
        let refused = std::panic::catch_unwind(|| line_of(source, "let a ="));
        assert!(refused.is_err(), "the first of two lines was taken");
        assert_eq!(line_of(source, "let a = 2"), 2);
    }

    // every call that starts one job under its own site is read as one.
    #[test]
    fn each_call_that_starts_one_job_is_a_job_line() {
        let source = "let a = shikumi_parallel::free(value);\n\
                      let b = shikumi_parallel::start_blocking(|| 1);\n\
                      let c = shikumi_parallel::process::spawn_after(command, kill, || ());\n";
        for (text, line) in [("let a =", 1), ("let b =", 2), ("let c =", 3)] {
            assert_eq!(job_line_of(source, text), line, "{text}");
        }
    }
}
