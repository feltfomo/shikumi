//! the owned sandbox's part of an engine's work directory: each engine's own directory, holding its
//! run directories and its jobservers, and the lock beside it that says the
//! engine is running. [`layout`] is the one place that layout is named, so the engine that makes an
//! entry, the sweep that removes an ended engine's, and the tests that look at them agree on it.
//!
//! an engine's name is its pid and a random part: a pid alone is reused by the kernel and repeated
//! across PID namespaces, so two engines, or an engine and an ended one's leftovers, would share
//! names. anything in the work directory outside [`layout::ENGINES`] is no engine's here.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// the names of the work directory's entries for the owned sandbox.
pub mod layout {
    /// where every engine's directory and lock are, in the work directory.
    pub const ENGINES: &str = "engines";
    /// where a build hands its worktree's owner each session a run of it worked on in a directory
    /// of its own, in the work directory, each with a lock beside it named as an engine's is.
    pub const HANDED_SESSIONS: &str = "handed-sessions";
    /// a lock's name is its engine's, then this.
    pub const LOCK: &str = ".lock";
    /// where an engine's builds' directories are, in its directory, each holding the build's run
    /// directories by number.
    pub const STAGING: &str = "staging";
    /// an engine's jobserver's name, in its directory, is this and its number.
    pub const JOBSERVER: &str = "jobserver-";
    /// where a build that returned sets its run directories aside, in the work directory, and
    /// the lock their remover holds.
    pub use crate::aside::{SET_ASIDE, SET_ASIDE_LOCK};
}

use layout::{ENGINES, HANDED_SESSIONS, JOBSERVER, LOCK, STAGING};

/// one engine's place in the work directory, held by everything that writes there.
#[derive(Debug, Clone)]
pub(crate) struct WorkDir {
    claim: Arc<Claim>,
}

/// an engine's directory and its lock, a shared lock on the file beside the directory, held for
/// as long as anything of the engine's may write in the directory: the kernel drops it when the
/// process ends, however it ends, so a later engine knows the directory is left over. when the
/// last holder lets go, the engine ended cleanly, and both go.
#[derive(Debug)]
pub(crate) struct Claim {
    /// the work directory every engine's directory is in.
    root: PathBuf,
    dir: PathBuf,
    lock_path: PathBuf,
    _lock: File,
}

impl Drop for Claim {
    fn drop(&mut self) {
        // what's left is scratch, which the next engine's sweep removes if this doesn't.
        remove_engine(&self.dir, &self.lock_path);
    }
}

/// where the lock of the engine named `name` is, in `engines`.
fn lock_of(engines: &Path, name: &str) -> PathBuf {
    engines.join(format!("{name}{LOCK}"))
}

/// removes an engine's directory and, once that's gone, its lock: a lock is made first and
/// removed last, so a directory is never left without one.
fn remove_engine(dir: &Path, lock: &Path) {
    if shikumi_tree::remove_tree(dir).is_ok() {
        let _ = std::fs::remove_file(lock);
    }
}

impl WorkDir {
    /// this engine's build directory `number`, which holds that build's run directories.
    pub(crate) fn build_dir(&self, number: u64) -> PathBuf {
        self.claim.dir.join(STAGING).join(number.to_string())
    }

    /// the work directory every engine's directory is in, where a build that returned sets its
    /// run directories aside for a remover.
    pub(crate) fn root(&self) -> &Path {
        &self.claim.root
    }

    /// this engine's jobserver `number`.
    pub(crate) fn jobserver(&self, number: u64) -> PathBuf {
        self.claim.dir.join(format!("{JOBSERVER}{number}"))
    }

    /// the claim, for something that writes in the engine's directory after the engine itself may
    /// have let go, such as a removal left to run on its own.
    pub(crate) fn claim(&self) -> Arc<Claim> {
        self.claim.clone()
    }

    /// a directory of this engine's own named `name`, which goes with the engine.
    pub(crate) fn own(&self, name: &str) -> PathBuf {
        self.claim.dir.join(name)
    }

    /// claims a directory of this engine's own in the work directory `root`, under a name no
    /// other engine has, with its lock taken, then removes what engines that have ended left.
    pub(crate) fn claim_in(root: &Path) -> io::Result<Self> {
        let engines = root.join(ENGINES);
        std::fs::create_dir_all(&engines)?;
        let (name, lock_path, lock) = new_lock(&engines)?;
        let dir = engines.join(&name);
        std::fs::create_dir_all(dir.join(STAGING))?;
        let work = Self {
            claim: Arc::new(Claim {
                root: root.to_owned(),
                dir,
                lock_path,
                _lock: lock,
            }),
        };
        sweep(&engines, &name, |_| {});
        for ended in ended(&root.join(HANDED_SESSIONS), None) {
            remove_engine(&ended.dir, &ended.lock_path);
        }
        Ok(work)
    }

