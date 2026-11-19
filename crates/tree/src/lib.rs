//! what's done to a tree a program left or Shikumi made: removing it, whole or a bounded part at a
//! time, emptying a directory of it but for what the caller keeps, giving its owner back the
//! permissions a program took off it, making it read-only as a store path is, and copying a file
//! out of it. a program owns the tree, so it can take any permission off anything in it, and
//! while it still runs it can swap any directory for a link to anywhere its user can write. so
//! every walk here goes by descriptor: each entry is opened or acted on relative to its parent's
//! descriptor, never following a link, and a directory's owner permissions are put back through
//! its own descriptor, so nothing here ever reaches outside the tree.
//!
//! Shikumi removes every tree through [`remove_tree`], which the gate's `lint-removal` check holds;
//! its rule, in `tools/repo-check/src/removal.rs`, names the one exception. std's remover walks by
//! descriptor and follows no link too, but it never gives the owner back a permission, so a
//! directory a program made read-only stops it, and it holds a descriptor per level, so a tree
//! deeper than the process's descriptor limit stops it as well. a walk here holds two at once, and
//! a removal at most `KEPT_LISTINGS` listings and the top's parent.

use std::ffi::{CStr, CString, OsStr};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path};

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;

/// the owner's read, write and search, which a walk needs on every directory it changes.
const OWNER_ALL: Mode = Mode::RWXU;

/// how an entry is opened only to name it, which needs no permission on it; where there's no
/// `O_PATH`, it's opened for reading.
#[cfg(target_os = "linux")]
const ONLY_PATH: OFlags = OFlags::PATH;
#[cfg(not(target_os = "linux"))]
const ONLY_PATH: OFlags = OFlags::RDONLY;

fn cstring(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path holds a NUL"))
}

fn kind(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

/// whether two stats are of one file, whatever its name.
fn same(a: &Stat, b: &Stat) -> bool {
    (a.st_dev, a.st_ino) == (b.st_dev, b.st_ino)
}

/// what's at `name` under `at`, without following a link, or `None` where nothing is.
fn stat_at(at: BorrowedFd<'_>, name: &CStr) -> io::Result<Option<Stat>> {
    match rustix::fs::statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Some(stat)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn open_at(at: BorrowedFd<'_>, name: &CStr, flags: OFlags) -> Result<OwnedFd, Errno> {
    rustix::fs::openat(at, name, flags | OFlags::CLOEXEC, Mode::empty())
}

/// adds `bits` to the mode of the file a descriptor holds, which may be one opened with `O_PATH`.
fn grant(fd: BorrowedFd<'_>, stat: &Stat, bits: Mode) -> io::Result<()> {
    let mode = Mode::from_raw_mode(stat.st_mode) & Mode::from_raw_mode(0o7777);
    if mode.contains(bits) {
        return Ok(());
    }
    // an `O_PATH` descriptor can't be changed through `fchmod`; its `/proc` link can, and names
    // the file the descriptor holds, never whatever is at its old name now.
    #[cfg(target_os = "linux")]
    let granted = rustix::fs::chmod(format!("/proc/self/fd/{}", fd.as_raw_fd()), mode | bits);
    #[cfg(not(target_os = "linux"))]
    let granted = rustix::fs::fchmod(fd, mode | bits);
    Ok(granted?)
}

/// the directory at `name` under `at`, opened for listing without following a link, with its
/// owner's read, write and search put back first if the program took any away. `None` where it's
/// gone or is no directory now.
fn open_dir(at: BorrowedFd<'_>, name: &CStr) -> io::Result<Option<(OwnedFd, Stat)>> {
    let held = match open_at(at, name, ONLY_PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW) {
        Ok(held) => held,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let stat = rustix::fs::fstat(&held)?;
    grant(held.as_fd(), &stat, OWNER_ALL)?;
    let listing = open_at(held.as_fd(), c".", OFlags::RDONLY | OFlags::DIRECTORY)?;
    Ok(Some((listing, stat)))
}

/// the directory holding the last component of `path`, `.` for a relative path with none, opened
/// by following the caller's own parents, and that last component.
fn open_parent(path: &Path) -> io::Result<(OwnedFd, CString)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a path names no entry"))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.as_os_str(),
        _ => OsStr::new("."),
    };
    let parent = open_at(
        CWD,
        &cstring(parent.as_bytes())?,
        OFlags::RDONLY | OFlags::DIRECTORY,
    )?;
    Ok((parent, cstring(name.as_bytes())?))
}

/// the directory open at `dir` as [`open_dir`] opens one, for a caller that holds it open, as the
/// view of a slot's namespace is held, which no path on the host reaches.
fn open_top(dir: BorrowedFd<'_>) -> io::Result<(OwnedFd, Stat)> {
    let stat = rustix::fs::fstat(dir)?;
    grant(dir, &stat, OWNER_ALL)?;
    let listing = open_at(dir, c".", OFlags::RDONLY | OFlags::DIRECTORY)?;
    Ok((listing, stat))
}

/// opens the directory at `path` as [`open_dir`] does, its parents being the caller's.
fn open_dir_path(path: &Path) -> io::Result<(OwnedFd, Stat)> {
    let (parent, name) = open_parent(path)?;
    open_dir(parent.as_fd(), &name)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no directory there"))
}

/// what says, of an entry's path below a walk's top, whether the walk leaves it as it is or walks
/// through it.
type Stays<'f> = dyn FnMut(&[u8]) -> Keep + 'f;

/// the names in an open directory but `.` and `..`, read whole, without the ones `stays` keeps
/// whole by their path below the walk's top, each with whether `stays` called it the way to
/// something kept. `relative` is the directory's own path there, and comes back as it was.
fn names<'f>(
    dir: &OwnedFd,
    relative: &mut Vec<u8>,
    mut stays: Option<&mut Stays<'f>>,
) -> io::Result<Vec<(CString, bool)>> {
    let depth = relative.len();
    let mut found = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let way = match stays.as_deref_mut() {
            Some(stays) => {
                below(relative, depth, name);
                match stays(relative) {
                    Keep::Whole => continue,
                    Keep::Way => true,
                    Keep::No => false,
                }
            }
            None => false,
        };
        found.push((name.to_owned(), way));
    }
    relative.truncate(depth);
    Ok(found)
}

