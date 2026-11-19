//! a lock many holders share and one worker takes whole, a chunk at a time, that keeps no sharer
//! waiting past the chunk in progress.
//!
//! a bare `flock` won't do it: a worker that lets its lock go and takes it again at once is
//! usually running when the kernel wakes the sharers waiting for it, so it gets the lock again
//! first, chunk after chunk, and a sharer waits for all of them. so a sharer holds a second lock,
//! the queue, shared from before it asks for the first until it has it, and a worker that has the
//! first whole checks the queue before its chunk: a sharer waiting there gets the first back, and
//! the worker waits until every such sharer is in before it asks again. the worker never holds
//! the queue while it waits for the first, so a sharer that comes later waits only for the chunk
//! in progress, never for the other sharers.
//!
//! a chunk's one call can stall in the kernel for as long as the filesystem takes, so a sharer
//! that may not wait that long asks with a patience: past it, it goes on holding only the queue,
//! which keeps the worker from starting another chunk until it lets go, while the stalled call
//! finishes beside it. a worker that can stop between the steps of its chunk asks [`Whole::wanted`]
//! before each. a worker that may not wait for sharers to leave a gap asks for the lock whole
//! with a patience of its own, and goes without it past that. a worker whose steps may not run
//! beside sharers at all holds no lock: it looks, with [`Look::idle`], before each step, and
//! stops at the first look that finds a sharer.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::lock::open;

/// the lock at a path, and its queue beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turns {
    lock: PathBuf,
    queue: PathBuf,
}

/// a sharer's hold until it's dropped: the lock shared, or, for one whose patience ran out, the
/// queue shared in its place.
#[derive(Debug)]
pub struct Shared(Held);

#[derive(Debug)]
enum Held {
    Lock(File),
    /// the queue, held shared for the lock it stands in for.
    Queue {
        _held: File,
    },
}

/// the lock held whole until it's dropped.
#[derive(Debug)]
pub struct Whole {
    _held: File,
    /// the queue, unlocked, to look at for a waiting sharer.
    queue: File,
}

/// the lock and its queue held open, by a worker that steps beside the lock's sharers only while
/// there are none, to look before each step.
#[derive(Debug)]
pub struct Look {
    lock: File,
    queue: File,
}

/// how long a holder that asks with a patience waits between looks at the lock.
const LOOK: Duration = Duration::from_millis(1);

/// beside a lock, the suffix of its queue's name.
const QUEUE: &str = ".queue";

impl Turns {
    /// the lock at `lock`, with its queue beside it. both are made at their first use, with their
    /// directory.
    pub fn at(lock: &Path) -> Self {
        Self {
            lock: lock.to_owned(),
            queue: crate::beside(lock, QUEUE),
        }
    }

    /// the lock shared, past the chunk a worker holds it for, if one does. it blocks.
    pub fn share(&self) -> io::Result<Shared> {
        let queue = open(&self.queue)?;
        queue.lock_shared()?;
        let lock = open(&self.lock)?;
        lock.lock_shared()?;
        drop(queue);
        Ok(Shared(Held::Lock(lock)))
    }

