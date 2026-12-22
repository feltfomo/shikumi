//! a lock file's lock, the one way Shikumi serializes across processes. the generations, a
//! worktree's ingest owner and the paths it adds, a slot's keep, the memory root's records and
//! upkeep, and the two locks [`crate::turns`] holds all take one. the lock is the open file's, so
//! it goes when that file closes, a holder that dies included. a second open of the same file in
//! one process conflicts with the first as another process's would.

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

/// what a taker does once it holds a lock. it's nothing, or what its `on_wait` returned to call,
/// such as a trace's record of the take. what that call returns is kept with the lock and dropped
/// just after the lock goes, so a trace's record of the hold ends at the release.
pub trait Held {
    type Holding: Send + Sync + 'static;
    fn held(self) -> Self::Holding;
}

impl Held for () {
    type Holding = ();
    fn held(self) {}
}

impl<F: FnOnce() -> R, R: Send + Sync + 'static> Held for F {
    type Holding = R;
    fn held(self) -> R {
        self()
    }
}

/// a held lock, the open file it's on, and what its taker keeps beside it until it lets it go.
#[derive(Debug)]
pub struct Lock {
    // fields drop in their order. the file closes, which lets the lock go, before what the taker
    // kept is dropped.
    file: File,
    _holding: Box<dyn std::any::Any + Send + Sync>,
}

/// a lock already held on a file, with nothing its taker keeps beside it.
impl From<File> for Lock {
    fn from(file: File) -> Self {
        Self {
            file,
            _holding: Box::new(()),
        }
    }
}

impl Lock {
    /// the file the lock is on, for a holder that hands it to another process or keeps it where a
    /// file is kept. what the taker kept goes now, so a trace's record of the hold ends here,
    /// where this process lets the lock out of its hands.
    pub fn into_file(self) -> File {
        self.file
    }
}

/// the lock at `path`, waiting for whoever holds it. `on_wait` is called with `path` as the take
/// starts, and what it returns once the lock is held, whether anyone held it or not. a take no
/// one contends still costs its open and its lock, so a taker with a trace records every take,
/// which lock and how long. it blocks, so async code calls it off the runtime's workers.
pub fn take<H: Held>(path: &Path, on_wait: impl FnOnce(&Path) -> H) -> io::Result<Lock> {
    let waiting = on_wait(path);
    let file = open(path)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => file.lock()?,
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    Ok(Lock {
        file,
        _holding: Box::new(waiting.held()),
    })
}

/// the lock at `path` shared with every other shared holder, waiting while anyone holds it
/// exclusively. it blocks, so async code calls it off the runtime's workers.
pub fn share(path: &Path) -> io::Result<File> {
    share_with(path, |_| ()).map(Lock::into_file)
}

/// [`share`], with `on_wait` called as [`take`] calls it.
pub fn share_with<H: Held>(path: &Path, on_wait: impl FnOnce(&Path) -> H) -> io::Result<Lock> {
    let waiting = on_wait(path);
    let file = open(path)?;
    file.lock_shared()?;
    Ok(Lock {
        file,
        _holding: Box::new(waiting.held()),
    })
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

    // what a taker kept beside a lock is dropped only once the lock is free, so a release it
    // records comes no earlier than the lock's.
    #[test]
    fn what_a_taker_kept_goes_only_once_its_lock_has() {
        struct Kept(std::path::PathBuf, std::sync::mpsc::Sender<bool>);
        impl Drop for Kept {
            fn drop(&mut self) {
                let free = try_take(&self.0).unwrap().is_some();
                self.1.send(free).unwrap();
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let (said, freed) = std::sync::mpsc::channel();
        let lock = take(&path, |at| {
            let kept = Kept(at.to_owned(), said);
            move || kept
        })
        .unwrap();
        assert!(freed.try_recv().is_err(), "what the taker kept went early");
        drop(lock);
        assert_eq!(freed.try_recv(), Ok(true), "the lock was held as it went");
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