/// makes `relative` the path of `name` in the directory whose own path is its first `depth`
/// bytes.
fn below(relative: &mut Vec<u8>, depth: usize, name: &CStr) {
    relative.truncate(depth);
    if depth > 0 {
        relative.push(b'/');
    }
    relative.extend_from_slice(name.to_bytes());
}

fn unlink_at(at: BorrowedFd<'_>, name: &CStr, flags: AtFlags) -> io::Result<()> {
    match rustix::fs::unlinkat(at, name, flags) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// what a walk does with an entry it finds.
enum Act {
    /// leave it as it is.
    Keep,
    /// remove it, a directory with everything in it.
    Remove,
    /// walk into the directory, and leave it there afterwards.
    Enter,
    /// give the owner read on the regular file, which a walk into a directory gives it on that.
    Readable,
    /// make it read-only as a store path is: a directory once everything in it is.
    Settle,
}

/// how a walk leaves a directory it's in once it has seen every name in it.
enum Leaving {
    /// it's where the walk started, which stays.
    Top,
    /// back up to its parent, where it stays.
    Enter,
    /// made read-only as a store path is, once everything in it is, then back up to its parent.
    Settle,
    /// back up to its parent, and remove it there by this name: everything below goes too.
    Remove(CString),
}

/// a directory a walk is in: what it is, what's left of its names, and how to leave it.
struct Frame {
    stat: Stat,
    names: std::vec::IntoIter<(CString, bool)>,
    leaving: Leaving,
    /// how much of the relative path is this directory's.
    depth: usize,
}

/// walks the directory `top`, acting on each entry as `act` says, given the entry's path below
/// `top`, by its bytes, and what it is; a directory that goes is emptied first, without asking
/// about what's in it. an entry `stays` keeps whole by that path is left as it is, whatever it
/// is, and never looked at: a walk that keeps most of a large directory pays for a name there,
/// not for a lookup. a directory `stays` calls the way to what's kept is walked into, whatever
/// `act` says. a walk holds no more than a directory and one child open at once, whatever the
/// tree's depth: it lists a directory whole, closes its parent, and comes back up through `..`,
/// checking that's the directory it left, since a program can make a tree deeper than a process
/// may hold descriptors.
fn walk<'f>(
    top: OwnedFd,
    top_stat: &Stat,
    mut stays: Option<&mut Stays<'f>>,
    act: &mut dyn FnMut(&[u8], &Stat) -> Act,
) -> io::Result<()> {
    let mut relative: Vec<u8> = Vec::new();
    let mut current = top;
    let mut frames = vec![Frame {
        stat: *top_stat,
        names: names(&current, &mut relative, stays.as_deref_mut())?.into_iter(),
        leaving: Leaving::Top,
        depth: 0,
    }];
    loop {
        let frame = frames
            .last_mut()
            .expect("a walk is in a directory until it ends");
        let Some((name, way)) = frame.names.next() else {
            let done = frames.pop().expect("the frame just looked at");
            let gone = match done.leaving {
                Leaving::Top => return Ok(()),
                Leaving::Enter => None,
                Leaving::Settle => {
                    settle(&current, &done.stat)?;
                    None
                }
                Leaving::Remove(name) => Some(name),
            };
            let back = frames.last().expect("a directory left has a parent frame");
            current = up(current.as_fd(), &back.stat)?;
            relative.truncate(back.depth);
            if let Some(name) = gone {
                unlink_at(current.as_fd(), &name, AtFlags::REMOVEDIR)?;
            }
            continue;
        };
        let (depth, removing) = (frame.depth, matches!(frame.leaving, Leaving::Remove(_)));
        below(&mut relative, depth, &name);
        let Some(stat) = stat_at(current.as_fd(), &name)? else {
            continue;
        };
        let directory = kind(&stat) == FileType::Directory;
        let leaving = match if removing {
            Act::Remove
        } else if way && directory {
            Act::Enter
        } else {
            act(&relative, &stat)
        } {
            Act::Keep => continue,
            Act::Remove if !directory => {
                unlink_at(current.as_fd(), &name, AtFlags::empty())?;
                continue;
            }
            Act::Remove => Leaving::Remove(name.clone()),
            Act::Enter if !directory => continue,
            Act::Enter => Leaving::Enter,
            Act::Readable => {
                readable(current.as_fd(), &name)?;
                continue;
            }
            Act::Settle if !directory => {
                settle_at(current.as_fd(), &name)?;
                continue;
            }
            Act::Settle => Leaving::Settle,
        };
        // a directory that turned into something else since it was looked at goes as that.
        let Some((child, child_stat)) = open_dir(current.as_fd(), &name)? else {
            if matches!(leaving, Leaving::Remove(_)) {
                unlink_at(current.as_fd(), &name, AtFlags::empty())?;
            }
            continue;
        };
        // everything in a directory that goes does too, whatever it's named.
        let listed = match leaving {
            Leaving::Remove(_) => None,
            _ => stays.as_deref_mut(),
        };
        frames.push(Frame {
            stat: child_stat,
            names: names(&child, &mut relative, listed)?.into_iter(),
            leaving,
            depth: relative.len(),
        });
        current = child;
    }
}

