//! what Shikumi's tests share, and only its tests: the static program that sandboxed units run, a
//! runtime to drive async code with, a way to tell that every process a test started is gone, the
//! process's peak memory, and a file's mtime set by hand.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// the variable a test puts in a program's environment so its processes can be found later,
/// whatever they were started by.
pub const MARKER: &str = "SHIKUMI_TEST_MARKER";

/// a static busybox, whose whole closure is its own store path, so binding that one path is
/// everything a program run from it needs. the dev shell and the gate's nextest check name it in
/// `SHIKUMI_TEST_BUSYBOX`; a test that needs it fails without it rather than skipping.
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
/// whole value of [`MARKER`]: one marker can be a prefix of another run's.
fn carries(environ: &[u8], marker: &str) -> bool {
    let entry = format!("{MARKER}={marker}");
    environ
        .split(|&byte| byte == 0)
        .any(|candidate| candidate == entry.as_bytes())
}

/// waits up to ten seconds for every process carrying `marker` to be gone, and fails naming the
/// ones that outlived what should have ended them.
pub fn assert_all_gone(marker: &str) {
    let gone = (0..500).any(|_| {
        std::thread::sleep(Duration::from_millis(20));
        running(marker).is_empty()
    });
    assert!(
        gone,
        "processes outlived their owner: {:?}",
        running(marker)
    );
}

/// the most memory this process has held at once, in bytes. it says something about one test only
/// where each test is a process of its own, as under nextest; tests sharing a process share it.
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

/// sets the mtime of the file at `path` to `at`. its ctime becomes now, which no test can set.
pub fn set_mtime(path: &Path, at: std::time::SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(at))
        .unwrap_or_else(|error| panic!("setting {}'s mtime: {error}", path.display()));
}

/// returns once a file written now in `directory` would take a time after both of `path`'s, its
/// mtime and its ctime: a file system stamps from a clock that ticks coarsely, so a write right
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

    // markers end in the test process's PID, and test runs share a machine: one whose PID is 123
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
}
