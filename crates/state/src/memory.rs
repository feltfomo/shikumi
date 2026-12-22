//! the user's memory root, the one place that decides whether a build's run directories and the
//! copies it hands the cache's front tier are in memory or on the user's disk, and makes them
//! there. what the root is, what it may hold, and how it's placed in and swept is in
//! docs/architecture/memory-root.md.
//!
//! every directory under the root has its record beside it, its name with [`RECORD`] after it,
//! naming the state directory on disk whose run directories or handed copies it holds. a record
//! is replaced whole by a rename, so a reader never sees half of one.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use shikumi_derivation::Sha256;

use crate::lock::Held;
use crate::turns::{Shared, Turns};
use crate::{StateDir, beside};

/// the memory filesystem every Linux distribution mounts for POSIX shared memory.
pub const MOUNT: &str = "/dev/shm";
/// what the memory filesystem has to have free, and the machine available, for a build to work
/// in memory. it's room for the compilers' own memory beside what the root holds.
pub const RESERVE: u64 = 2 << 30;

/// in the root, the file whose lock covers making a directory with its record, changing a record,
/// and taking a directory that's no one's out of use.
const LOCK: &str = ".lock";
/// in the root, the lock every build of the user holds shared from its placement to its return,
/// and the upkeep takes whole only for a step a build could see half made.
const BUILDING: &str = ".building";
/// in the root, the lock one upkeep at a time holds for all of its work, so two owners never
/// sweep or land at once.
const UPKEEP: &str = ".upkeep";
/// beside a directory under the root, the suffix of the file that says what it's for.
const RECORD: &str = ".for";
/// beside a record, the suffix of the file its next version is written in before it replaces it.
const NEW: &str = ".new";
/// the name of a directory under the root that's no one's and on its way out starts with this.
pub const GOING: &str = ".going-";
/// a record's first line, which a record of another shape doesn't start with. a directory whose
/// record starts otherwise is no record's, and the sweep takes it.
const RECORD_FORMAT: &str = "shikumi-memory 3";

/// the user's memory root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    dir: PathBuf,
    machine: Machine,
}

/// where the machine's memory is read from, the one input `MemAvailable` and `MemTotal` reach
/// Shikumi through, so a test can name a file of its own rather than the machine's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    meminfo: PathBuf,
}

impl Machine {
    /// the machine this process runs on, as the kernel's `/proc/meminfo` gives it.
    pub fn host() -> Self {
        Self::at(Path::new("/proc/meminfo"))
    }

    /// the machine `meminfo`, a file written as `/proc/meminfo` is, describes.
    pub fn at(meminfo: &Path) -> Self {
        Self {
            meminfo: meminfo.to_owned(),
        }
    }

    /// `MemAvailable` in bytes, none where the source can't be read. a build in memory reads it
    /// against [`RESERVE`] while its runs write there.
    pub fn available(&self) -> Option<u64> {
        self.memory().map(|(available, _)| available)
    }

    /// `MemAvailable` and `MemTotal`, in bytes, none where the source can't be read.
    fn memory(&self) -> Option<(u64, u64)> {
        let text = std::fs::read_to_string(&self.meminfo).ok()?;
        let field = |name: &str| -> Option<u64> {
            let line = text.lines().find_map(|line| line.strip_prefix(name))?;
            let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
            Some(kib << 10)
        };
        Some((field("MemAvailable:")?, field("MemTotal:")?))
    }
}

/// what the memory filesystem and the machine had free when they were read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// bytes free on the memory filesystem.
    pub free: u64,
    /// the memory filesystem's size in bytes.
    pub size: u64,
    /// `MemAvailable`, in bytes.
    pub available: u64,
    /// `MemTotal`, in bytes.
    pub total: u64,
}