/// removes the tree at `path`, or the file: every directory in it whatever permissions were taken
/// off it, at any depth, and only what's in the tree, whatever it turns into meanwhile. the
/// directories above `path` are the caller's, and followed. a tree that's already gone, or whose
/// parent is, is removed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let mut removal = Removal::new(path);
    while !removal.step()? {}
    Ok(())
}

/// the directory above `child`, through its `..`, which has to be `expected`, the one the walk came
/// down from: a program can move a directory while its tree is walked.
fn up(child: BorrowedFd<'_>, expected: &Stat) -> io::Result<OwnedFd> {
    let parent = open_at(child, c"..", OFlags::RDONLY | OFlags::DIRECTORY)?;
    if !same(&rustix::fs::fstat(&parent)?, expected) {
        return Err(moved());
    }
    Ok(parent)
}

fn moved() -> io::Error {
    io::Error::other("a directory moved out from under its parent while its tree was walked")
}

/// the most directories a [`Removal`] keeps its listing of open between steps, from the top down.
/// a deeper level's listing is let go as the removal goes below it and read again from its start
/// as the removal comes back up to it, which costs only a tree deeper than this, and keeps the
/// descriptors a removal holds bounded whatever the depth.
const KEPT_LISTINGS: usize = 32;

/// the removal of the tree at a path, or the file, one entry a step, which keeps where it is
/// between steps: each directory on its way down is read once, by the listing it keeps open, so a
/// step reads one name whatever a directory's width, and the whole removal is linear in the tree.
/// each file or link goes before the directory it's in; each directory is opened by descriptor,
/// following no link, and taken away by its name in its parent only while that name is still the
/// directory it emptied. a step that fails lets go of what it held, and the next starts again
/// from the path.
#[derive(Debug)]
pub struct Removal {
    path: std::path::PathBuf,
    removing: Removing,
    /// the names read from listings so far, for the test that bounds what a step reads.
    #[cfg(test)]
    listed: usize,
}

/// what one step of a removal did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// it read one name from a listing, and acted on it.
    Read,
    /// it took away a directory it had emptied, below the top.
    Climbed,
    /// it took away the top: the tree is gone.
    Gone,
}

#[derive(Debug)]
enum Removing {
    Unstarted,
    /// the top's parent, and each directory from the top down to the one being read.
    Walking {
        parent: OwnedFd,
        levels: Vec<Level>,
    },
    Gone,
}

/// a directory a removal is in.
#[derive(Debug)]
struct Level {
    /// its listing, read as the removal goes; none for one above the deepest whose listing was let
    /// go, past [`KEPT_LISTINGS`].
    listing: Option<Dir>,
    stat: Stat,
    /// its name in the directory above, the top's in its parent.
    name: CString,
}

