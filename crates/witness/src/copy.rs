//! a source's sorted copy: the tree a unit that lists a source is shown at the source's own store
//! path, on a memory filesystem, whose every directory gives its entries in name order. both
//! executors make it here, so a program that lists its source reads one order under either.
//! docs/architecture/rust-sources.md says which units are shown one.

use std::fs::{self, File, Permissions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::AsFound;

/// the most memory one unit's copies may take together.
pub const COPY_BYTES: u64 = 32 << 20;

/// the most files, directories and links one unit's copies may hold together.
pub const COPY_ENTRIES: u64 = 32 << 10;

/// what one unit's copies may still take. it's counted from the source rather than asked of the
/// filesystem, so a source fits under both executors or under neither.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    bytes: u64,
    entries: u64,
}

impl Room {
    /// all of what a unit's copies may take.
    pub fn of_a_unit() -> Self {
        Self {
            bytes: COPY_BYTES,
            entries: COPY_ENTRIES,
        }
    }

    /// takes one entry's room, `bytes` of it in whole pages of 4 KiB.
    fn take(&mut self, bytes: u64) -> io::Result<()> {
        let left = |of: u64, taken: u64| of.checked_sub(taken).ok_or(io::ErrorKind::StorageFull);
        *self = Self {
            bytes: left(self.bytes, bytes.div_ceil(4096).saturating_mul(4096))?,
            entries: left(self.entries, 1)?,
        };
        Ok(())
    }
}

/// the order a filesystem gives a directory's entries back in, for entries made one after another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gives {
    OldestFirst,
    NewestFirst,
}

/// copies the tree at `source` into `into`, an empty directory, so that listing any directory of it
/// gives its entries in name order where the filesystem keeps an order of its own. what it does
/// keep is found by asking it, and read back from the copy, since it isn't the same in every
/// kernel. files, links and modes are the source's, and files and directories have the store's own
/// time. a link has the time it was made, which std can't set.
///
/// a copy takes its room from `room`. one that isn't sorted, doesn't fit or can't be made gives
/// why, takes none, and may leave part of itself in `into`.
pub fn fill(source: &Path, into: &Path, room: &mut Room) -> Result<(), AsFound> {
    let mut left = *room;
    let sorted = gives(into)
        .and_then(|gives| directory(source, into, gives, &mut left))
        .map_err(|error| match error.kind() {
            io::ErrorKind::StorageFull => AsFound::Space,
            _ => AsFound::Refused,
        })?;
    if !sorted {
        return Err(AsFound::Order);
    }
    *room = left;
    Ok(())
}

/// which order the filesystem `into` is on gives, from three entries made there and removed.
fn gives(into: &Path) -> io::Result<Gives> {
    let probe = into.join(".order");
    fs::create_dir(&probe)?;
    for name in ["0", "1", "2"] {
        File::create(probe.join(name))?;
    }
    let first = fs::read_dir(&probe)?
        .next()
        .transpose()?
        .map(|entry| entry.file_name());
    for name in ["0", "1", "2"] {
        fs::remove_file(probe.join(name))?;
    }
    fs::remove_dir(&probe)?;
    Ok(match first {
        Some(name) if name == "2" => Gives::NewestFirst,
        _ => Gives::OldestFirst,
    })
}

/// copies one directory and all below it, and says whether each lists in name order.
fn directory(from: &Path, to: &Path, gives: Gives, room: &mut Room) -> io::Result<bool> {
    let mut sorted = true;
    let mut names = fs::read_dir(from)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort_unstable();
    let entry = |name: &std::ffi::OsString| (from.join(name), to.join(name));
    let making: Vec<(PathBuf, PathBuf)> = match gives {
        Gives::OldestFirst => names.iter().map(entry).collect(),
        Gives::NewestFirst => names.iter().rev().map(entry).collect(),
    };
    for (from, to) in &making {
        let metadata = fs::symlink_metadata(from)?;
        let kind = metadata.file_type();
        room.take(if kind.is_dir() { 0 } else { metadata.len() })?;
        if kind.is_dir() {
            fs::create_dir(to)?;
            sorted &= directory(from, to, gives, room)?;
        } else if kind.is_symlink() {
            link(&fs::read_link(from)?, to)?;
        } else {
            fs::copy(from, to)?;
            File::open(to)?.set_modified(stored())?;
        }
    }
    let listed = fs::read_dir(to)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    sorted &= listed == names;
    // last, since a directory without its write bit takes no more entries.
    File::open(to)?.set_modified(stored())?;
    let mode: Permissions = fs::metadata(from)?.permissions();
    fs::set_permissions(to, mode)?;
    Ok(sorted)
}

/// the time a store gives every file, one second after the epoch.
fn stored() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1)
}