impl Room {
    /// whether both the memory filesystem and the machine have [`RESERVE`] left. both are read,
    /// since a tmpfs page sits on the anon LRU, which `MemAvailable` doesn't count (Linux 6.18,
    /// mm/show_mem.c `si_mem_available` and include/linux/mm_inline.h `folio_is_file_lru`). so
    /// what the memory filesystem holds takes the machine's memory as well as the filesystem's
    /// room.
    pub fn holds_reserve(&self) -> bool {
        self.available >= RESERVE && self.free >= RESERVE
    }
}

/// a build's two work directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    /// the engine's, for its run directories.
    pub engine: PathBuf,
    /// the one it moves what it hands the cache's owner into, the front tier's copies.
    pub handed: PathBuf,
}

/// where a build of a worktree works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// on disk, since there's no memory root.
    NoRoot(Dirs),
    /// on disk, since the reserve didn't hold as the build started.
    Short(Dirs),
    /// on disk, since the memory filesystem's room or the machine's available memory couldn't be
    /// read as the build started. a build that can't read them can't keep the reserve.
    Unread(Dirs),
    /// in memory, with the same pair on disk, where the build's runs go on once the memory
    /// filesystem is full.
    InMemory { memory: Dirs, disk: Dirs },
}

impl Work {
    /// where the build starts its work.
    pub fn dirs(&self) -> &Dirs {
        match self {
            Self::NoRoot(dirs) | Self::Short(dirs) | Self::Unread(dirs) => dirs,
            Self::InMemory { memory, .. } => memory,
        }
    }

    /// where the build goes on once the memory filesystem is full, for a build in memory.
    pub fn disk(&self) -> Option<&Dirs> {
        match self {
            Self::NoRoot(_) | Self::Short(_) | Self::Unread(_) => None,
            Self::InMemory { disk, .. } => Some(disk),
        }
    }
}

/// a build's place, where it works, and the user's build lock, held shared until it's dropped.
#[derive(Debug)]
pub struct Placed {
    pub work: Work,
    _building: Building,
}

/// where the user's build lock and upkeep lock are. they're under the memory root where there is
/// one, at the path the user's uid fixes, so every build and owner of the user's finds the same
/// ones. otherwise they're in the root directory of Shikumi's cache, whose landing is all an upkeep
/// does then.
#[derive(Debug, Clone, Copy)]
pub enum Locks<'a> {
    Root(&'a Root),
    Cache(&'a Path),
}

impl Locks<'_> {
    /// the memory root's where `root` is one, else those in `cache`, the cache's root directory.
    pub fn of<'a>(root: Option<&'a Root>, cache: &'a Path) -> Locks<'a> {
        match root {
            Some(root) => Locks::Root(root),
            None => Locks::Cache(cache),
        }
    }

    /// the directory the locks are in, made if it isn't there.
    fn dir(&self) -> io::Result<PathBuf> {
        match self {
            Self::Root(root) => Ok(root.dir.clone()),
            Self::Cache(cache) => {
                std::fs::create_dir_all(cache)?;
                Ok(cache.to_path_buf())
            }
        }
    }

    /// the user's build lock, which builds share and the upkeep takes whole only for a step a
    /// build could see half made.
    pub fn building_turns(&self) -> Turns {
        let dir = match self {
            Self::Root(root) => root.dir.clone(),
            Self::Cache(cache) => cache.to_path_buf(),
        };
        Turns::at(&dir.join(BUILDING))
    }

    /// the user's build lock, shared, past the upkeep's step that holds it, if one does. a build
    /// takes it before it's placed. it blocks.
    pub fn building(&self) -> io::Result<Building> {
        self.dir()?;
        self.building_turns()
            .share()
            .map(|shared| Building { _shared: shared })
    }

    /// the user's upkeep lock, if no other upkeep holds it now. an owner that finds it held
    /// leaves the work to the one that holds it, so one user's owners never land at once.
    pub fn upkeep(&self) -> io::Result<Option<Upkeeping>> {
        crate::lock::try_take(&self.dir()?.join(UPKEEP))
            .map(|held| held.map(|held| Upkeeping { _held: held }))
    }
}