    /// makes a directory in [`HANDED_SESSIONS`] for a run to work in, with a lock beside it held
    /// shared, and gives it and its lock: the build hands both to the worktree's owner as they
    /// are, and the entry is the owner's to remove once it adopts it as a [`Handed`], or the next
    /// engine's once the lock's last holder has gone.
    pub(crate) fn handed_dir(&self) -> io::Result<(PathBuf, File)> {
        let handed = self.claim.root.join(HANDED_SESSIONS);
        std::fs::create_dir_all(&handed)?;
        let (name, lock_path, lock) = new_lock(&handed)?;
        let entry = handed.join(&name);
        if let Err(error) = std::fs::create_dir(&entry) {
            let _ = std::fs::remove_file(&lock_path);
            return Err(error);
        }
        Ok((entry, lock))
    }
}

/// a session handed to the worktree's owner in [`HANDED_SESSIONS`], as the owner holds it: it
/// removes the directory, then the lock, as it's dropped.
#[derive(Debug)]
pub(crate) struct Handed {
    pub(crate) dir: PathBuf,
    lock_path: PathBuf,
    _lock: File,
}

impl Handed {
    /// the entry at `dir`, whose lock is `lock`.
    pub(crate) fn adopt(dir: PathBuf, lock: File) -> io::Result<Self> {
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other(format!("{} isn't a handed session", dir.display())))?
            .to_owned();
        let handed = dir
            .parent()
            .ok_or_else(|| io::Error::other(format!("{} isn't a handed session", dir.display())))?;
        Ok(Self {
            lock_path: lock_of(handed, &name),
            dir,
            _lock: lock,
        })
    }
}

impl Drop for Handed {
    fn drop(&mut self) {
        remove_engine(&self.dir, &self.lock_path);
    }
}

/// a new name in `dir` with its lock made and held shared, as an engine's and a handed session's
/// are: a sweep can find the lock in the moment before it's taken, take it, and remove it; the
/// name then goes, and another is made.
fn new_lock(dir: &Path) -> io::Result<(String, PathBuf, File)> {
    loop {
        let name = format!("{}-{}", std::process::id(), random_part()?);
        let lock_path = lock_of(dir, &name);
        let lock = File::options()
            .create_new(true)
            .append(true)
            .open(&lock_path)?;
        if locked(&lock, &lock_path)? {
            return Ok((name, lock_path, lock));
        }
    }
}

/// whether `file`, the lock just made at `path`, is held shared, and is still the file there.
fn locked(file: &File, path: &Path) -> io::Result<bool> {
    file.lock_shared()?;
    is_at(file, path)
}

