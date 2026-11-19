//! a lock file's lock, the one way Shikumi serializes across processes: the generations, a
//! worktree's ingest owner and the paths it adds, a slot's keep, the memory root's records and
//! upkeep, and the two locks [`crate::turns`] holds. the lock is the open file's, so it goes when
//! that file closes, a holder that dies included, and a second open of the same file in one
//! process conflicts with the first as another process's would.

use std::fs::File;
use std::io;
use std::path::Path;

/// the lock file at `path`, made if it isn't there, with its directory if that isn't either.
pub fn open(path: &Path) -> io::Result<File> {
    let opened = || {
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
    };
    match opened() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            opened()
        }
        opened => opened,
    }
}

/// the lock at `path` if it's free now, without waiting.
pub fn try_take(path: &Path) -> io::Result<Option<File>> {
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// the lock at `path`, waiting for whoever holds it; `on_wait` is called first if anyone does.
/// it blocks, so async code calls it off the runtime's workers.
pub fn take(path: &Path, on_wait: impl FnOnce()) -> io::Result<File> {
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            on_wait();
            file.lock()?;
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    Ok(file)
}

/// the lock at `path` shared with every other shared holder, waiting while anyone holds it
/// exclusively. it blocks, so async code calls it off the runtime's workers.
pub fn share(path: &Path) -> io::Result<File> {
    let file = open(path)?;
    file.lock_shared()?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a lock another holder has isn't free, and is once that holder lets it go, even within one
    // process, where each open is its own holder.
    #[test]
    fn a_held_lock_is_free_only_once_its_holder_lets_it_go() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("dir").join("lock");
        let held = try_take(&path).unwrap().expect("a new lock is free");
        assert!(try_take(&path).unwrap().is_none());
        let mut waited = false;
        let taker = std::thread::scope(|scope| {
            let taking = scope.spawn(|| take(&path, || waited = true));
            std::thread::sleep(std::time::Duration::from_millis(50));
            drop(held);
            taking.join().unwrap().unwrap()
        });
        assert!(waited, "the taker didn't say it waited");
        drop(taker);
        assert!(try_take(&path).unwrap().is_some());
    }

    // shared holders hold together, and an exclusive taker waits for every one of them.
    #[test]
    fn a_shared_lock_keeps_out_an_exclusive_taker_until_every_holder_goes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let (first, second) = (share(&path).unwrap(), share(&path).unwrap());
        assert!(try_take(&path).unwrap().is_none());
        drop(first);
        assert!(try_take(&path).unwrap().is_none());
        drop(second);
        assert!(try_take(&path).unwrap().is_some());
    }
}