/// the user's build lock, held shared, which every build of the user holds from its placement to
/// its return.
#[derive(Debug)]
pub struct Building {
    _shared: Shared,
}

/// the root's upkeep lock, held until it's dropped. every upkeep holds it throughout, so a step
/// that takes it is never beside another upkeep part way.
#[derive(Debug)]
pub struct Upkeeping {
    _held: File,
}

impl Root {
    /// the user's memory root on the machine's memory filesystem, [`MOUNT`], its room read from
    /// the machine's memory, as [`Root::find_at`] finds it.
    pub fn find() -> Option<Self> {
        Self::find_at(Path::new(MOUNT), Machine::host())
    }

    /// the user's memory root on the filesystem at `mount`, made if it isn't there, its room read
    /// from `machine`. it's the one place the root's mount and machine come from, so a test can
    /// name ones that aren't the machine's. none where `mount` isn't a memory filesystem, or where
    /// the root's name is someone else's or a link, since the memory filesystem is writable by
    /// every user.
    pub fn find_at(mount: &Path, machine: Machine) -> Option<Self> {
        if !filesystem(mount)?.memory {
            return None;
        }
        let uid = rustix::process::getuid().as_raw();
        let dir = mount.join(format!("shikumi-{uid}"));
        make(&dir).ok()?;
        let meta = std::fs::symlink_metadata(&dir).ok()?;
        (meta.is_dir() && meta.uid() == uid && meta.mode() & 0o077 == 0)
            .then_some(Self { dir, machine })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// where the root reads the machine's memory from, which a build in it keeps reading while its
    /// runs write there.
    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    /// what's free now. none where the filesystem or the machine can't be read.
    pub fn room(&self) -> Option<Room> {
        room_at(&self.dir, &self.machine)
    }

    /// the root's lock, `on_wait` called on a wait as [`crate::lock::take`] calls it.
    fn lock<H: Held>(&self, on_wait: impl FnOnce(&Path) -> H) -> io::Result<crate::lock::Lock> {
        crate::lock::take(&self.dir.join(LOCK), on_wait)
    }

    /// the user's build lock, as [`Locks::building_turns`] gives it.
    pub fn building_turns(&self) -> Turns {
        Locks::Root(self).building_turns()
    }

    /// the user's build lock, shared, as [`Locks::building`] takes it.
    pub fn building(&self) -> io::Result<Building> {
        Locks::Root(self).building()
    }

    /// renames `dir`, under the root, aside as no one's, for a sweep to remove.
    fn going(&self, dir: &Path) -> io::Result<PathBuf> {
        let name = dir.file_name().unwrap_or_else(|| OsStr::new("directory"));
        let mut to = OsStr::new(GOING).to_owned();
        to.push(name);
        let to = self.dir.join(to);
        match std::fs::rename(dir, &to) {
            Ok(()) => Ok(to),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(to),
            Err(error) => Err(error),
        }
    }

    /// takes every directory under the root that serves nothing any more out of use, and returns
    /// every directory on its way out for the caller to remove. those are one whose directory on
    /// disk is gone, as a deleted state directory's run directories are, one whose record is of
    /// another format, and one an earlier sweep took out and didn't live to remove. nothing else
    /// frees memory a build left before the machine restarts.
    pub fn orphans(&self, _upkeep: &Upkeeping) -> io::Result<Vec<PathBuf>> {
        let _lock = self.lock(|_| {})?;
        let mut going = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let bytes = file_name.as_bytes();
            if bytes.starts_with(GOING.as_bytes()) {
                going.push(entry.path());
                continue;
            }
            let Some(dir_name) = bytes.strip_suffix(RECORD.as_bytes()) else {
                continue;
            };
            let dir = self.dir.join(OsStr::from_bytes(dir_name));
            // a record of another shape, or torn, can't say what it's for, so the directory
            // goes with it.
            let serves =
                read_record(&entry.path())?.is_some_and(|recorded| recorded.on_disk().is_dir());
            if !serves {
                if dir.exists() {
                    going.push(self.going(&dir)?);
                }
                std::fs::remove_file(entry.path())?;
            }
        }
        Ok(going)
    }