/// a random hex part for an engine's name, from the kernel's generator.
fn random_part() -> io::Result<String> {
    let mut bytes = [0u8; 8];
    std::io::Read::read_exact(&mut File::open("/dev/urandom")?, &mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// removes the directory and lock of every engine in `engines` but `mine` that has ended: one
/// whose lock can be taken alone has no engine holding it. a lock is the test, never a pid, which
/// is reused and means nothing across PID namespaces. a directory whose removal fails keeps its
/// lock file for the next sweep. a directory with no lock file beside it stays: an engine makes its
/// lock first and removes it last, so only something outside Shikumi, such as a cleaner of old
/// files, removed it, and its engine may well be running. `between` is called with each ended
/// engine's name once it's found ended and before its directory goes.
fn sweep(engines: &Path, mine: &str, mut between: impl FnMut(&str)) {
    for ended in ended(engines, Some(mine)) {
        between(&ended.name);
        remove_engine(&ended.dir, &ended.lock_path);
    }
}

/// an engine that has ended, found by its lock, which is held so no engine claims its name while
/// its directory goes.
pub(crate) struct Ended {
    name: String,
    pub(crate) dir: PathBuf,
    lock_path: PathBuf,
    _lock: File,
}

impl Ended {
    /// its directory has gone: its lock goes too, last, as an engine's does.
    pub(crate) fn gone(self) {
        let _ = std::fs::remove_file(&self.lock_path);
    }
}

/// every engine in `engines` but `mine` that has ended, as [`sweep`] tells them: for whoever
/// removes their directories a step at a time, such as the memory root's upkeep, which reaches a
/// dead build's run directories without waiting for an engine to claim that work directory again.
pub(crate) fn ended(engines: &Path, mine: Option<&str>) -> Vec<Ended> {
    let Ok(entries) = std::fs::read_dir(engines) else {
        return Vec::new();
    };
    let mut names = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        names.insert(name.strip_suffix(LOCK).unwrap_or(name).to_owned());
    }
    if let Some(mine) = mine {
        names.remove(mine);
    }
    let mut ended = Vec::new();
    for name in names {
        let lock_path = lock_of(engines, &name);
        let lock = File::options().append(true).open(&lock_path);
        let Ok(lock) = lock.and_then(|file| file.try_lock().map(|()| file).map_err(Into::into))
        else {
            continue;
        };
        ended.push(Ended {
            dir: engines.join(&name),
            name,
            lock_path,
            _lock: lock,
        });
    }
    ended
}

/// whether `file` is the file at `path` now.
fn is_at(file: &File, path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    match std::fs::metadata(path) {
        Ok(now) => Ok(now.dev() == held.dev() && now.ino() == held.ino()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a sweep can take a new engine's lock in the moment between the engine making it and taking
    // it, and remove it: the engine has to notice and claim another name, so no later sweep can
    // remove its directory while it runs.
    #[test]
    fn a_lock_a_sweep_took_first_is_made_again() {
        let directory = tempfile::tempdir().unwrap();
        let engines = directory.path().join(ENGINES);
        std::fs::create_dir_all(&engines).unwrap();
        let racing = lock_of(&engines, "racer");
        let made = File::options()
            .create_new(true)
            .append(true)
            .open(&racing)
            .unwrap();
        let mut taking = None;
        sweep(&engines, "sweeper", |name| {
            assert_eq!(name, "racer");
            let (racing, made) = (racing.clone(), made.try_clone().unwrap());
            // the new engine takes its lock now, and waits for the sweep to let go of it.
            taking = Some(std::thread::spawn(move || locked(&made, &racing).unwrap()));
            std::thread::sleep(std::time::Duration::from_millis(200));
        });
        let held_where_found = taking
            .expect("the sweep found the unheld lock")
            .join()
            .unwrap();
        assert!(
            !held_where_found,
            "the engine took a lock the sweep had removed, and would go on without one"
        );
    }

    // a session a build handed an owner that died is the next engine's to remove, as an ended
    // engine's directory is: its lock is free, so the sweep removes it and the lock. one whose owner
    // still holds its lock stays.
    #[test]
    fn a_handed_session_whose_owner_died_is_swept_and_a_held_one_stays() {
        let directory = tempfile::tempdir().unwrap();
        let handed = directory.path().join(layout::HANDED_SESSIONS);
        std::fs::create_dir_all(handed.join("dead/session")).unwrap();
        std::fs::write(handed.join("dead/session/state"), "x").unwrap();
        File::create(lock_of(&handed, "dead")).unwrap();
        std::fs::create_dir_all(handed.join("alive/session")).unwrap();
        let alive = File::create(lock_of(&handed, "alive")).unwrap();
        alive.lock_shared().unwrap();
        let work = WorkDir::claim_in(directory.path()).unwrap();
        assert!(
            !handed.join("dead").exists() && !lock_of(&handed, "dead").exists(),
            "a dead owner's handed session wasn't swept"
        );
        assert!(
            handed.join("alive").exists() && lock_of(&handed, "alive").exists(),
            "a handed session whose owner holds its lock was swept"
        );
        drop((work, alive));
    }

    // an engine's directory goes when everything holding its claim has let go, and its lock with
    // it, so a work directory doesn't keep one per engine that ever ran.
    #[test]
    fn a_claim_let_go_takes_its_directory_and_lock() {
        let directory = tempfile::tempdir().unwrap();
        let work = WorkDir::claim_in(directory.path()).unwrap();
        std::fs::create_dir_all(work.build_dir(0).join("0/out")).unwrap();
        let held = work.claim();
        drop(work);
        let engines = directory.path().join(ENGINES);
        assert_eq!(
            std::fs::read_dir(&engines).unwrap().count(),
            2,
            "the engine's directory went while something still held its claim"
        );
        drop(held);
        assert_eq!(std::fs::read_dir(&engines).unwrap().count(), 0);
    }
}