    /// the lock shared, as [`Turns::share`] has it, if it comes within `patience`; past that, the
    /// queue held shared in its place, so the chunk in progress finishes beside the sharer and no
    /// other starts until it's dropped. it blocks for `patience` at most.
    pub fn share_within(&self, patience: Duration) -> io::Result<Shared> {
        let queue = open(&self.queue)?;
        queue.lock_shared()?;
        let lock = open(&self.lock)?;
        let until = Instant::now() + patience;
        loop {
            match lock.try_lock_shared() {
                Ok(()) => {
                    drop(queue);
                    return Ok(Shared(Held::Lock(lock)));
                }
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() >= until => {
                    return Ok(Shared(Held::Queue { _held: queue }));
                }
                Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(LOOK),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    /// the lock whole, once no sharer holds it or waits for it. it blocks.
    pub fn whole(&self) -> io::Result<Whole> {
        let (lock, queue) = (open(&self.lock)?, open(&self.queue)?);
        loop {
            lock.lock()?;
            match queue.try_lock() {
                Ok(()) => {
                    queue.unlock()?;
                    return Ok(Whole { _held: lock, queue });
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    // a sharer waits: it gets the lock, and this waits until it's in.
                    lock.unlock()?;
                    queue.lock()?;
                    queue.unlock()?;
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    /// the lock whole, as [`Turns::whole`] has it, if no sharer holds it or waits for it at some
    /// look within `patience`; none past that. sharers that hold it back to back leave a blocking
    /// worker no gap, since the kernel gives a waiting whole lock no turn before new shared ones.
    pub fn whole_within(&self, patience: Duration) -> io::Result<Option<Whole>> {
        let (lock, queue) = (open(&self.lock)?, open(&self.queue)?);
        let until = Instant::now() + patience;
        loop {
            match lock.try_lock() {
                Ok(()) => match queue.try_lock() {
                    Ok(()) => {
                        queue.unlock()?;
                        return Ok(Some(Whole { _held: lock, queue }));
                    }
                    // a sharer waits: it gets the lock first.
                    Err(std::fs::TryLockError::WouldBlock) => lock.unlock()?,
                    Err(std::fs::TryLockError::Error(error)) => return Err(error),
                },
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
            if Instant::now() >= until {
                return Ok(None);
            }
            std::thread::sleep(LOOK);
        }
    }

    /// the lock and its queue, opened for [`Look::idle`].
    pub fn look(&self) -> io::Result<Look> {
        Ok(Look {
            lock: open(&self.lock)?,
            queue: open(&self.queue)?,
        })
    }
}

impl Look {
    /// whether no sharer holds the lock or waits for it now, a sharer that went on past its
    /// patience among them. it never waits: it takes the lock whole for as long as two tries take
    /// and lets it go, so a sharer that asks meanwhile waits for no more than that.
    pub fn idle(&self) -> io::Result<bool> {
        match self.lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
        let queued = match self.queue.try_lock() {
            Ok(()) => self.queue.unlock().map(|()| false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        };
        self.lock.unlock()?;
        queued.map(|queued| !queued)
    }
}

impl Shared {
    /// runs `alone` with the lock held whole, if no other sharer holds it or waits for it now,
    /// and holds it shared again either way: turning a shared lock whole can let it go first
    /// when it fails. a sharer that went on without the lock is never alone, since a worker's
    /// chunk may still be running.
    pub fn alone<R>(&self, alone: impl FnOnce() -> io::Result<R>) -> io::Result<Option<R>> {
        let Held::Lock(lock) = &self.0 else {
            return Ok(None);
        };
        let done = match lock.try_lock() {
            Ok(()) => alone().map(Some),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        };
        lock.lock_shared()?;
        done
    }
}

impl Whole {
    /// whether a sharer waits for the lock now, which a worker that can stop between steps asks
    /// before each, letting it go at the next.
    pub fn wanted(&self) -> io::Result<bool> {
        match self.queue.try_lock() {
            Ok(()) => {
                self.queue.unlock()?;
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// where [`a_sharer_in_a_process_of_its_own`] finds the lock it shares.
    const LOCK_VARIABLE: &str = "SHIKUMI_TEST_TURNS_LOCK";
    /// how long a step of another process or thread may take before the test fails naming it.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(30);

    // run by the test below as a process of its own: shares the lock, says so, and holds it until
    // its stdin closes.
    #[test]
    #[ignore = "run by a_worker_lets_a_waiting_sharer_in_before_it_takes_the_lock_again"]
    fn a_sharer_in_a_process_of_its_own() {
        let lock = std::env::var_os(LOCK_VARIABLE).expect("the parent test names the lock");
        let shared = Turns::at(Path::new(&lock)).share().unwrap();
        println!("shared");
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut Vec::new()).unwrap();
        drop(shared);
    }

    /// whether the process `pid` is stopped, as the state in `/proc/<pid>/stat` says: the field
    /// after the name, which is in parentheses and may hold anything.
    fn stopped(pid: i32) -> bool {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        let after_name = &stat[stat.rfind(')').unwrap() + 1..];
        after_name.split_whitespace().next() == Some("T")
    }

    /// whether a lock request on the file with inode `inode` is waiting, as `/proc/locks` lists
    /// it: a blocked request's line has `->` before its type.
    fn waiting_on(inode: u64) -> bool {
        let locks = std::fs::read_to_string("/proc/locks").unwrap();
        locks.lines().any(|line| {
            line.contains("->")
                && line
                    .split_whitespace()
                    .any(|field| field.rsplit(':').next() == Some(&inode.to_string()))
        })
    }

    // the kernel lets a worker that gives its lock up and asks again at once get it back before
    // a sharer it woke, so a bare lock can keep a sharer waiting chunk after chunk. here the
    // sharer is a process the test stops while it waits, which forces that order: a worker that
    // doesn't check the queue takes the lock again first, every time, and one that does waits for
    // the sharer.
    #[test]
    fn a_worker_lets_a_waiting_sharer_in_before_it_takes_the_lock_again() {
        use std::io::BufRead;
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let turns = Turns::at(&path);
        let first = turns.whole().unwrap();
        let mut sharer = shikumi_testing::rerun("turns::tests::a_sharer_in_a_process_of_its_own")
            .env(LOCK_VARIABLE, &path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let queue = open(&turns.queue).unwrap();
        let queued = shikumi_testing::within(WAIT, || {
            let free = queue.try_lock().is_ok();
            if free {
                queue.unlock().unwrap();
            }
            !free
        });
        assert!(queued, "the sharer never queued for the lock");
        drop(queue);
        let raw = i32::try_from(sharer.id()).unwrap();
        let pid = rustix::process::Pid::from_raw(raw).expect("a child's pid isn't zero");
        rustix::process::kill_process(pid, rustix::process::Signal::STOP).unwrap();
        // stopped, its wait for the lock is given up until it's let go on, so nothing the kernel
        // does at the release can hand it the lock first: it holds only the queue.
        assert!(
            shikumi_testing::within(WAIT, || stopped(raw)),
            "the sharer never stopped"
        );
        drop(first);
        let order = AtomicU64::new(0);
        let worker_done = std::sync::atomic::AtomicBool::new(false);
        let queue_inode = std::fs::metadata(&turns.queue).unwrap().ino();
        let (worker_at, sharer_at) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let whole = turns.whole().unwrap();
                let at = order.fetch_add(1, Ordering::SeqCst);
                worker_done.store(true, Ordering::SeqCst);
                drop(whole);
                at
            });
            // the worker has either taken the lock or is waiting on the queue for the sharer.
            let lock_inode = std::fs::metadata(&path).unwrap().ino();
            let settled = shikumi_testing::within(WAIT, || {
                worker_done.load(Ordering::SeqCst)
                    || waiting_on(queue_inode)
                    || waiting_on(lock_inode)
            });
            assert!(
                settled,
                "the worker neither took the lock nor waited for it"
            );
            rustix::process::kill_process(pid, rustix::process::Signal::CONT).unwrap();
            let mut line = String::new();
            let mut out = std::io::BufReader::new(sharer.stdout.take().unwrap());
            while !line.contains("shared") {
                line.clear();
                assert_ne!(
                    out.read_line(&mut line).unwrap(),
                    0,
                    "the sharer ended unshared"
                );
            }
            let sharer_at = order.fetch_add(1, Ordering::SeqCst);
            drop(sharer.stdin.take());
            // read to its end, so its last lines don't meet a closed pipe.
            std::io::Read::read_to_end(&mut out, &mut Vec::new()).unwrap();
            (worker.join().unwrap(), sharer_at)
        });
        assert!(sharer.wait().unwrap().success());
        assert!(
            sharer_at < worker_at,
            "the worker took the lock again before the sharer that was waiting got it"
        );
    }

    // a worker with a patience goes without the lock while a sharer holds it throughout, and
    // takes it once the sharer lets go.
    #[test]
    fn a_worker_with_a_patience_goes_without_while_a_sharer_holds_on() {
        let directory = tempfile::tempdir().unwrap();
        let turns = Turns::at(&directory.path().join("lock"));
        let sharer = turns.share().unwrap();
        let patience = std::time::Duration::from_millis(20);
        assert!(turns.whole_within(patience).unwrap().is_none());
        drop(sharer);
        assert!(turns.whole_within(patience).unwrap().is_some());
    }

    // a sharer whose patience runs out while a worker holds the lock goes on holding the queue,
    // is never alone, and keeps the worker from taking the lock again until it lets go; with the
    // lock free it simply shares it.
    #[test]
    fn a_sharer_past_its_patience_goes_on_and_holds_the_worker_off() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let directory = tempfile::tempdir().unwrap();
        let turns = Turns::at(&directory.path().join("lock"));
        let worker = turns.whole().unwrap();
        let went_on = turns
            .share_within(std::time::Duration::from_millis(10))
            .unwrap();
        assert!(matches!(went_on.0, Held::Queue { .. }));
        assert_eq!(went_on.alone(|| Ok(1)).unwrap(), None);
        drop(worker);
        let released = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let next = scope.spawn(|| {
                let whole = turns.whole().unwrap();
                let after = released.load(Ordering::SeqCst);
                drop(whole);
                after
            });
            std::thread::sleep(std::time::Duration::from_millis(50));
            released.store(true, Ordering::SeqCst);
            drop(went_on);
            assert!(
                next.join().unwrap(),
                "the worker took the lock while a sharer that went on was in"
            );
        });
        let shared = turns
            .share_within(std::time::Duration::from_millis(10))
            .unwrap();
        assert!(matches!(shared.0, Held::Lock(_)));
    }

    // a look finds the lock idle only with no sharer in it or queued for it, a sharer that went
    // on past its patience included, and holds nothing after: a sharer that comes next gets in.
    #[test]
    fn a_look_is_idle_only_without_a_sharer_and_holds_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let turns = Turns::at(&directory.path().join("lock"));
        let look = turns.look().unwrap();
        assert!(look.idle().unwrap());
        let sharer = turns.share().unwrap();
        assert!(!look.idle().unwrap(), "a look missed a sharer in the lock");
        drop(sharer);
        let worker = turns.whole().unwrap();
        let went_on = turns
            .share_within(std::time::Duration::from_millis(10))
            .unwrap();
        drop(worker);
        assert!(
            !look.idle().unwrap(),
            "a look missed a sharer that went on past its patience"
        );
        drop(went_on);
        assert!(look.idle().unwrap());
        let shared = turns.share_within(std::time::Duration::ZERO).unwrap();
        assert!(
            matches!(shared.0, Held::Lock(_)),
            "a look kept the lock after it looked"
        );
    }

    // a sharer alone may take the lock whole for a moment and still holds it shared after; beside
    // another sharer it can't, and still holds it shared.
    #[test]
    fn a_sharer_is_alone_only_without_another() {
        let directory = tempfile::tempdir().unwrap();
        let turns = Turns::at(&directory.path().join("lock"));
        let one = turns.share().unwrap();
        assert_eq!(one.alone(|| Ok(1)).unwrap(), Some(1));
        let two = turns.share().unwrap();
        assert_eq!(one.alone(|| Ok(1)).unwrap(), None);
        drop(two);
        let worker = Turns::at(&directory.path().join("lock"));
        let lock = open(&worker.lock).unwrap();
        assert!(
            lock.try_lock().is_err(),
            "the sharer lost its lock after a failed try"
        );
        drop(one);
    }
}