#[cfg(unix)]
fn link(target: &Path, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(not(unix))]
fn link(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use super::*;

    fn names(at: &Path) -> Vec<String> {
        fs::read_dir(at)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// a source whose entries were made out of name order, laid out as a store path is.
    fn source(at: &Path) {
        fs::create_dir_all(at.join("src")).unwrap();
        for name in ["src/z.rs", "src/a.rs", "src/m.rs", "zeta", "alpha"] {
            fs::write(at.join(name), name).unwrap();
        }
        fs::write(at.join("run"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(at.join("run"), Permissions::from_mode(0o555)).unwrap();
        std::os::unix::fs::symlink("src/a.rs", at.join("linked")).unwrap();
        for name in ["alpha", "src/a.rs", "src/m.rs", "src/z.rs", "zeta"] {
            fs::set_permissions(at.join(name), Permissions::from_mode(0o444)).unwrap();
        }
        fs::set_permissions(at.join("src"), Permissions::from_mode(0o555)).unwrap();
    }

    fn writable(at: &Path) {
        for directory in [at.join("src"), at.to_owned()] {
            fs::set_permissions(directory, Permissions::from_mode(0o755)).unwrap();
        }
    }

    // the copy holds what the source does, and on a memory filesystem every directory of it lists
    // in name order, whatever order the source was made in.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_in_memory_lists_every_directory_in_name_order() {
        shikumi_testing::passes_with_memory(
            "copy::tests::a_copy_in_memory_lists_every_directory_in_name_order_inside",
            1 << 20,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a namespace of its own by a_copy_in_memory_lists_every_directory_in_name_order"]
    fn a_copy_in_memory_lists_every_directory_in_name_order_inside() {
        shikumi_testing::in_memory_of_its_own();
        let from = tempfile::tempdir().unwrap();
        source(from.path());
        let into = tempfile::tempdir_in(shikumi_testing::MEMORY).unwrap();
        assert_eq!(
            fill(from.path(), into.path(), &mut Room::of_a_unit()),
            Ok(())
        );
        assert_eq!(
            names(into.path()),
            ["alpha", "linked", "run", "src", "zeta"]
        );
        assert_eq!(names(&into.path().join("src")), ["a.rs", "m.rs", "z.rs"]);
        assert_eq!(fs::read(into.path().join("linked")).unwrap(), b"src/a.rs");
        for (name, mode) in [("run", 0o555), ("alpha", 0o444), ("src", 0o555)] {
            let made = fs::metadata(into.path().join(name)).unwrap();
            assert_eq!(made.mode() & 0o777, mode, "{name}");
            assert_eq!(made.mtime(), 1, "{name}");
        }
        writable(from.path());
        writable(into.path());
    }

    // a source larger than the memory it's given fails as a full disk does, so whoever asked can
    // show the source as it's found.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_copy_that_does_not_fit_fails_for_want_of_space() {
        shikumi_testing::passes_with_memory(
            "copy::tests::a_copy_that_does_not_fit_fails_for_want_of_space_inside",
            1 << 20,
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "run in a namespace of its own by a_copy_that_does_not_fit_fails_for_want_of_space"]
    fn a_copy_that_does_not_fit_fails_for_want_of_space_inside() {
        shikumi_testing::in_memory_of_its_own();
        let from = tempfile::tempdir().unwrap();
        fs::write(from.path().join("large"), vec![1; 2 << 20]).unwrap();
        let into = tempfile::tempdir_in(shikumi_testing::MEMORY).unwrap();
        assert_eq!(
            fill(from.path(), into.path(), &mut Room::of_a_unit()),
            Err(AsFound::Space)
        );
    }

    // a unit's copies share one room, counted in entries as well as bytes. a source that doesn't
    // fit takes none of it, so a smaller one after it still does.
    #[test]
    fn a_unit_s_copies_share_one_room_and_one_too_large_takes_none() {
        let from = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c"] {
            fs::write(from.path().join(name), "").unwrap();
        }
        let one = tempfile::tempdir().unwrap();
        fs::write(one.path().join("only"), "x").unwrap();
        let mut room = Room {
            bytes: 4096,
            entries: 2,
        };
        let into = || tempfile::tempdir().unwrap();
        assert_eq!(
            fill(from.path(), into().path(), &mut room),
            Err(AsFound::Space)
        );
        assert_eq!(fill(one.path(), into().path(), &mut room), Ok(()));
        assert_eq!(
            room,
            Room {
                bytes: 0,
                entries: 1
            }
        );
        assert_eq!(
            fill(one.path(), into().path(), &mut room),
            Err(AsFound::Space),
            "its byte has no page left"
        );
    }

    // a filesystem that orders entries its own way gives a whole copy that says it isn't sorted, or
    // one that is. it's never called sorted on the strength of how it was filled.
    #[test]
    fn a_copy_says_sorted_only_of_what_it_reads_back() {
        let from = tempfile::tempdir().unwrap();
        source(from.path());
        let into = tempfile::tempdir().unwrap();
        let copied = fill(from.path(), into.path(), &mut Room::of_a_unit());
        let sorted = [into.path().to_owned(), into.path().join("src")]
            .iter()
            .all(|at| names(at).is_sorted());
        let expected = if sorted { Ok(()) } else { Err(AsFound::Order) };
        assert_eq!(copied, expected);
        writable(from.path());
        writable(into.path());
    }
}