impl Removal {
    /// the removal of the tree at `path`, which opens nothing until its first step. the
    /// directories above `path` are the caller's, and followed.
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            removing: Removing::Unstarted,
            #[cfg(test)]
            listed: 0,
        }
    }

    /// removes or reads one entry of the tree, and says whether it's gone. a tree that's already
    /// gone, or whose parent is, is gone.
    pub fn step(&mut self) -> io::Result<bool> {
        if matches!(self.removing, Removing::Unstarted) {
            self.removing = start(&self.path)?;
        }
        let Removing::Walking { parent, levels } = &mut self.removing else {
            return Ok(true);
        };
        match one(parent, levels) {
            Ok(Step::Gone) => {
                self.removing = Removing::Gone;
                Ok(true)
            }
            #[cfg(test)]
            Ok(Step::Read) => {
                self.listed += 1;
                Ok(false)
            }
            #[cfg(not(test))]
            Ok(Step::Read) => Ok(false),
            Ok(Step::Climbed) => Ok(false),
            Err(error) => {
                self.removing = Removing::Unstarted;
                Err(error)
            }
        }
    }
}

/// one step of a removal walking `levels`, the deepest of which it reads.
fn one(parent: &OwnedFd, levels: &mut Vec<Level>) -> io::Result<Step> {
    let level = levels
        .last_mut()
        .expect("a removal walking is in a directory: the step that empties it ends the walk");
    let listing = level
        .listing
        .as_mut()
        .expect("the directory a removal reads keeps its listing");
    let Some(entry) = listing.read() else {
        return Ok(if climb(parent, levels)? {
            Step::Gone
        } else {
            Step::Climbed
        });
    };
    let entry = entry?;
    let name = entry.file_name();
    if name == c"." || name == c".." {
        return Ok(Step::Read);
    }
    let at = listing.fd()?;
    // what the listing says isn't a directory goes at once; one that became a directory since
    // it was listed refuses (EISDIR, or EPERM where unlink(2) says so of a directory) and is
    // looked at, as is anything the listing can't name.
    let gone = match entry.file_type() {
        FileType::Directory | FileType::Unknown => false,
        _ => match rustix::fs::unlinkat(at, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => true,
            Err(Errno::ISDIR | Errno::PERM) => false,
            Err(error) => return Err(error.into()),
        },
    };
    if gone {
        return Ok(Step::Read);
    }
    let Some(stat) = stat_at(at, name)? else {
        return Ok(Step::Read);
    };
    if kind(&stat) != FileType::Directory {
        unlink_at(at, name, AtFlags::empty())?;
        return Ok(Step::Read);
    }
    // a directory that turned into something else since it was looked at goes as that.
    let Some((child, child_stat)) = open_dir(at, name)? else {
        unlink_at(at, name, AtFlags::empty())?;
        return Ok(Step::Read);
    };
    let below = Level {
        listing: Some(Dir::new(child)?),
        stat: child_stat,
        name: name.to_owned(),
    };
    if levels.len() >= KEPT_LISTINGS {
        levels.last_mut().expect("the level just read").listing = None;
    }
    levels.push(below);
    Ok(Step::Read)
}

/// the first look at the tree at `path`: what's there goes at once unless it's a directory, which
/// is walked.
fn start(path: &Path) -> io::Result<Removing> {
    let (parent, name) = match open_parent(path) {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Removing::Gone),
        Err(error) => return Err(error),
    };
    let Some(stat) = stat_at(parent.as_fd(), &name)? else {
        return Ok(Removing::Gone);
    };
    if kind(&stat) != FileType::Directory {
        unlink_at(parent.as_fd(), &name, AtFlags::empty())?;
        return Ok(Removing::Gone);
    }
    let Some((top, stat)) = open_dir(parent.as_fd(), &name)? else {
        unlink_at(parent.as_fd(), &name, AtFlags::empty())?;
        return Ok(Removing::Gone);
    };
    Ok(Removing::Walking {
        parent,
        levels: vec![Level {
            listing: Some(Dir::new(top)?),
            stat,
            name,
        }],
    })
}