    /// the engine directory under the root of each state directory a record names that's still
    /// there. a build that died left its run directories in its own engine's directory in one of
    /// these, which serves its state directory as long as that's there, so only the engines'
    /// locks can say it's left over.
    pub fn engines(&self, _upkeep: &Upkeeping) -> io::Result<Vec<PathBuf>> {
        let _lock = self.lock(|_| {})?;
        let mut engines = BTreeSet::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_name().as_bytes().ends_with(RECORD.as_bytes()) {
                continue;
            }
            if let Some(Recorded::Beside(state)) = read_record(&entry.path())?
                && state.is_dir()
            {
                let engine = in_root(self, &StateDir::new(state)).engine;
                if engine.is_dir() {
                    engines.insert(engine);
                }
            }
        }
        Ok(engines.into_iter().collect())
    }
}

/// places a build under the state directory `state`, and holds the user's build lock for it. a
/// build works in memory if the reserve holds as it starts, and on disk otherwise, and says why.
/// `building` is the user's build lock, which the build took first, since its wait for the
/// upkeep is the build's to time, and holds until it returns, memory root or not. a wait for the
/// root's own lock calls `on_wait` as [`crate::lock::take`] calls it, once for each.
pub fn place<H: Held>(
    (root, building): (Option<&Root>, Building),
    state: &StateDir,
    on_wait: impl FnOnce(&Path) -> H,
) -> io::Result<Placed> {
    let room = root.and_then(Root::room);
    place_in((root, building), room, state, on_wait)
}

/// [`place`] with what's free given.
fn place_in<H: Held>(
    (root, building): (Option<&Root>, Building),
    room: Option<Room>,
    state: &StateDir,
    on_wait: impl FnOnce(&Path) -> H,
) -> io::Result<Placed> {
    let on_disk = Dirs {
        engine: state.engine(),
        handed: state.handed(),
    };
    let Some(root) = root else {
        return Ok(Placed {
            work: Work::NoRoot(on_disk),
            _building: building,
        });
    };
    let work = match room {
        // a room that can't be read can't keep the reserve, so the runs go to disk, and the build
        // says that rather than a reading it didn't make.
        None => Work::Unread(on_disk),
        Some(room) if !room.holds_reserve() => Work::Short(on_disk),
        Some(_) => {
            let _lock = root.lock(on_wait)?;
            let memory = in_root(root, state);
            for dir in [&memory.engine, &memory.handed] {
                make(dir)?;
                let record = beside(dir, RECORD);
                if !record.exists() {
                    write_record(&record, &Recorded::Beside(state.root().to_owned()))?;
                }
            }
            Work::InMemory {
                memory,
                disk: on_disk,
            }
        }
    };
    Ok(Placed {
        work,
        _building: building,
    })
}

/// the work directories a state directory's builds have in the memory root.
fn in_root(root: &Root, state: &StateDir) -> Dirs {
    Dirs {
        engine: root.dir.join(name(&state.engine())),
        handed: root.dir.join(name(&state.handed())),
    }
}

/// the work directories a state directory's builds may work in, on disk and in the user's
/// memory root `root` when there is one, whether or not any build made them yet.
pub fn every_work(root: Option<&Root>, state: &StateDir) -> Vec<Dirs> {
    let on_disk = Dirs {
        engine: state.engine(),
        handed: state.handed(),
    };
    std::iter::once(on_disk)
        .chain(root.map(|root| in_root(root, state)))
        .collect()
}

/// the directory on disk a directory under the root serves, by the word its record is written
/// with, the one definition for writing and reading it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recorded {
    /// run directories or handed copies that work beside the state directory at this path.
    Beside(PathBuf),
}

