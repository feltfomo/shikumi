//! what's done to a tree a program left: removing it, emptying a directory of it but for what the
//! caller keeps, giving its owner back the permissions it took away, taking an entry out of it and
//! copying a file out of it. a program owns the tree, so it can take any permission off anything in
//! it, and while it still runs it can swap any directory for a link to anywhere its user can write.
//! so every walk here goes by descriptor: each entry is opened or acted on relative to its parent's
//! descriptor, never following a link, and a directory's owner permissions are put back through
//! its own descriptor, so nothing here ever reaches outside the tree.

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
fn grant(fd: &OwnedFd, stat: &Stat, bits: Mode) -> io::Result<()> {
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
    grant(&held, &stat, OWNER_ALL)?;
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

/// opens the directory at `path` as [`open_dir`] does, its parents being the caller's.
fn open_dir_path(path: &Path) -> io::Result<(OwnedFd, Stat)> {
    let (parent, name) = open_parent(path)?;
    open_dir(parent.as_fd(), &name)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no directory there"))
}

/// the names in an open directory but `.` and `..`, read whole.
fn names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut found = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            found.push(name.to_owned());
        }
    }
    Ok(found)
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
}

/// how a walk leaves a directory it's in once it has seen every name in it.
enum Leaving {
    /// it's where the walk started, which stays.
    Top,
    /// back up to its parent, where it stays.
    Enter,
    /// back up to its parent, and remove it there by this name: everything below goes too.
    Remove(CString),
}

/// a directory a walk is in: what it is, what's left of its names, and how to leave it.
struct Frame {
    stat: Stat,
    names: std::vec::IntoIter<CString>,
    leaving: Leaving,
    /// how much of the relative path is this directory's.
    depth: usize,
}

/// walks the directory `top`, acting on each entry as `act` says, given the entry's path below
/// `top`, by its bytes, and what it is; a directory that goes is emptied first, without asking
/// about what's in it. a walk holds no more than a directory and one child open at once, whatever
/// the tree's depth: it lists a directory whole, closes its parent, and comes back up through
/// `..`, checking that's the directory it left, since a program can make a tree deeper than a
/// process may hold descriptors.
fn walk(top: OwnedFd, top_stat: &Stat, act: &mut dyn FnMut(&[u8], &Stat) -> Act) -> io::Result<()> {
    let mut relative: Vec<u8> = Vec::new();
    let mut current = top;
    let mut frames = vec![Frame {
        stat: *top_stat,
        names: names(&current)?.into_iter(),
        leaving: Leaving::Top,
        depth: 0,
    }];
    loop {
        let frame = frames
            .last_mut()
            .expect("a walk is in a directory until it ends");
        let Some(name) = frame.names.next() else {
            let done = frames.pop().expect("the frame just looked at");
            let gone = match done.leaving {
                Leaving::Top => return Ok(()),
                Leaving::Enter => None,
                Leaving::Remove(name) => Some(name),
            };
            let parent = open_at(current.as_fd(), c"..", OFlags::RDONLY | OFlags::DIRECTORY)?;
            let back = frames.last().expect("a directory left has a parent frame");
            if !same(&rustix::fs::fstat(&parent)?, &back.stat) {
                return Err(io::Error::other(
                    "a directory moved out from under its parent while its tree was walked",
                ));
            }
            current = parent;
            relative.truncate(back.depth);
            if let Some(name) = gone {
                unlink_at(current.as_fd(), &name, AtFlags::REMOVEDIR)?;
            }
            continue;
        };
        let (depth, removing) = (frame.depth, matches!(frame.leaving, Leaving::Remove(_)));
        relative.truncate(depth);
        if depth > 0 {
            relative.push(b'/');
        }
        relative.extend_from_slice(name.to_bytes());
        let Some(stat) = stat_at(current.as_fd(), &name)? else {
            continue;
        };
        let directory = kind(&stat) == FileType::Directory;
        let goes = match if removing {
            Act::Remove
        } else {
            act(&relative, &stat)
        } {
            Act::Keep => continue,
            Act::Remove if !directory => {
                unlink_at(current.as_fd(), &name, AtFlags::empty())?;
                continue;
            }
            Act::Remove => true,
            Act::Enter if !directory => continue,
            Act::Enter => false,
            Act::Readable => {
                readable(current.as_fd(), &name)?;
                continue;
            }
        };
        // a directory that turned into something else since it was looked at goes as that.
        let Some((child, child_stat)) = open_dir(current.as_fd(), &name)? else {
            if goes {
                unlink_at(current.as_fd(), &name, AtFlags::empty())?;
            }
            continue;
        };
        frames.push(Frame {
            stat: child_stat,
            names: names(&child)?.into_iter(),
            leaving: if goes {
                Leaving::Remove(name)
            } else {
                Leaving::Enter
            },
            depth: relative.len(),
        });
        current = child;
    }
}

