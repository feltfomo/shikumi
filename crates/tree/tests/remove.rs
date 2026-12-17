//! what removing a tree a program left does when the program is still changing it. the remover
//! never acts outside the tree, whatever a directory in it turns into while it walks.

use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

const TREE: &str = "SHIKUMI_REMOVE_TREE";
const VICTIM: &str = "SHIKUMI_REMOVE_VICTIM";

/// removes the tree its environment names and prints how that went. [`tracer`] runs it in a
/// process of its own, which it traces.
#[test]
#[ignore = "a child process of a_directory_swapped_for_a_link_mid_removal_leads_nowhere"]
fn remove_tree_child() {
    let Some(tree) = std::env::var_os(TREE).map(PathBuf::from) else {
        return;
    };
    println!("removed: {:?}", shikumi_tree::remove_tree(&tree));
}

/// runs [`remove_tree_child`] traced, swaps the tree's `d` for a link to the victim its
/// environment names, and prints what the remover printed and how many swaps it made. it's a
/// process of its own because a tracer waits for any of its children, which would take the
/// children of tests running beside it in one process.
#[test]
#[ignore = "a child process of a_directory_swapped_for_a_link_mid_removal_leads_nowhere"]
fn tracer() {
    let (Some(tree), Some(victim)) = (
        std::env::var_os(TREE).map(PathBuf::from),
        std::env::var_os(VICTIM).map(PathBuf::from),
    ) else {
        return;
    };
    let swapped = tree.join("d");
    let mut command = shikumi_testing::rerun("remove_tree_child");
    command
        .env(TREE, &tree)
        .stdout(std::process::Stdio::piped());
    let traced = || {
        // SAFETY: PTRACE_TRACEME takes no memory.
        match unsafe { libc::ptrace(libc::PTRACE_TRACEME, 0, 0, 0) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    };
    // SAFETY: the hook makes one system call, as a child may between the fork and the exec.
    unsafe { command.pre_exec(traced) };
    let mut child = command.spawn().unwrap();
    let mut out = child.stdout.take().unwrap();
    let pid = child.id() as libc::pid_t;
    let swaps = trace(pid, |path| {
        if Path::new(std::ffi::OsStr::from_bytes(path)).file_name() != Some("d".as_ref()) {
            return false;
        }
        // the directory moves aside, so the remover's descriptor for it, if it holds one, stays
        // good, and a link to the victim takes its name.
        std::fs::rename(&swapped, tree.join("moved")).unwrap();
        std::os::unix::fs::symlink(&victim, &swapped).unwrap();
        true
    });
    // the trace reaped the child, so this only lets go of its handle. what it printed is still
    // in the pipe.
    let _ = child.wait();
    let mut stdout = String::new();
    std::io::Read::read_to_string(&mut out, &mut stdout).unwrap();
    let line = shikumi_testing::line_from(&stdout, "removed: ").unwrap_or("no result");
    println!("traced: swaps {swaps}, {line}");
}

// a program still writing in a tree as it's removed can swap a directory in it for a link to
// anywhere the user can write, such as their home, between the remover looking at it and acting
// on it. the remover runs traced, and the swap is made the moment one of its calls has named the
// directory, so the remover's next step meets the link every time.
#[test]
fn a_directory_swapped_for_a_link_mid_removal_leads_nowhere() {
    let directory = tempfile::tempdir().unwrap();
    let tree = directory.path().join("tree");
    std::fs::create_dir_all(tree.join("d/inner")).unwrap();
    std::fs::write(tree.join("d/inner/file"), "in the tree").unwrap();
    let victim = directory.path().join("victim");
    std::fs::create_dir(&victim).unwrap();
    std::fs::write(victim.join("kept"), "outside the tree").unwrap();
    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = shikumi_testing::rerun("tracer")
        .env(TREE, &tree)
        .env(VICTIM, &victim)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = shikumi_testing::line_from(&stdout, "traced: ").unwrap_or_else(|| {
        panic!(
            "the tracer printed nothing: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert!(
        line.starts_with("traced: swaps 1,"),
        "the remover never named the directory: {line}"
    );
    let mode = std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777;
    let kept = victim.join("kept").exists();
    std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o700)).ok();
    assert!(
        mode == 0o755 && kept,
        "the remover acted through the link: the victim's mode is {mode:o} and its file {}: {line}",
        if kept { "stayed" } else { "went" }
    );
}

/// the system calls whose path argument the trace looks at, and which argument it is.
const PATH_CALLS: [(libc::c_long, usize); 6] = [
    (libc::SYS_statx, 1),
    (libc::SYS_newfstatat, 1),
    (libc::SYS_openat, 1),
    (libc::SYS_lstat, 0),
    (libc::SYS_stat, 0),
    (libc::SYS_open, 0),
];

/// traces `pid`, which asked to be traced and stops at its exec, and every thread it starts,
/// until it ends. when one of the calls in [`PATH_CALLS`] returns, `swap` is called with its path
/// once. it says whether it acted, and the count of times it did is returned.
fn trace(pid: libc::pid_t, mut swap: impl FnMut(&[u8]) -> bool) -> usize {
    let mut status = 0;
    // SAFETY: waitpid writes the status into a live local.
    let stopped = unsafe { libc::waitpid(pid, &mut status, 0) };
    assert_eq!(stopped, pid);
    let options = libc::PTRACE_O_TRACESYSGOOD | libc::PTRACE_O_TRACECLONE | libc::PTRACE_O_EXITKILL;
    // SAFETY: PTRACE_SETOPTIONS takes plain values for a stopped tracee.
    let set = unsafe { libc::ptrace(libc::PTRACE_SETOPTIONS, pid, 0, options) };
    assert_eq!(set, 0);
    let resume = |tid: libc::pid_t, signal: libc::c_int| {
        // SAFETY: PTRACE_SYSCALL takes plain values for a stopped tracee.
        unsafe { libc::ptrace(libc::PTRACE_SYSCALL, tid, 0, signal) };
    };
    resume(pid, 0);
    let mut named: std::collections::HashMap<libc::pid_t, Vec<u8>> = Default::default();
    let mut swaps = 0;
    loop {
        // SAFETY: waitpid writes the status into a live local.
        let tid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL) };
        if tid < 0 {
            return swaps;
        }
        if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
            if tid == pid {
                return swaps;
            }
            continue;
        }
        let signal = libc::WSTOPSIG(status);
        if signal != libc::SIGTRAP | 0x80 {
            // a new thread's first stop, an event, or a signal of the child's own, passed on.
            let passed = match signal {
                libc::SIGTRAP | libc::SIGSTOP => 0,
                other => other,
            };
            resume(tid, passed);
            continue;
        }
        let mut info = std::mem::MaybeUninit::<libc::ptrace_syscall_info>::zeroed();
        let size = std::mem::size_of::<libc::ptrace_syscall_info>();
        // SAFETY: the kernel writes at most `size` bytes into the live local.
        unsafe { libc::ptrace(libc::PTRACE_GET_SYSCALL_INFO, tid, size, info.as_mut_ptr()) };
        // SAFETY: zeroed is a valid value, and the kernel filled what it had.
        let info = unsafe { info.assume_init() };
        if info.op == libc::PTRACE_SYSCALL_INFO_ENTRY {
            // SAFETY: an entry stop fills the entry member.
            let entry = unsafe { info.u.entry };
            if let Some(&(_, at)) = PATH_CALLS.iter().find(|(nr, _)| entry.nr == *nr as u64) {
                named.insert(tid, read_string(tid, entry.args[at]));
            }
        } else if let Some(path) = named.remove(&tid)
            && swaps == 0
            && swap(&path)
        {
            swaps += 1;
        }
        resume(tid, 0);
    }
}

/// the NUL-terminated string at `address` in `tid`'s memory, read a word at a time.
fn read_string(tid: libc::pid_t, address: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    let word = std::mem::size_of::<libc::c_long>() as u64;
    for at in (0..4096).step_by(word as usize) {
        // SAFETY: PTRACE_PEEKDATA reads one word of a stopped tracee's memory, or fails.
        let read = unsafe { libc::ptrace(libc::PTRACE_PEEKDATA, tid, address + at, 0) };
        for byte in read.to_ne_bytes() {
            if byte == 0 {
                return bytes;
            }
            bytes.push(byte);
        }
    }
    bytes
}
