//! what Shikumi's tests share, and only its tests: the static program that sandboxed units run, a
//! runtime to drive async code with, and a way to tell that every process a test started is gone.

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
