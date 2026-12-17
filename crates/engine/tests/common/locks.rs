//! a lock file's state as the kernel's lock table lists it, so a test orders itself against a
//! build's takes, and names who holds one, without taking the lock itself, which would change
//! what the build finds.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// what the kernel's lock table says of a lock file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LockState {
    /// someone holds it.
    pub(crate) held: bool,
    /// a taker is blocked on it, so a planted holder may let go once the build waits for it,
    /// whatever the machine's load.
    pub(crate) waited_on: bool,
}

/// the lock at `path` as the kernel's lock table lists it, by the file's inode. a file that isn't
/// there has nothing.
pub(crate) fn state(path: &Path) -> LockState {
    let lines = listed(path);
    LockState {
        held: lines.iter().any(|line| !line.contains("->")),
        waited_on: lines.iter().any(|line| line.contains("->")),
    }
}

/// the kernel's lock table's lines for the file at `path`, by its inode, each naming a holder or a
/// blocked taker and its process. a file that isn't there has none.
pub(crate) fn listed(path: &Path) -> Vec<String> {
    let Ok(metadata) = std::fs::metadata(path) else {
        return Vec::new();
    };
    let inode = format!(":{} ", metadata.ino());
    std::fs::read_to_string("/proc/locks")
        .unwrap()
        .lines()
        .filter(|line| line.contains(&inode))
        .map(str::to_owned)
        .collect()
}
