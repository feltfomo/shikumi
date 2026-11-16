//! what a build leaves to remove off every unit's path: whole trees renamed into a set-aside
//! directory inside a parent, for a remover that runs after the build, in the worktree's ingest
//! owner, to take. a worktree's sessions directory is one parent, holding the slots keeping a
//! session replaced; an engine's work directory is another, holding the run directories of each
//! build that returned. a rename is one entry changed where a removal is one per file, so setting
//! a tree aside costs a build what renaming it does, and the files go where no compile waits.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// in a parent, the directory trees are set aside into.
pub const SET_ASIDE: &str = ".set-aside";
/// in a parent, the lock one remover holds at a time, which stays, one file per parent.
pub const SET_ASIDE_LOCK: &str = ".set-aside.lock";

static NEXT: AtomicU64 = AtomicU64::new(0);

/// renames `path` into `parent`'s set-aside, under a name nothing else takes, making the directory
/// where it isn't, as after a remover emptied and removed it; whether there was anything at
/// `path`. `path` has to be on `parent`'s filesystem.
pub(crate) fn set_aside(parent: &Path, path: &Path) -> io::Result<bool> {
    let aside = parent.join(SET_ASIDE);
    let to = aside.join(format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    loop {
        match fs::rename(path, &to) {
            Ok(()) => return Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if fs::symlink_metadata(path).is_err() {
                    return Ok(false);
                }
                fs::create_dir_all(&aside)?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// whether anything is set aside in `parent`, for a remover to take: the directory is there only
/// while it holds something, since the remover takes it once empty.
pub fn has_set_aside(parent: &Path) -> bool {
    parent.join(SET_ASIDE).exists()
}

/// removes everything set aside in `parent`, and then the directory, under the set-aside lock,
/// which one remover holds at a time and a remover started later waits for, so a tree set aside
/// while one lists the directory is found by the next; a directory a tree was set aside into
/// meanwhile isn't empty, and stays. a remover killed part way leaves the rest to the next.
/// returns how many trees it removed.
pub fn remove_set_aside(parent: &Path) -> io::Result<usize> {
    let aside = parent.join(SET_ASIDE);
    if !aside.exists() {
        return Ok(0);
    }
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(SET_ASIDE_LOCK))?;
    lock.lock()?;
    let entries = match fs::read_dir(&aside) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut removed = 0;
    for entry in entries {
        let path = entry?.path();
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => shikumi_tree::remove_tree(&path)?,
            Ok(_) => fs::remove_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        removed += 1;
    }
    match fs::remove_dir(&aside) {
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            return Err(error);
        }
        _ => {}
    }
    drop(lock);
    Ok(removed)
}