impl Recorded {
    const WORDS: [&str; 1] = ["beside"];

    fn word(&self) -> &'static str {
        match self {
            Self::Beside(_) => Self::WORDS[0],
        }
    }

    fn of(word: &[u8], path: PathBuf) -> Option<Self> {
        (Self::WORDS[0].as_bytes() == word).then_some(Self::Beside(path))
    }

    /// the directory on disk it serves while that's there.
    fn on_disk(&self) -> &Path {
        match self {
            Self::Beside(path) => path,
        }
    }
}

/// writes the record at `at`, replacing it whole. its lines are [`RECORD_FORMAT`], what it's for,
/// and last the path. the path may hold anything, so no newline ends it, and it's the rest of the
/// file.
fn write_record(at: &Path, recorded: &Recorded) -> io::Result<()> {
    let mut text = format!("{RECORD_FORMAT}\n{}\n", recorded.word()).into_bytes();
    text.extend_from_slice(recorded.on_disk().as_os_str().as_bytes());
    let writing = beside(at, NEW);
    std::fs::write(&writing, text)?;
    std::fs::rename(&writing, at)
}

/// the record at `at`, none where it's gone or isn't one this version wrote.
fn read_record(at: &Path) -> io::Result<Option<Recorded>> {
    let text = match std::fs::read(at) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut lines = text.splitn(3, |byte| *byte == b'\n');
    if lines.next() != Some(RECORD_FORMAT.as_bytes()) {
        return Ok(None);
    }
    let (Some(word), Some(path)) = (lines.next(), lines.next()) else {
        return Ok(None);
    };
    Ok(Recorded::of(word, PathBuf::from(OsStr::from_bytes(path))))
}

/// removes the pending directories [`StateDir::retired_pending`] names, beside the state
/// directory and in `root`. nothing reads them, and the copy in memory would hold its bytes until
/// a reboot. what isn't there is nothing to remove.
pub fn remove_retired(root: Option<&Root>, state: &StateDir) -> io::Result<()> {
    let on_disk = state.retired_pending();
    let in_memory = root.map(|root| root.dir.join(name(&on_disk)));
    for at in std::iter::once(on_disk).chain(in_memory) {
        if std::fs::symlink_metadata(&at).is_ok() {
            shikumi_tree::remove_tree(&at)?;
        }
    }
    Ok(())
}

/// a directory's name under the root, its path's hash, so two state directories or worktrees
/// never share one, and what it's called, for whoever lists the root.
fn name(disk: &Path) -> String {
    let hash = Sha256::digest(disk.as_os_str().as_bytes()).to_hex();
    let called = disk.file_name().map_or_else(
        || "directory".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    format!("{}-{called}", &hash[..32])
}

/// makes the directory `target`, closed to everyone else, if it isn't there. every directory
/// under the root is made so, since what a build works on is the user's alone.
pub fn make(target: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(target) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

struct Filesystem {
    /// whether it's a memory filesystem, which only Linux's tmpfs is here.
    memory: bool,
    free: u64,
    size: u64,
}

/// tmpfs's magic number, as Linux v7.3.1's include/uapi/linux/magic.h defines it, which `statfs`
/// reports for a memory filesystem.
#[cfg(target_os = "linux")]
const TMPFS_MAGIC: rustix::fs::FsWord = 0x0102_1994;

#[cfg(target_os = "linux")]
fn in_memory(stat: &rustix::fs::StatFs) -> bool {
    stat.f_type == TMPFS_MAGIC
}

#[cfg(not(target_os = "linux"))]
fn in_memory(_: &rustix::fs::StatFs) -> bool {
    false
}

fn filesystem(path: &Path) -> Option<Filesystem> {
    let memory = in_memory_at(path)?;
    let space = space_at(path)?;
    Some(Filesystem {
        memory,
        free: space.free,
        size: space.size,
    })
}

/// a filesystem's size and what's free on it, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub size: u64,
    /// what an unprivileged writer may still use.
    pub free: u64,
}

/// the size of the filesystem `path` is on and what's free there, none where it can't be read.
/// it's the one read of a filesystem's room, which the memory root and the cache's bound share.
/// `statvfs` counts blocks in its fragment size, which `statfs`'s block size needn't be.
pub fn space_at(path: &Path) -> Option<Space> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(Space {
        size: stat.f_blocks.saturating_mul(stat.f_frsize),
        free: stat.f_bavail.saturating_mul(stat.f_frsize),
    })
}

