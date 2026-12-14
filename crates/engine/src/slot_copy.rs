//! a key's slot copied between the worktree's sessions directory on disk, where its sessions rest,
//! and its sessions directory in the memory root, where builds in memory work on them: into memory
//! as a run seeds, and back to disk once a build is done with it, by the upkeep or by a run on disk
//! that finds the key's newest session still in memory. why sessions are worked on in one place
//! and rest in the other is in docs/architecture/rust-incremental.md.
//!
//! a copy reads a slot as it was kept: each file is checked against the stats the slot was kept
//! with before it's copied and again after, so a slot a run writes meanwhile isn't copied half
//! written, and the copy's own stats are recorded as it lands, so the session it holds checks out
//! where it lands as it did where it was.

use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::warm;

/// what sees a copy reach each file and a removal take each step; nothing does but a test.
pub(crate) trait Watch {
    /// a slot's file at `source` checked against what was kept, about to be copied.
    fn copying(&self, _source: &Path) {}
    /// a step of the removal of the tree at `tree`, about to be taken.
    fn removing(&self, _tree: &Path) {}
}

#[derive(Debug)]
pub(crate) struct Unwatched;

impl Watch for Unwatched {}

/// beside a key's slot on disk, the suffix of its copy from memory until it takes the slot's place.
const COMING: &str = ".coming";

/// where the copy of `key`'s slot back to the sessions directory `sessions` is made.
pub(crate) fn coming(sessions: &Path, key: &str) -> PathBuf {
    sessions.join(format!("{key}{COMING}"))
}

/// one slot's copy in progress: each file is checked against the stats the source was kept with
/// before it's copied and again after, and the copy's stat taken once it's written, so landing the
/// slot needs neither walked again.
pub(crate) struct SlotCopy {
    source: PathBuf,
    /// the source's session, which the copy walks.
    pub(crate) session: PathBuf,
    copied: PathBuf,
    kept: shikumi_stat::StatCache<shikumi_stat::Nothing>,
    /// the source's stats file as the copy began, which a run that keeps or gives the slot back
    /// writes again.
    began: Option<Kept>,
    state: Copying,
}

/// a slot's stats file as it was read: its inode and when it was last written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kept {
    inode: u64,
    modified: SystemTime,
}