/// removes the tree at `path` that a program left, or a run's directory holding one: the
/// directories it made unreadable or unwritable included, and only what's in the tree, whatever
/// it turns into meanwhile. the directories above `path` are the caller's, and followed. a tree
/// that's already gone is removed.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let (parent, name) = open_parent(path)?;
    let Some(stat) = stat_at(parent.as_fd(), &name)? else {
        return Ok(());
    };
    if kind(&stat) != FileType::Directory {
        return unlink_at(parent.as_fd(), &name, AtFlags::empty());
    }
    if let Some((top, stat)) = open_dir(parent.as_fd(), &name)? {
        walk(top, &stat, &mut |_, _| Act::Remove)?;
    }
    unlink_at(parent.as_fd(), &name, AtFlags::REMOVEDIR)
}

/// empties the directory at `path` of everything `keep` doesn't name, by its path below `path`,
/// walking into the directories `lead` names, which stay, to reach what's kept below them. the
/// directory's owner gets its permissions on it back first.
pub(crate) fn empty(
    path: &Path,
    keep: &dyn Fn(&[u8]) -> bool,
    lead: &dyn Fn(&[u8]) -> bool,
) -> io::Result<()> {
    let (top, stat) = open_dir_path(path)?;
    walk(top, &stat, &mut |relative, stat| {
        if keep(relative) {
            Act::Keep
        } else if kind(stat) == FileType::Directory && lead(relative) {
            Act::Enter
        } else {
            Act::Remove
        }
    })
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
    grant(&file, &stat, Mode::RUSR)
}

/// gives the owner back read on every regular file and read, write and search on every directory
/// below the open directory `top`, which opening it gave its own.
fn grant_below(top: OwnedFd, stat: &Stat) -> io::Result<()> {
    walk(top, stat, &mut |_, stat| match kind(stat) {
        FileType::Directory => Act::Enter,
        FileType::RegularFile if !Mode::from_raw_mode(stat.st_mode).contains(Mode::RUSR) => {
            Act::Readable
        }
        _ => Act::Keep,
    })
}

/// moves the entry `name` a program left in the directory `from` to `to`, whatever permissions
/// it left on either: the directory gets its owner's back, and so does everything in the entry,
/// so whoever reads it next can, as a daemon's builder's output can be read by the daemon. moving
/// a directory to another parent needs write on it too, for its `..`. the directories above
/// `from` and `to` are the caller's.
pub fn take_out(from: &Path, name: &OsStr, to: &Path) -> io::Result<()> {
    let name = cstring(name.as_bytes())?;
    let (directory, _) = open_dir_path(from)?;
    let Some(stat) = stat_at(directory.as_fd(), &name)? else {
        return Err(io::Error::from(Errno::NOENT));
    };
    if kind(&stat) == FileType::Directory {
        if let Some((entry, entry_stat)) = open_dir(directory.as_fd(), &name)? {
            grant_below(entry, &entry_stat)?;
        }
    } else {
        readable(directory.as_fd(), &name)?;
    }
    rustix::fs::renameat(&directory, &name, CWD, to)?;
    Ok(())
}

/// copies the regular file at `relative` below the directory `from` to a new file at `to`, with
/// its executable bits, while the program that wrote it may still run: every directory on the way
/// is opened without following a link, and the file has to be a regular file, so nothing outside
/// `from` is ever read, and nothing that never ends, such as a FIFO, is waited on. the directories
/// above `from` and `to` are the caller's.
pub fn copy_out(from: &Path, relative: &Path, to: &Path) -> io::Result<()> {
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
    let mut current = open_at(
        CWD,
        &cstring(from.as_os_str().as_bytes())?,
        OFlags::RDONLY | OFlags::DIRECTORY,
    )?;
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

    // emptying keeps what's named and the way to it, and nothing else, whatever its permissions.
    #[test]
    fn emptying_keeps_only_what_s_named_and_the_way_to_it() {
        let directory = tempfile::tempdir().unwrap();
        let top = directory.path().join("top");
        for made in ["kept", "way/kept", "way/gone", "gone/below"] {
            std::fs::create_dir_all(top.join(made)).unwrap();
        }
        std::fs::write(top.join("way/file"), "x").unwrap();
        mode(&top.join("way"), 0o100);
        mode(&top, 0);
        empty(
            &top,
            &|relative| relative == b"kept" || relative == b"way/kept",
            &|relative| relative == b"way",
        )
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
        assert_eq!(left, ["kept", "kept", "way", "|"]);
    }

    // an entry taken out of a directory the program locked, holding files and directories it
    // locked, lands where it's taken and can be read whole.
    #[test]
    fn an_entry_taken_out_of_a_locked_directory_can_be_read() {
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("from");
        std::fs::create_dir_all(from.join("out/d")).unwrap();
        std::fs::write(from.join("out/d/f"), "inside").unwrap();
        mode(&from.join("out/d/f"), 0);
        mode(&from.join("out/d"), 0);
        mode(&from.join("out"), 0o500);
        mode(&from, 0);
        let to = directory.path().join("to");
        take_out(&from, OsStr::new("out"), &to).unwrap();
        assert_eq!(std::fs::read_to_string(to.join("d/f")).unwrap(), "inside");
        mode(&from, 0o700);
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
            let refused = copy_out(&from, Path::new(relative), &to);
            assert!(refused.is_err(), "{relative} was copied");
            assert!(!to.exists(), "{relative} left a copy");
        }
        let to = directory.path().join("copied");
        copy_out(&from, Path::new("out/plain"), &to).unwrap();
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "written");
    }
}