/// what the filesystem `path` is on and `machine` have free, as a root reads its own. none where
/// either can't be read.
pub fn room_at(path: &Path, machine: &Machine) -> Option<Room> {
    let fs = filesystem(path)?;
    let (available, total) = machine.memory()?;
    Some(Room {
        free: fs.free,
        size: fs.size,
        available,
        total,
    })
}

/// whether the filesystem `path` is on is a memory filesystem, none where it can't be read.
pub fn in_memory_at(path: &Path) -> Option<bool> {
    rustix::fs::statfs(path).ok().map(|stat| in_memory(&stat))
}

/// whether a program can run from the filesystem `path` is on, none where it can't be read. a
/// link to an executable in the front tier runs only where it can, and elsewhere the executable is
/// placed by copy.
pub fn executes_on(path: &Path) -> Option<bool> {
    rustix::fs::statvfs(path)
        .ok()
        .map(|stat| executes(stat.f_flag))
}

/// whether a filesystem mounted with `flags` runs programs.
fn executes(flags: rustix::fs::StatVfsMountFlags) -> bool {
    !flags.contains(rustix::fs::StatVfsMountFlags::NOEXEC)
}

/// bytes free on the filesystem `path` is on, none where it can't be read. a build checks a
/// memory filesystem against it before a unit's run directory goes there.
pub fn free_on(path: &Path) -> Option<u64> {
    filesystem(path).map(|fs| fs.free)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    /// what [`a_noexec_tmpfs_reads_as_one_that_runs_nothing`] runs as a process of its own.
    const NOEXEC: &str = "SHIKUMI_STATE_NOEXEC";

    // a room's machine half comes from the machine it's handed, never from the one the test runs
    // on. a planted meminfo gives its own numbers, and one that can't be read gives no room.
    #[test]
    fn a_room_reads_the_machine_it_is_handed() {
        let directory = tempfile::tempdir().unwrap();
        let meminfo = directory.path().join("meminfo");
        std::fs::write(
            &meminfo,
            "MemTotal:        8388608 kB\nMemFree:         1048576 kB\nMemAvailable:    3145728 kB\n",
        )
        .unwrap();
        let room = room_at(directory.path(), &Machine::at(&meminfo)).unwrap();
        assert_eq!((room.available, room.total), (3 * GIB, 8 * GIB));
        let missing = Machine::at(&directory.path().join("missing"));
        assert_eq!(room_at(directory.path(), &missing), None);
    }

    // the flag alone decides. a mount that forbids execution places executables by copy, and
    // one that doesn't by a link, whatever else it says.
    #[test]
    fn a_mount_flagged_noexec_runs_nothing_and_any_other_runs_programs() {
        use rustix::fs::StatVfsMountFlags as Flags;
        assert!(!executes(Flags::NOEXEC));
        assert!(!executes(Flags::NOEXEC | Flags::NOSUID | Flags::NODEV));
        assert!(executes(Flags::empty()));
        assert!(executes(Flags::NOSUID | Flags::NODEV | Flags::RDONLY));
    }

    // the read is of the mount the path is on. a tmpfs mounted `MS_NOEXEC`, in a user and mount
    // namespace this test's child gets before it execs this binary again, reads as running
    // nothing, and the directory it's mounted over, before the mount, as running programs.
    #[test]
    fn a_noexec_tmpfs_reads_as_one_that_runs_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "memory::tests::reads_a_noexec_mount",
                "--ignored",
                "--nocapture",
            ])
            .env(NOEXEC, directory.path());
        shikumi_testing::in_namespace(&mut command, None);
        let output = command.output().unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            printed.contains("before: Some(true)") && printed.contains("noexec: Some(false)"),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// mounts a tmpfs `MS_NOEXEC` and prints what the read says before and after.
    #[test]
    #[ignore = "run by a_noexec_tmpfs_reads_as_one_that_runs_nothing alone"]
    fn reads_a_noexec_mount() {
        let Some(directory) = std::env::var_os(NOEXEC) else {
            return;
        };
        let at = Path::new(&directory).join("front");
        std::fs::create_dir_all(&at).unwrap();
        println!("before: {:?}", executes_on(&at));
        let target = std::ffi::CString::new(at.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: every string is NUL-terminated and lives across the call, and the data is null,
        // which tmpfs takes as no options.
        let mounted = unsafe {
            libc::mount(
                c"tmpfs".as_ptr(),
                target.as_ptr(),
                c"tmpfs".as_ptr(),
                libc::MS_NOEXEC,
                std::ptr::null(),
            )
        };
        assert_eq!(mounted, 0, "{}", io::Error::last_os_error());
        println!("noexec: {:?}", executes_on(&at));
    }

    fn roomy() -> Room {
        Room {
            free: 8 * GIB,
            size: 16 * GIB,
            available: 24 * GIB,
            total: 32 * GIB,
        }
    }

    fn short() -> Room {
        Room {
            free: GIB,
            ..roomy()
        }
    }

    // what builds kept pending the store's adds before Shikumi's cache, beside the state
    // directory and in the memory root, goes, and a second removal finds nothing to do.
    #[test]
    fn what_builds_kept_pending_before_the_cache_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state) = setup(directory.path());
        let on_disk = state.retired_pending();
        let in_memory = root.dir.join(name(&on_disk));
        for dir in [&on_disk, &in_memory] {
            std::fs::create_dir_all(dir.join("out")).unwrap();
            std::fs::write(dir.join("out").join("lib.rlib"), "!<arch>\n").unwrap();
        }
        remove_retired(Some(&root), &state).unwrap();
        assert!(!on_disk.exists(), "the pending copies on disk were left");
        assert!(
            !in_memory.exists(),
            "the pending copies in memory were left"
        );
        remove_retired(Some(&root), &state).unwrap();
    }

    /// a root in a directory of the test's own, which needn't be a memory filesystem, its machine
    /// a meminfo there that no test writes, and a state directory.
    fn setup(directory: &Path) -> (Root, StateDir) {
        let root = Root {
            dir: directory.join("root"),
            machine: Machine::at(&directory.join("meminfo")),
        };
        make(&root.dir).unwrap();
        let state = StateDir::new(directory.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        (root, state)
    }

    /// a build placed in `root` with `room` free, its build lock taken first.
    fn place_at(root: &Root, room: Option<Room>, state: &StateDir) -> io::Result<Placed> {
        place_in((Some(root), root.building()?), room, state, |_| {})
    }

    fn on_disk(state: &StateDir) -> Dirs {
        Dirs {
            engine: state.engine(),
            handed: state.handed(),
        }
    }

    // the reserve has to hold on the memory filesystem and on the machine both.
    #[test]
    fn the_reserve_holds_on_both() {
        assert!(roomy().holds_reserve());
        assert!(!short().holds_reserve());
        let machine_short = Room {
            available: GIB,
            ..roomy()
        };
        assert!(!machine_short.holds_reserve());
    }

    // a build with room works in memory. its run directories in the root are made, each with a
    // record naming the state directory it serves.
    #[test]
    fn a_build_with_room_works_in_memory() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state) = setup(directory.path());
        let placed = place_at(&root, Some(roomy()), &state).unwrap();
        let Work::InMemory { memory, disk } = &placed.work else {
            panic!("a build with room worked at {:?}", placed.work);
        };
        assert!(memory.engine.starts_with(&root.dir) && memory.engine.is_dir());
        assert!(memory.handed.starts_with(&root.dir) && memory.handed.is_dir());
        assert_eq!(disk, &on_disk(&state));
        assert_eq!(
            read_record(&beside(&memory.engine, RECORD)).unwrap(),
            Some(Recorded::Beside(state.root().to_owned()))
        );
    }

    // a build that starts under the reserve works on disk and says that's why.
    #[test]
    fn a_build_under_the_reserve_works_on_disk_and_says_why() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state) = setup(directory.path());
        let placed = place_at(&root, Some(short()), &state).unwrap();
        assert_eq!(placed.work, Work::Short(on_disk(&state)));
    }

    // a room that can't be read can't keep the reserve. the build works on disk and says the
    // room was unread, not that a reading fell short.
    #[test]
    fn a_build_whose_room_cant_be_read_works_on_disk_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state) = setup(directory.path());
        let placed = place_at(&root, None, &state).unwrap();
        assert_eq!(placed.work, Work::Unread(on_disk(&state)));
    }

    // the sweep takes out what serves nothing, a deleted state directory's run directories and a
    // directory whose record an older version wrote, such as the sessions directories it kept in
    // memory. what a state directory still there uses stays.
    #[test]
    fn the_sweep_takes_only_what_serves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state) = setup(directory.path());
        drop(place_at(&root, Some(roomy()), &state).unwrap());
        let gone_state = StateDir::new(directory.path().join("gone-state"));
        std::fs::create_dir_all(gone_state.root()).unwrap();
        drop(place_at(&root, Some(roomy()), &gone_state).unwrap());
        shikumi_tree::remove_tree(gone_state.root()).unwrap();
        let older = root.dir.join("0123-sessions");
        make(&older).unwrap();
        std::fs::write(
            beside(&older, RECORD),
            "shikumi-memory 2\nlive\n/w/.shikumi/roots/sessions",
        )
        .unwrap();
        let upkeep = upkeeping(&root);
        let going = root.orphans(&upkeep).unwrap();
        let named: Vec<String> = going
            .iter()
            .map(|dir| dir.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(going.len(), 3, "{named:?}");
        assert!(
            !older.exists(),
            "an older version's sessions in memory stayed"
        );
        assert!(
            in_root(&root, &state).engine.is_dir(),
            "the state directory's run directories went"
        );
        // what the sweep took out is returned again until it's removed.
        assert_eq!(root.orphans(&upkeep).unwrap().len(), 3);
    }

    // a record reads back as it was written, whatever its path holds, and one of an earlier
    // format, or torn, reads as no record, which the sweep takes with its directory.
    #[test]
    fn a_record_reads_back_whole_and_another_format_as_none() {
        let directory = tempfile::tempdir().unwrap();
        let at = directory.path().join("dir.for");
        let recorded = Recorded::Beside(directory.path().join("a\nb/state"));
        write_record(&at, &recorded).unwrap();
        assert_eq!(read_record(&at).unwrap(), Some(recorded));
        for other in [
            "shikumi-memory 1\nmemory\n1\n2\n/w/.shikumi/roots/sessions".as_bytes(),
            b"shikumi-memory 2\nlive\n/w/.shikumi/roots/sessions",
            b"shikumi-memory 2\nbeside\n/state",
            b"shikumi-memory 3\nlive\n/w",
        ] {
            std::fs::write(&at, other).unwrap();
            assert_eq!(read_record(&at).unwrap(), None);
        }
    }

    /// the root's upkeep lock, which no other holder has in a test.
    fn upkeeping(root: &Root) -> Upkeeping {
        Locks::Root(root)
            .upkeep()
            .unwrap()
            .expect("nothing else holds a test root's upkeep")
    }
}