impl Kept {
    /// the stats file of the slot `slot`, none where it has none.
    pub(crate) fn of(slot: &Path) -> io::Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;
        match std::fs::metadata(slot.join(warm::STATS)) {
            Ok(meta) => Ok(Some(Self {
                inode: meta.ino(),
                modified: meta.modified()?,
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// how a slot's copy stands.
enum Copying {
    /// every file so far read as it was kept: how many, and each file of the copy, relative to
    /// its session, with the stat taken once it was written.
    AsKept {
        seen: usize,
        stats: Vec<(String, shikumi_stat::Stat)>,
    },
    /// a file didn't, so the slot isn't landed.
    Changed,
}

impl SlotCopy {
    /// the copy of the slot `source` into `copied`, none for a slot a run holds or that has no
    /// session.
    pub(crate) fn begin(source: &Path, copied: &Path) -> io::Result<Option<Self>> {
        let held = std::fs::symlink_metadata(source.join(warm::SEED)).is_ok();
        let session = source.join(warm::SESSION);
        if held || !session.is_dir() {
            return Ok(None);
        }
        std::fs::create_dir_all(copied.join(warm::SESSION))?;
        Ok(Some(Self {
            source: source.to_owned(),
            session,
            copied: copied.to_owned(),
            kept: warm::stats(source),
            began: Kept::of(source)?,
            state: Copying::AsKept {
                seen: 0,
                stats: Vec::new(),
            },
        }))
    }

    /// copies the entry at `path` in the source's session, checking a file against what was
    /// kept before the copy, and its source against the same stat after it; says whether the slot
    /// still reads as kept, past which nothing more of it is worth copying.
    pub(crate) fn step(
        &mut self,
        path: &Path,
        entry: &Entry,
        watch: &dyn Watch,
    ) -> io::Result<bool> {
        let Copying::AsKept { seen, stats } = &mut self.state else {
            return Ok(false);
        };
        let relative = path
            .strip_prefix(&self.session)
            .expect("a walk of the session hands out what's in it");
        let target = self.copied.join(warm::SESSION).join(relative);
        if entry.kind == EntryKind::Directory {
            // the walk hands out a directory before what's in it.
            std::fs::create_dir(&target)?;
            return Ok(true);
        }
        let name = relative.to_string_lossy();
        *seen += 1;
        if !self.kept.holds_one(&self.session, &name, &entry.stat)? {
            self.state = Copying::Changed;
            return Ok(false);
        }
        watch.copying(path);
        match entry.kind {
            EntryKind::Link => std::os::unix::fs::symlink(std::fs::read_link(path)?, &target)?,
            _ => {
                std::fs::copy(path, &target)?;
            }
        }
        // a run that starts during this step can write the source while it's read: a write
        // moves its ctime, so a source whose stat isn't the one the check passed may have been
        // copied half written. a write after this leaves a copy of the version that was kept.
        let after = std::fs::symlink_metadata(path).map(|meta| shikumi_stat::Stat::of(&meta));
        if after.ok() != Some(entry.stat) {
            self.state = Copying::Changed;
            return Ok(false);
        }
        let stat = shikumi_stat::Stat::of(&std::fs::symlink_metadata(&target)?);
        stats.push((name.into_owned(), stat));
        Ok(true)
    }

    /// records the copy's stats once every file the source was kept with was copied as it was,
    /// with the source's time of last use, which bounds the sessions directory by, and gives the
    /// source's stats file as the copy began; otherwise returns the copy, for the caller to
    /// remove.
    pub(crate) fn land(
        self,
        clock: &shikumi_stat::Clock,
    ) -> io::Result<Result<Option<Kept>, PathBuf>> {
        let Copying::AsKept { seen, mut stats } = self.state else {
            return Ok(Err(self.copied));
        };
        if seen != self.kept.len() {
            return Ok(Err(self.copied));
        }
        stats.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        warm::record_listed(&self.copied, clock, &stats)?;
        let used = std::fs::metadata(self.source.join(warm::STATS))?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(self.copied.join(warm::STATS))?
            .set_modified(used)?;
        Ok(Ok(self.began))
    }
}

/// copies the slot `source` into `copied` whole, timed by `clock` on `copied`'s filesystem, where
/// nothing writes `source` meanwhile, since the caller holds its key's lock: whether it landed. a
/// slot whose session no longer reads as kept isn't copied, and its copy goes.
pub(crate) fn copy_whole(
    source: &Path,
    copied: &Path,
    clock: &shikumi_stat::Clock,
) -> io::Result<bool> {
    let Some(mut slot) = SlotCopy::begin(source, copied)? else {
        return Ok(false);
    };
    for found in Walk::new(&slot.session) {
        let (path, entry) = found?;
        if !slot.step(&path, &entry, &Unwatched)? {
            break;
        }
    }
    match slot.land(clock)? {
        Ok(_) => Ok(true),
        Err(dropped) => {
            shikumi_tree::remove_tree(&dropped)?;
            Ok(false)
        }
    }
}

/// puts `key`'s copy at [`coming`] in place of its slot in the sessions directory `sessions` on
/// disk, setting the slot it replaces aside, and sets the slot in memory, `live`, aside in its
/// own sessions directory, under the key's lock, which the caller holds. `began` is the live
/// slot's stats file as its copy began: a live slot whose stats file isn't that any more was taken
/// or kept since, so its copy is stale, and goes instead. whether it took the slot's place.
pub(crate) fn write_back(
    live: &Path,
    sessions: &Path,
    key: &str,
    began: Option<Kept>,
) -> io::Result<bool> {
    let coming = coming(sessions, key);
    if Kept::of(live)? != began || std::fs::symlink_metadata(live.join(warm::SEED)).is_ok() {
        shikumi_tree::remove_tree(&coming)?;
        return Ok(false);
    }
    let slot = sessions.join(key);
    if std::fs::symlink_metadata(&slot).is_ok() {
        crate::aside::set_aside(sessions, &slot)?;
    }
    std::fs::rename(&coming, &slot)?;
    let live_sessions = live.parent().expect("a slot is in its sessions directory");
    crate::aside::set_aside(live_sessions, live)?;
    Ok(true)
}

/// what a walk found at an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Directory,
    File,
    Link,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Entry {
    pub(crate) kind: EntryKind,
    /// what `lstat` said of it.
    pub(crate) stat: shikumi_stat::Stat,
}

/// the entries below `top`, by their paths, a directory before what's in it. each directory on
/// the walk's way down is read as the walk goes, by the listing it keeps open, so handing out an
/// entry reads one name whatever a directory's width. links aren't followed, and a tree that's
/// gone has none.
#[derive(Debug)]
pub(crate) struct Walk {
    /// each directory from `top` down to the one being read, by its listing; the top's, before the
    /// walk starts, is opened on the first entry asked for.
    open: Vec<std::fs::ReadDir>,
    top: Option<PathBuf>,
}

impl Walk {
    pub(crate) fn new(top: &Path) -> Self {
        Self {
            open: Vec::new(),
            top: Some(top.to_owned()),
        }
    }

    /// the next entry and what it is, none once every one was handed out.
    fn found(&mut self) -> io::Result<Option<(PathBuf, Entry)>> {
        if let Some(top) = self.top.take() {
            match std::fs::read_dir(&top) {
                Ok(listed) => self.open.push(listed),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        while let Some(listing) = self.open.last_mut() {
            let Some(entry) = listing.next() else {
                self.open.pop();
                continue;
            };
            let entry = entry?;
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let path = entry.path();
            let kind = if meta.is_dir() {
                match std::fs::read_dir(&path) {
                    Ok(listed) => self.open.push(listed),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
                EntryKind::Directory
            } else if meta.file_type().is_symlink() {
                EntryKind::Link
            } else {
                EntryKind::File
            };
            let found = Entry {
                kind,
                stat: shikumi_stat::Stat::of(&meta),
            };
            return Ok(Some((path, found)));
        }
        Ok(None)
    }
}

impl Iterator for Walk {
    type Item = io::Result<(PathBuf, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        self.found().transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a walk hands out every entry once, by its path, a directory before what's in it, and a link
    // as itself.
    #[test]
    fn a_walk_hands_out_every_entry_once_a_directory_before_its_contents() {
        let directory = tempfile::tempdir().unwrap();
        let top = directory.path().join("top");
        std::fs::create_dir_all(top.join("a/b")).unwrap();
        std::fs::write(top.join("a/b/f"), "xyz").unwrap();
        std::fs::write(top.join("g"), "x").unwrap();
        std::os::unix::fs::symlink("g", top.join("link")).unwrap();
        let seen: Vec<(PathBuf, EntryKind)> = Walk::new(&top)
            .map(|found| {
                let (path, entry) = found.unwrap();
                (path.strip_prefix(&top).unwrap().to_owned(), entry.kind)
            })
            .collect();
        let at = |path: &str| {
            seen.iter()
                .position(|(relative, _)| relative == Path::new(path))
        };
        assert_eq!(seen.len(), 5, "{seen:?}");
        assert!(at("a").unwrap() < at("a/b").unwrap() && at("a/b").unwrap() < at("a/b/f").unwrap());
        assert_eq!(seen[at("link").unwrap()].1, EntryKind::Link);
    }
}