/// takes away the deepest of `levels`, read to its end, from the directory above it, the top
/// from `parent`, and says whether that was the top. one a name was added to meanwhile is read
/// again from its start instead.
fn climb(parent: &OwnedFd, levels: &mut Vec<Level>) -> io::Result<bool> {
    let mut done = levels
        .pop()
        .expect("a removal is in a directory until it's gone");
    let listing = done
        .listing
        .as_mut()
        .expect("the directory a removal reads keeps its listing");
    let top = levels.is_empty();
    if let Some(above) = levels.last_mut()
        && above.listing.is_none()
    {
        // its listing was let go below the kept depth: it's found again through `..`.
        above.listing = Some(Dir::new(up(listing.fd()?, &above.stat)?)?);
    }
    let at = match levels.last() {
        Some(above) => above
            .listing
            .as_ref()
            .expect("the directory above was just given its listing")
            .fd()?,
        None => parent.as_fd(),
    };
    match stat_at(at, &done.name)? {
        None => return Ok(top),
        Some(stat) if !same(&stat, &done.stat) => return Err(moved()),
        Some(_) => {}
    }
    match rustix::fs::unlinkat(at, &done.name, AtFlags::REMOVEDIR) {
        Ok(()) | Err(Errno::NOENT) => Ok(top),
        Err(Errno::NOTEMPTY) => {
            listing.rewind();
            levels.push(done);
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}

/// what emptying a directory does with an entry, which `keep` says once for each, by its path
/// below the directory, as it's listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// it goes, a directory with everything in it.
    No,
    /// it stays as it is, and is never looked at.
    Whole,
    /// it stays if it's a directory, which is walked into to reach what's kept below it, and goes
    /// if it's anything else.
    Way,
}

/// empties the directory open at `dir` but for what `keep` keeps. the directory's owner gets its
/// permissions on it back first.
pub fn empty(dir: BorrowedFd<'_>, keep: &mut dyn FnMut(&[u8]) -> Keep) -> io::Result<()> {
    let (top, stat) = open_top(dir)?;
    walk(top, &stat, Some(keep), &mut |_, _| Act::Remove)
}

/// the times Nix gives every entry of a store path, a link's own included: a modification time one
/// second after the epoch, the access time kept (cppnix 2.35.3
/// src/libstore/posix-fs-canonicalise.cc:13-34, determinate 3.24.2 13-34, lix 2.95.4
/// lix/libstore/local-store.cc:465-502, lix 2.96.0 475-512).
const STORE_TIMES: rustix::fs::Timestamps = rustix::fs::Timestamps {
    last_access: rustix::fs::Timespec {
        tv_sec: 0,
        tv_nsec: rustix::fs::UTIME_OMIT,
    },
    last_modification: rustix::fs::Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    },
};

/// what Nix leaves on an entry of a store path that isn't a link, from the same sources: no write
/// for anyone, execute for everyone where the owner had it or it's a directory, and
/// [`STORE_TIMES`].
fn settle(fd: &OwnedFd, stat: &Stat) -> io::Result<()> {
    let executable =
        kind(stat) == FileType::Directory || Mode::from_raw_mode(stat.st_mode).contains(Mode::XUSR);
    let mode = if executable { 0o555 } else { 0o444 };
    rustix::fs::fchmod(fd, Mode::from_raw_mode(mode))?;
    Ok(rustix::fs::futimens(fd, &STORE_TIMES)?)
}

