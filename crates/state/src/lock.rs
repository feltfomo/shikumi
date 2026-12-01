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

/// what a taker does once it holds a lock: nothing, or what its `on_wait` returned to call, such
/// as a trace's record of the take.
pub trait Held {
    fn held(self);
}

impl Held for () {
    fn held(self) {}
}

impl<F: FnOnce()> Held for F {
    fn held(self) {
        self()
    }
}

/// the lock at `path`, waiting for whoever holds it. `on_wait` is called with `path` as the take
/// starts, and what it returns once the lock is held, whether anyone held it or not: a take no one
/// contends still costs its open and its lock, so a taker with a trace records every take, which
/// lock and how long. it blocks, so async code calls it off the runtime's workers.
pub fn take<H: Held>(path: &Path, on_wait: impl FnOnce(&Path) -> H) -> io::Result<File> {
    let waiting = on_wait(path);
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => file.lock()?,
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    waiting.held();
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
        let mut held_after = false;
        let held_on = &mut held_after;
        let (waiting, waited) = std::sync::mpsc::channel();
        let taker = std::thread::scope(|scope| {
            let taking = scope.spawn(|| {
                take(&path, move |on| {
                    waiting.send(on.to_owned()).unwrap();
                    move || *held_on = true
                })
            });
            // the holder lets go only once the taker says it waits, so the taker can't find the
            // lock free however late it starts.
            let on = waited
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the taker didn't say it waited for the held lock");
            assert_eq!(on, path, "the taker said it waited for another lock");
            drop(held);
            taking.join().unwrap().unwrap()
        });
        assert!(held_after, "the taker didn't say it held the lock");
        // a lock taken at once calls the hook all the same, and says it's held.
        drop(taker);
        let (mut asked, mut held) = (false, false);
        let taker = take(&path, |_| {
            asked = true;
            || held = true
        })
        .unwrap();
        assert!(
            asked && held,
            "a free lock's take wasn't told: {asked} {held}"
        );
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