/// settles the entry `name` under `at` that isn't a directory, opened without following a link;
/// a link keeps its mode, which nothing reads, and gets [`STORE_TIMES`] on itself, never on what
/// it names.
fn settle_at(at: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let entry = match open_at(at, name, flags) {
        Ok(entry) => entry,
        Err(Errno::LOOP) => {
            rustix::fs::utimensat(at, name, &STORE_TIMES, AtFlags::SYMLINK_NOFOLLOW)?;
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let stat = rustix::fs::fstat(&entry)?;
    settle(&entry, &stat)
}

/// makes the entry at `path` read-only as a store path is, as Nix leaves one, a link's own time
/// included. the directories above `path` are the caller's, and followed.
pub fn canonical(path: &Path) -> io::Result<()> {
    let (parent, name) = open_parent(path)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW;
    match open_at(parent.as_fd(), &name, flags) {
        Ok(directory) => {
            let stat = rustix::fs::fstat(&directory)?;
            settle(&directory, &stat)
        }
        Err(Errno::NOTDIR | Errno::LOOP) => settle_at(parent.as_fd(), &name),
        Err(error) => Err(error.into()),
    }
}

/// makes everything below the directory at `path` read-only as a store path is, each directory
/// once what it holds is, since a read-only directory refuses changes to its entries. `path`
/// itself keeps its owner's permissions, for a caller that moves it to another parent first, which
/// needs write on it for its `..`; [`canonical`] settles it after.
pub fn canonical_within(path: &Path) -> io::Result<()> {
    let (top, stat) = open_dir_path(path)?;
    walk(top, &stat, None, &mut |_, _| Act::Settle)
}

/// gives the owner read on the regular file at `name` under `at`, opened without following a
/// link, if it lacks it.
fn readable(at: BorrowedFd<'_>, name: &CStr) -> io::Result<()> {
    let file = match open_at(at, name, ONLY_PATH | OFlags::NOFOLLOW) {
        Ok(file) => file,
        Err(Errno::NOENT | Errno::LOOP) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let stat = rustix::fs::fstat(&file)?;
    if kind(&stat) != FileType::RegularFile {
        return Ok(());
    }
    grant(file.as_fd(), &stat, Mode::RUSR)
}

/// gives the owner back read on every regular file and read, write and search on every directory
/// below the open directory `top`, which opening it gave its own.
fn grant_below(top: OwnedFd, stat: &Stat) -> io::Result<()> {
    walk(top, stat, None, &mut |_, stat| match kind(stat) {
        FileType::Directory => Act::Enter,
        FileType::RegularFile if !Mode::from_raw_mode(stat.st_mode).contains(Mode::RUSR) => {
            Act::Readable
        }
        _ => Act::Keep,
    })
}

/// gives the owner back what a program took off the output it left at `path`, its own run's, so
/// whoever reads it next can, as a daemon's builder's output can be read by the daemon: read on
/// every regular file, and read, write and search on every directory, at any depth. the
/// directories above `path` are the caller's.
pub fn reclaim(path: &Path) -> io::Result<()> {
    let (parent, name) = open_parent(path)?;
    let Some(stat) = stat_at(parent.as_fd(), &name)? else {
        return Err(io::Error::from(Errno::NOENT));
    };
    if kind(&stat) == FileType::Directory {
        if let Some((entry, entry_stat)) = open_dir(parent.as_fd(), &name)? {
            grant_below(entry, &entry_stat)?;
        }
        Ok(())
    } else {
        readable(parent.as_fd(), &name)
    }
}

/// copies the regular file at `relative` below the directory open at `from` to a new file at
/// `to`, with its executable bits, while the program that wrote it may still run: every directory
/// on the way is opened without following a link, and the file has to be a regular file, so
/// nothing outside `from` is ever read, and nothing that never ends, such as a FIFO, is waited
/// on. the directories above `to` are the caller's.
pub fn copy_out(from: BorrowedFd<'_>, relative: &Path, to: &Path) -> io::Result<()> {
    let refused = |why: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: {why}", relative.display()),
        )
    };
    let parts: Vec<&OsStr> = relative
        .components()
        .map(|component| match component {
            Component::Normal(part) => Ok(part),
            _ => Err(refused("isn't a plain relative path")),
        })
        .collect::<io::Result<_>>()?;
    let Some((file, directories)) = parts.split_last() else {
        return Err(refused("names nothing"));
    };
    let mut current = open_at(from, c".", OFlags::RDONLY | OFlags::DIRECTORY)?;
    for directory in directories {
        let name = cstring(directory.as_bytes())?;
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW;
        current = match open_at(current.as_fd(), &name, flags) {
            Ok(next) => next,
            Err(Errno::NOTDIR | Errno::LOOP) => {
                return Err(refused("has a link or a file on its way"));
            }
            Err(error) => return Err(error.into()),
        };
    }
    let name = cstring(file.as_bytes())?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let source = match open_at(current.as_fd(), &name, flags) {
        Ok(source) => source,
        Err(Errno::LOOP) => return Err(refused("is a link")),
        Err(error) => return Err(error.into()),
    };
    let stat = rustix::fs::fstat(&source)?;
    if kind(&stat) != FileType::RegularFile {
        return Err(refused("isn't a regular file"));
    }
    let mut source = std::fs::File::from(source);
    let mut target = std::fs::File::create_new(to)?;
    io::copy(&mut source, &mut target)?;
    let executable = Mode::from_raw_mode(stat.st_mode) & (Mode::XUSR | Mode::XGRP | Mode::XOTH);
    rustix::fs::fchmod(&target, executable | Mode::from_raw_mode(0o644))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    // a program can take every permission off what it leaves, at any depth, and make a tree
    // deeper than a process may hold descriptors; all of it goes.
    #[test]
    fn a_locked_tree_deeper_than_the_descriptor_limit_goes() {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        let mut deepest = tree.clone();
        // past the soft limit most systems start a process with.
        for _ in 0..1100 {
            deepest.push("d");
        }
        std::fs::create_dir_all(&deepest).unwrap();
        std::fs::write(deepest.join("f"), "x").unwrap();
        let mut at = deepest.clone();
        mode(&at.join("f"), 0);
        while at != tree {
            mode(&at, 0);
            at.pop();
        }
        std::fs::create_dir(tree.join("locked")).unwrap();
        std::fs::write(tree.join("locked/f"), "x").unwrap();
        mode(&tree.join("locked"), 0o100);
        mode(&tree, 0o500);
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
    }

    // a step of a removal reads at most one name, however wide a directory is, and the removal
    // goes whole: two thousand files beside a directory of three.
    #[test]
    fn a_removal_s_step_reads_at_most_one_name_however_wide_the_directory() {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        std::fs::create_dir_all(tree.join("sub")).unwrap();
        for f in 0..2_000 {
            std::fs::write(tree.join(format!("f{f}")), "").unwrap();
        }
        for f in 0..3 {
            std::fs::write(tree.join(format!("sub/f{f}")), "").unwrap();
        }
        let mut removal = Removal::new(&tree);
        let (mut steps, mut most) = (0, 0);
        loop {
            steps += 1;
            assert!(steps < 10_000, "the removal never ended");
            let before = removal.listed;
            let gone = removal.step().unwrap();
            most = most.max(removal.listed - before);
            if gone {
                break;
            }
        }
        assert!(!tree.exists(), "the removal left the tree");
        assert!(most <= 1, "a step read {most} names");
    }

    // a removal in small steps takes a locked tree deeper than the listings it keeps open, every
    // level holding files, and follows no link: a link to a directory outside the tree goes, and
    // what it names stays.
    #[test]
    fn a_removal_in_steps_takes_a_deep_locked_tree_and_follows_no_link() {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        let outside = directory.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "x").unwrap();
        let mut at = tree.clone();
        for level in 0..KEPT_LISTINGS * 3 {
            std::fs::create_dir_all(&at).unwrap();
            for f in 0..3 {
                std::fs::write(at.join(format!("f{f}")), "x").unwrap();
            }
            if level % 7 == 0 {
                std::os::unix::fs::symlink(&outside, at.join("out")).unwrap();
            }
            at.push("d");
        }
        let mut locked = at.clone();
        while locked != tree {
            locked.pop();
            mode(&locked, 0o500);
        }
        let mut removal = Removal::new(&tree);
        let mut steps = 0;
        while !removal.step().unwrap() {
            steps += 1;
            assert!(steps < 10_000, "the removal never ended");
        }
        assert!(!tree.exists(), "the removal left the tree");
        assert!(
            outside.join("kept").exists(),
            "the removal followed a link out of the tree"
        );
    }

    // a removal takes at most one entry a step, a locked directory included, and the tree is gone
    // once it says so.
    #[test]
    fn a_removal_takes_at_most_one_entry_a_step_until_the_tree_is_gone() {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("tree");
        let count = |tree: &Path| -> usize {
            fn walk(dir: &Path) -> usize {
                std::fs::read_dir(dir).map_or(0, |entries| {
                    entries
                        .map(|entry| {
                            let path = entry.unwrap().path();
                            1 + if path.is_dir() { walk(&path) } else { 0 }
                        })
                        .sum()
                })
            }
            walk(tree)
        };
        for a in 0..4 {
            for b in 0..5 {
                let dir = tree.join(format!("a{a}/b{b}"));
                std::fs::create_dir_all(&dir).unwrap();
                for f in 0..3 {
                    std::fs::write(dir.join(format!("f{f}")), "x").unwrap();
                }
            }
        }
        mode(&tree.join("a1/b2"), 0o500);
        let mut before = count(&tree);
        assert_eq!(before, 4 + 4 * 5 + 4 * 5 * 3);
        let mut steps = 0;
        let mut removal = Removal::new(&tree);
        while !removal.step().unwrap() {
            let after = count(&tree);
            assert!(
                before - after <= 1,
                "one step removed {} entries",
                before - after
            );
            before = after;
            steps += 1;
            assert!(steps < 1000, "the removal never ended");
        }
        assert!(
            !tree.exists(),
            "the tree stayed once its removal said it was gone"
        );
        assert!(
            Removal::new(&tree).step().unwrap(),
            "a tree that's gone is gone"
        );
    }

    // a store copy is a tree of read-only directories as deep as the source it copies, so its
    // paths can outgrow the longest one the kernel takes; walked by descriptor, it goes whole.
    #[test]
    fn a_tree_deeper_than_the_longest_path_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        // built from the bottom up, each level moved under a new top, so no path made here is
        // longer than two names.
        let name = "d".repeat(250);
        let top = directory.path().join("top");
        std::fs::create_dir(&top).unwrap();
        std::fs::write(top.join("f"), "x").unwrap();
        for _ in 0..20 {
            let parent = directory.path().join("parent");
            std::fs::create_dir(&parent).unwrap();
            std::fs::rename(&top, parent.join(&name)).unwrap();
            mode(&parent.join(&name), 0o555);
            std::fs::rename(&parent, &top).unwrap();
        }
        remove_tree(&top).unwrap();
        assert!(!top.exists(), "the tree stayed");
    }

    // a tree made canonical is what Nix leaves of a store path: read-only, execute where the owner
    // had it, its mtime 1, a link's own mtime included. what a link names outside the tree is
    // never touched.
    #[test]
    fn a_tree_made_canonical_is_read_only_as_a_store_path_is() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let outside = directory.path().join("outside");
        std::fs::write(&outside, "host").unwrap();
        mode(&outside, 0o644);
        let tree = directory.path().join("tree");
        std::fs::create_dir_all(tree.join("d/e")).unwrap();
        std::fs::write(tree.join("d/e/file"), "x").unwrap();
        std::fs::write(tree.join("run"), "x").unwrap();
        mode(&tree.join("run"), 0o700);
        std::os::unix::fs::symlink(&outside, tree.join("d/link")).unwrap();
        canonical_within(&tree).unwrap();
        canonical(&tree).unwrap();
        let settled = |relative: &str| {
            let metadata = std::fs::symlink_metadata(tree.join(relative)).unwrap();
            (metadata.mode() & 0o7777, metadata.mtime())
        };
        for (relative, expected) in [
            ("", 0o555),
            ("d", 0o555),
            ("d/e", 0o555),
            ("d/e/file", 0o444),
            ("run", 0o555),
        ] {
            assert_eq!(settled(relative), (expected, 1), "{relative}");
        }
        let link = std::fs::symlink_metadata(tree.join("d/link")).unwrap();
        assert!(link.file_type().is_symlink());
        assert_eq!(link.mtime(), 1, "a link kept its own time");
        let host = std::fs::metadata(&outside).unwrap();
        assert_eq!((host.mode() & 0o7777, host.mtime() == 1), (0o644, false));
        remove_tree(&tree).unwrap();
    }

    // a path whose parent is gone is gone too, and removing it is done: a caller removing what may
    // already be gone, such as a session directory whose worktree's sessions were swept, takes
    // that as removed whichever level went first.
    #[test]
    fn a_tree_whose_parent_is_gone_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let gone = directory.path().join("parent").join("tree");
        remove_tree(&gone).unwrap();
    }

    // emptying keeps what's named and the way to it, and nothing else, whatever its permissions:
    // a kept name is left whatever it is, and one below a directory that goes, goes with it.
    #[test]
    fn emptying_keeps_only_what_s_named_and_the_way_to_it() {
        let directory = tempfile::tempdir().unwrap();
        let top = directory.path().join("top");
        for made in ["kept", "way/kept", "way/gone", "gone/below", "gone/kept"] {
            std::fs::create_dir_all(top.join(made)).unwrap();
        }
        std::fs::write(top.join("way/file"), "x").unwrap();
        std::fs::write(top.join("kept-file"), "x").unwrap();
        std::os::unix::fs::symlink("nowhere", top.join("kept-link")).unwrap();
        mode(&top.join("way"), 0o100);
        let held = std::fs::File::open(&top).unwrap();
        mode(&top, 0);
        let kept: [&[u8]; 5] = [
            b"kept",
            b"kept-file",
            b"kept-link",
            b"way/kept",
            b"gone/kept",
        ];
        empty(held.as_fd(), &mut |relative| {
            if kept.contains(&relative) {
                Keep::Whole
            } else if relative == b"way" {
                Keep::Way
            } else {
                Keep::No
            }
        })
        .unwrap();
        let mut left: Vec<String> = std::fs::read_dir(top.join("way"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.push(String::from("|"));
        left.extend(
            std::fs::read_dir(&top)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap()),
        );
        left.sort();
        assert_eq!(left, ["kept", "kept", "kept-file", "kept-link", "way", "|"]);
    }

    // an output a program locked, holding files and directories it locked, can be read whole
    // once it's reclaimed.
    #[test]
    fn an_output_its_program_locked_can_be_read_once_reclaimed() {
        let directory = tempfile::tempdir().unwrap();
        let out = directory.path().join("out");
        std::fs::create_dir_all(out.join("d")).unwrap();
        std::fs::write(out.join("d/f"), "inside").unwrap();
        mode(&out.join("d/f"), 0);
        mode(&out.join("d"), 0);
        mode(&out, 0o500);
        reclaim(&out).unwrap();
        assert_eq!(std::fs::read_to_string(out.join("d/f")).unwrap(), "inside");
    }

    // a file released through a link, or a link on its way, is refused, never read through.
    #[test]
    fn a_copy_out_refuses_a_link_anywhere_on_its_way() {
        let directory = tempfile::tempdir().unwrap();
        let secret = directory.path().join("secret");
        std::fs::write(&secret, "host").unwrap();
        let from = directory.path().join("from");
        std::fs::create_dir_all(from.join("out")).unwrap();
        std::os::unix::fs::symlink(&secret, from.join("out/linked")).unwrap();
        std::os::unix::fs::symlink(directory.path(), from.join("out/way")).unwrap();
        std::fs::write(from.join("out/plain"), "written").unwrap();
        for relative in ["out/linked", "out/way/secret"] {
            let to = directory.path().join("copied");
            let held = std::fs::File::open(&from).unwrap();
            let refused = copy_out(held.as_fd(), Path::new(relative), &to);
            assert!(refused.is_err(), "{relative} was copied");
            assert!(!to.exists(), "{relative} left a copy");
        }
        let to = directory.path().join("copied");
        let held = std::fs::File::open(&from).unwrap();
        copy_out(held.as_fd(), Path::new("out/plain"), &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "written");
    }
}
