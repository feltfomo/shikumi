//! the user's memory root: the one place that decides whether a worktree's sessions, a build's
//! run directories and the copies it hands the cache's front tier are in memory or on the user's
//! disk, makes them there, and keeps the record of every worktree that builds, which the root's
//! upkeep reads. what the root is, what it may hold, and how it's placed in, bounded, swept and
//! moved between is in docs/architecture/memory-root.md.
//!
//! every directory under the root has its record beside it, its name with [`RECORD`] after it:
//! for a worktree's sessions, where they are, when a build of it last started and what its owner
//! last measured; for run directories or handed copies, the state directory they work beside.
//! a worktree whose sessions are on disk keeps its record in the root too, alone, so its owner
//! can move it back. a record is replaced whole by a rename, so a reader never sees half of one.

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
/// what the memory filesystem has to have free, and the machine available, for a worktree's
/// sessions to be put in memory and to stay there as a build starts: room for the compilers'
/// own memory beside what the root holds.
pub const RESERVE: u64 = 2 << 30;

/// in the root, the file whose lock covers making a directory with its record, changing a record,
/// and taking a directory that's no one's out of use.
const LOCK: &str = ".lock";
/// in the root, the lock every build of the user holds shared from its placement to its return,
/// and the upkeep takes whole only for a step a build could see half made.
const BUILDING: &str = ".building";
/// in the root, the lock one upkeep at a time holds for all of its work, so two owners never move
/// one worktree's sessions at once.
const UPKEEP: &str = ".upkeep";
/// beside a directory under the root, or alone for a worktree on disk, the suffix of the file
/// that says what it's for.
const RECORD: &str = ".for";
/// beside a record, the suffix of the file its next version is written in before it replaces it.
const NEW: &str = ".new";
/// the name of a directory under the root that's no one's and on its way out starts with this.
pub const GOING: &str = ".going-";
/// beside a worktree's sessions on disk, the suffix of their copy from memory until it lands.
const COMING: &str = ".coming";
/// beside a worktree's sessions on disk, the suffix they're renamed to as their copy in memory
/// takes their place, until they're removed.
pub const LEFT: &str = ".left";
/// a record's first line, which a record of another shape doesn't start with.
const RECORD_FORMAT: &str = "shikumi-memory 1";

/// the user's memory root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    dir: PathBuf,
    machine: Machine,
}

/// where the machine's memory is read from: the one input `MemAvailable` and `MemTotal` reach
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

    /// the machine a file written as `/proc/meminfo` is describes.
    pub fn at(meminfo: &Path) -> Self {
        Self {
            meminfo: meminfo.to_owned(),
        }
    }

    /// `MemAvailable` in bytes, none where the source can't be read: what a build in memory reads
    /// while its runs write there, against [`RESERVE`].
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
    /// how much the user's worktrees' sessions may hold in memory together: a quarter of the
    /// memory filesystem, which every user of it shares, and an eighth of the machine's memory,
    /// which the compilers need. it's read from the machine each time, so nothing configures it.
    /// several users on one machine each have their own; the reserve is what protects the
    /// machine.
    pub fn bound(&self) -> u64 {
        (self.size / 4).min(self.total / 8)
    }

    /// whether both the memory filesystem and the machine have [`RESERVE`] left.
    pub fn holds_reserve(&self) -> bool {
        self.lands(0, 0)
    }

    /// whether the reserve still holds with `moving_in` more bytes in memory, once `freed` bytes
    /// have gone from it, on the memory filesystem and on the machine both. `MemAvailable` counts
    /// free pages and the file LRUs, and a tmpfs page sits on the anon LRU (Linux 6.18,
    /// mm/show_mem.c `si_mem_available` and include/linux/mm_inline.h `folio_is_file_lru`), so
    /// what goes in or out of the memory filesystem moves it by as much.
    pub fn lands(&self, freed: u64, moving_in: u64) -> bool {
        let needed = moving_in.saturating_add(RESERVE);
        self.available.saturating_add(freed) >= needed && self.free.saturating_add(freed) >= needed
    }
}

/// a build's two work directories: the engine's, for its run directories, and the one it moves
/// what it hands the cache's owner into, the front tier's copies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirs {
    pub engine: PathBuf,
    pub handed: PathBuf,
}

/// where a build of a worktree works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// on disk, since there's no memory root.
    NoRoot(Dirs),
    /// on disk, for the reason given, wherever the worktree's sessions are.
    OnDisk(Dirs, Left),
    /// on disk, since the memory filesystem's room or the machine's available memory couldn't be
    /// read as the build started: a build that can't read them can't keep the reserve.
    Unread(Dirs),
    /// in memory beside the worktree's sessions there, with the same pair on disk, where the
    /// build's runs go on once the memory filesystem is full.
    InMemory { memory: Dirs, disk: Dirs },
}

impl Work {
    /// where the build starts its work.
    pub fn dirs(&self) -> &Dirs {
        match self {
            Self::NoRoot(dirs) | Self::OnDisk(dirs, _) | Self::Unread(dirs) => dirs,
            Self::InMemory { memory, .. } => memory,
        }
    }

    /// where the build goes on once the memory filesystem is full, for a build in memory.
    pub fn disk(&self) -> Option<&Dirs> {
        match self {
            Self::NoRoot(_) | Self::OnDisk(..) | Self::Unread(_) => None,
            Self::InMemory { disk, .. } => Some(disk),
        }
    }
}

/// a build's place: where it works, and the user's build lock, held shared until it's dropped.
#[derive(Debug)]
pub struct Placed {
    pub work: Work,
    _building: Building,
}

/// where the user's build lock and upkeep lock are: under the memory root where there is one, at
/// the path the user's uid fixes, so every build and owner of the user's finds the same ones, and
/// otherwise in Shikumi's cache, whose landing is all an upkeep does then.
#[derive(Debug, Clone, Copy)]
pub enum Locks<'a> {
    Root(&'a Root),
    Cache(&'a crate::CacheDir),
}

impl Locks<'_> {
    /// the memory root's where `root` is one, else `cache`'s.
    pub fn of<'a>(root: Option<&'a Root>, cache: &'a crate::CacheDir) -> Locks<'a> {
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
                std::fs::create_dir_all(cache.root())?;
                Ok(cache.root().to_owned())
            }
        }
    }

    /// the user's build lock, which builds share and the upkeep takes whole only for a step a
    /// build could see half made.
    pub fn building_turns(&self) -> Turns {
        let dir = match self {
            Self::Root(root) => root.dir.clone(),
            Self::Cache(cache) => cache.root().to_owned(),
        };
        Turns::at(&dir.join(BUILDING))
    }

    /// the user's build lock, shared, past the upkeep's step that holds it, if one does: what a
    /// build takes before it's placed. it blocks.
    pub fn building(&self) -> io::Result<Building> {
        self.dir()?;
        self.building_turns()
            .share()
            .map(|shared| Building { _shared: shared })
    }

    /// the user's upkeep lock, if no other upkeep holds it now: an owner that finds it held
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

/// where a worktree's sessions are, as its record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// in the memory root, behind the link at the sessions directory's path.
    Memory,
    /// on disk, at the sessions directory's path, for the reason given.
    Disk(Left),
}

/// why a worktree's sessions, or a build's work, are on disk while there's a memory root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// the reserve didn't hold when the sessions were placed, or as the build started.
    Short,
    /// they were taken out to keep the user's worktrees within the bound.
    Bound,
}

/// which way a worktree's sessions move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// from disk into memory.
    In,
    /// from memory out to disk.
    Out,
}

/// the root's upkeep lock, held until it's dropped: what every move holds throughout, so a step
/// that takes it is never beside a move part way.
#[derive(Debug)]
pub struct Upkeeping {
    _held: File,
}

/// where a move of a worktree's sessions works.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ends {
    /// the sessions it copies.
    pub from: PathBuf,
    /// where its copy is made, and stays until it lands.
    pub copy: PathBuf,
    replaced: Replaced,
}

/// where the sessions a move replaces go as it lands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Replaced {
    /// renamed aside beside them on disk, for the move to remove.
    Aside(PathBuf),
    /// taken out of use under the root, for the move to remove or a sweep after it.
    TakenOut,
}

/// what a record is for, by the word it's written as: one definition for writing and reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Memory,
    DiskShort,
    DiskBound,
    Beside,
}

impl Word {
    const ALL: [Self; 4] = [Self::Memory, Self::DiskShort, Self::DiskBound, Self::Beside];

    const fn word(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::DiskShort => "disk-short",
            Self::DiskBound => "disk-bound",
            Self::Beside => "beside",
        }
    }

    fn read(word: &[u8]) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.word().as_bytes() == word)
    }

    fn of(kind: Kind) -> Self {
        match kind {
            Kind::Memory => Self::Memory,
            Kind::Disk(Left::Short) => Self::DiskShort,
            Kind::Disk(Left::Bound) => Self::DiskBound,
        }
    }
}

/// what the root knows of one worktree that builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// the worktree's sessions directory, at its path on disk.
    pub sessions: PathBuf,
    pub kind: Kind,
    /// when a build of the worktree last started, in nanoseconds since the Unix epoch.
    pub built: u64,
    /// the bytes its sessions took when its owner last measured them.
    pub size: u64,
}

impl Root {
    /// the user's memory root on the machine's memory filesystem, [`MOUNT`], its room read from
    /// the machine's memory, as [`Root::find_at`] finds it.
    pub fn find() -> Option<Self> {
        Self::find_at(Path::new(MOUNT), Machine::host())
    }

    /// the user's memory root on the filesystem at `mount`, made if it isn't there, its room read
    /// from `machine`: the one place the root's mount and machine come from, so a test can name
    /// ones that aren't the machine's. none where `mount` isn't a memory filesystem, or where the
    /// root's name is someone else's or a link, since the memory filesystem is writable by every
    /// user.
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

    /// the root's record of the worktree whose sessions directory is `sessions`, none where it
    /// keeps none of it.
    pub fn sessions_record(&self, sessions: &Path) -> io::Result<Option<Record>> {
        match read_record(&self.record_of(sessions))? {
            Some(Recorded::Sessions(record)) => Ok(Some(record)),
            Some(Recorded::Beside(_)) | None => Ok(None),
        }
    }

    /// what's free now. none where the filesystem or the machine can't be read.
    pub fn room(&self) -> Option<Room> {
        room_at(&self.dir, &self.machine)
    }

    /// the root's lock, `on_wait` called on a wait as [`crate::lock::take`] calls it.
    fn lock<H: Held>(&self, on_wait: impl FnOnce(&Path) -> H) -> io::Result<File> {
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

    /// every record in the root, in no order. one that doesn't read is skipped: the next build
    /// of its worktree writes it again.
    pub fn records(&self) -> io::Result<Vec<Record>> {
        let _lock = self.lock(|_| {})?;
        let mut records = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_name().as_bytes().ends_with(RECORD.as_bytes()) {
                continue;
            }
            if let Some(Recorded::Sessions(record)) = read_record(&entry.path())? {
                records.push(record);
            }
        }
        Ok(records)
    }

    /// writes the size the worktree whose sessions are at `sessions` takes, as its owner measured
    /// it, keeping the rest of its record.
    pub fn set_size(&self, sessions: &Path, size: u64) -> io::Result<()> {
        let _lock = self.lock(|_| {})?;
        let at = self.record_of(sessions);
        if let Some(Recorded::Sessions(mut record)) = read_record(&at)? {
            record.size = size;
            write_record(&at, &Recorded::Sessions(record))?;
        }
        Ok(())
    }

    /// where the worktree whose sessions directory is `sessions` has its directory in memory.
    pub fn home_of(&self, sessions: &Path) -> PathBuf {
        self.dir.join(name(sessions))
    }

    fn record_of(&self, sessions: &Path) -> PathBuf {
        beside(&self.home_of(sessions), RECORD)
    }

    /// where a move `direction` of the worktree whose sessions directory is `sessions` works.
    pub fn move_ends(&self, sessions: &Path, direction: Direction) -> Ends {
        match direction {
            Direction::In => Ends {
                from: sessions.to_owned(),
                copy: self.home_of(sessions),
                replaced: Replaced::Aside(beside(sessions, LEFT)),
            },
            Direction::Out => Ends {
                from: self.home_of(sessions),
                copy: beside(sessions, COMING),
                replaced: Replaced::TakenOut,
            },
        }
    }

    /// every place a move of `record`'s worktree, either way, makes and leaves for its upkeep to
    /// remove: where its copy is made and where what it replaces is put aside, but where the
    /// record says the sessions are now.
    fn left_by_moves(&self, record: &Record) -> Vec<PathBuf> {
        let at = match record.kind {
            Kind::Memory => self.home_of(&record.sessions),
            Kind::Disk(_) => record.sessions.clone(),
        };
        [Direction::In, Direction::Out]
            .into_iter()
            .flat_map(|direction| {
                let ends = self.move_ends(&record.sessions, direction);
                let aside = match ends.replaced {
                    Replaced::Aside(aside) => Some(aside),
                    Replaced::TakenOut => None,
                };
                [Some(ends.copy), aside]
            })
            .flatten()
            .filter(|left| *left != at)
            .collect()
    }

    /// puts the copy a move `direction` made in place of the worktree's sessions at `sessions`,
    /// if they're where the move took them from and no build of the worktree started since
    /// `since`, and returns where the sessions it replaced went, for the caller to remove. the
    /// caller holds the user's build lock whole.
    pub fn land(
        &self,
        _upkeep: &Upkeeping,
        sessions: &Path,
        direction: Direction,
        since: u64,
    ) -> io::Result<Option<PathBuf>> {
        let _lock = self.lock(|_| {})?;
        let at = self.record_of(sessions);
        let Some(Recorded::Sessions(mut record)) = read_record(&at)? else {
            return Ok(None);
        };
        let from = match direction {
            Direction::In => matches!(record.kind, Kind::Disk(_)),
            Direction::Out => record.kind == Kind::Memory,
        };
        if record.built != since || !from {
            return Ok(None);
        }
        let ends = self.move_ends(sessions, direction);
        let (kind, replaced) = match ends.replaced {
            Replaced::Aside(aside) => {
                std::fs::rename(sessions, &aside)?;
                std::os::unix::fs::symlink(&ends.copy, sessions)?;
                (Kind::Memory, aside)
            }
            Replaced::TakenOut => {
                std::fs::remove_file(sessions)?;
                std::fs::rename(&ends.copy, sessions)?;
                (
                    Kind::Disk(Left::Bound),
                    self.going(&self.home_of(sessions))?,
                )
            }
        };
        record.kind = kind;
        write_record(&at, &Recorded::Sessions(record))?;
        Ok(Some(replaced))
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
    /// every directory on its way out for the caller to remove: one whose worktree's link on disk
    /// is gone or leads elsewhere, as a deleted worktree's sessions, one whose state directory on
    /// disk is gone, as a deleted state directory's run directories, and one an earlier sweep took
    /// out and didn't live to remove. a record of a worktree on disk whose directory is gone goes
    /// too. nothing else frees memory a worktree left before the machine restarts. so does what a
    /// move that stopped part way left under the root, a copy into memory of sessions still on
    /// disk, since a build placed on that worktree could make its directory there anew.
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
            let recorded = read_record(&entry.path())?;
            let serves = match &recorded {
                Some(Recorded::Sessions(record)) => match record.kind {
                    Kind::Memory => {
                        std::fs::read_link(&record.sessions).is_ok_and(|target| target == dir)
                    }
                    Kind::Disk(_) => record.sessions.is_dir(),
                },
                Some(Recorded::Beside(state)) => state.is_dir(),
                // a record of another shape, or torn: what it's for can't be known, so the
                // directory goes with it.
                None => false,
            };
            match (serves, recorded) {
                (true, Some(Recorded::Sessions(record))) => {
                    for left in self.left_by_moves(&record) {
                        if left.starts_with(&self.dir) && left.exists() {
                            going.push(self.going(&left)?);
                        }
                    }
                }
                (true, _) => {}
                (false, _) => {
                    if dir.exists() {
                        going.push(self.going(&dir)?);
                    }
                    std::fs::remove_file(entry.path())?;
                }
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

    /// what moves that stopped part way left on disk beside the worktrees whose records the root
    /// holds: a copy out of memory that didn't land, and sessions a move in replaced and didn't
    /// remove. no build reaches them, so they're found with no build lock held, and no move is
    /// under way while the upkeep lock is.
    pub fn leftovers(&self, _upkeep: &Upkeeping) -> io::Result<Vec<PathBuf>> {
        let mut left = Vec::new();
        for record in self.records()? {
            for at in self.left_by_moves(&record) {
                if !at.starts_with(&self.dir) && std::fs::symlink_metadata(&at).is_ok() {
                    left.push(at);
                }
            }
        }
        Ok(left)
    }
}

/// places a build of the worktree whose sessions directory is `sessions`, under the state
/// directory `state`, and holds the user's build lock for it. a worktree's sessions go in memory
/// when it first builds if the reserve holds; a worktree in memory keeps them there, and one
/// whose build starts under the reserve works on disk beside them; and anything already on disk
/// stays there until the upkeep moves it. a build that can't use memory works on disk, and says
/// why.
/// `building` is the user's build lock, which the build took first, since its wait for the
/// upkeep is the build's to time, and holds until it returns, memory root or not. a wait for the
/// root's own lock calls `on_wait` as [`crate::lock::take`] calls it, once for each.
pub fn place<H: Held>(
    (root, building): (Option<&Root>, Building),
    state: &StateDir,
    sessions: &Path,
    on_wait: impl FnOnce(&Path) -> H,
) -> io::Result<Placed> {
    let room = root.and_then(Root::room);
    place_in((root, building), room, state, sessions, on_wait)
}

/// [`place`] with what's free given.
fn place_in<H: Held>(
    (root, building): (Option<&Root>, Building),
    room: Option<Room>,
    state: &StateDir,
    sessions: &Path,
    on_wait: impl FnOnce(&Path) -> H,
) -> io::Result<Placed> {
    let on_disk = Dirs {
        engine: state.engine(),
        handed: state.handed(),
    };
    let Some(root) = root else {
        home_on_disk(sessions)?;
        return Ok(Placed {
            work: Work::NoRoot(on_disk),
            _building: building,
        });
    };
    let roomy = room.is_some_and(|room| room.holds_reserve());
    let _lock = root.lock(on_wait)?;
    let work = match record_build(root, sessions, roomy)? {
        Kind::Disk(Left::Bound) => Work::OnDisk(on_disk, Left::Bound),
        // a room that can't be read can't keep the reserve, so the runs go to disk, and the build
        // says that rather than a reading it didn't make.
        _ if room.is_none() => Work::Unread(on_disk),
        Kind::Disk(why) => Work::OnDisk(on_disk, why),
        // the sessions stay, within the bound the upkeep keeps them to, and the runs go to disk
        // from the first, so what the build makes doesn't take the reserve the compilers need.
        Kind::Memory if !roomy => Work::OnDisk(on_disk, Left::Short),
        Kind::Memory => {
            let memory = in_root(root, state);
            for dir in [&memory.engine, &memory.handed] {
                let record = beside(dir, RECORD);
                if !record.exists() {
                    make(dir)?;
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

/// the work directories a state directory's builds may work in: on disk, and in the user's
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

/// makes `sessions` a directory on disk where it isn't one, for a build with no memory root: a
/// link left from when there was one leads nowhere now.
fn home_on_disk(sessions: &Path) -> io::Result<()> {
    if std::fs::symlink_metadata(sessions).is_ok_and(|meta| meta.file_type().is_symlink()) {
        std::fs::remove_file(sessions)?;
    }
    std::fs::create_dir_all(sessions)
}

/// records that a build of the worktree whose sessions are at `sessions` starts now, homing its
/// sessions in memory if they're nowhere yet and `roomy` says there's room, and gives where they
/// are. the caller holds the root's lock.
fn record_build(root: &Root, sessions: &Path, roomy: bool) -> io::Result<Kind> {
    let at = root.record_of(sessions);
    let home = root.home_of(sessions);
    let earlier = match read_record(&at)? {
        Some(Recorded::Sessions(record)) => Some(record),
        _ => None,
    };
    let kind = match std::fs::symlink_metadata(sessions) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if std::fs::read_link(sessions)? == home {
                // a reboot empties the root and leaves the link: the directory is made again,
                // empty, and seeding starts from the store.
                make(&home)?;
                Kind::Memory
            } else {
                // a link that isn't the root's, or a root that moved: the sessions start again on
                // disk.
                std::fs::remove_file(sessions)?;
                std::fs::create_dir_all(sessions)?;
                Kind::Disk(Left::Short)
            }
        }
        Ok(_) => Kind::Disk(
            earlier
                .as_ref()
                .and_then(|record| match record.kind {
                    Kind::Disk(why) => Some(why),
                    Kind::Memory => None,
                })
                .unwrap_or(Left::Short),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = sessions.parent() {
                std::fs::create_dir_all(parent)?;
            }
            if roomy {
                make(&home)?;
                std::os::unix::fs::symlink(&home, sessions)?;
                Kind::Memory
            } else {
                std::fs::create_dir(sessions)?;
                Kind::Disk(Left::Short)
            }
        }
        Err(error) => return Err(error),
    };
    let record = Record {
        sessions: sessions.to_owned(),
        kind,
        built: unix_ns(),
        size: earlier.map_or(0, |record| record.size),
    };
    write_record(&at, &Recorded::Sessions(record))?;
    Ok(kind)
}

/// what a record describes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Recorded {
    /// a worktree's sessions.
    Sessions(Record),
    /// run directories or handed copies that work beside the state directory at this path.
    Beside(PathBuf),
}

/// the record's lines: [`RECORD_FORMAT`], what it's for, then for a worktree when it last built
/// and its size, and last the path, which may hold anything but a newline isn't needed to end
/// it, so it's the rest of the file.
fn write_record(at: &Path, recorded: &Recorded) -> io::Result<()> {
    let mut text = format!("{RECORD_FORMAT}\n").into_bytes();
    let path = match recorded {
        Recorded::Sessions(record) => {
            let word = Word::of(record.kind).word();
            text.extend_from_slice(
                format!("{word}\n{}\n{}\n", record.built, record.size).as_bytes(),
            );
            &record.sessions
        }
        Recorded::Beside(state) => {
            text.extend_from_slice(format!("{}\n", Word::Beside.word()).as_bytes());
            state
        }
    };
    text.extend_from_slice(path.as_os_str().as_bytes());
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
    let mut lines = text.splitn(2, |byte| *byte == b'\n');
    if lines.next() != Some(RECORD_FORMAT.as_bytes()) {
        return Ok(None);
    }
    let Some(rest) = lines.next() else {
        return Ok(None);
    };
    let mut fields = rest.splitn(4, |byte| *byte == b'\n');
    let kind = match Word::read(fields.next().unwrap_or_default()) {
        None => return Ok(None),
        Some(Word::Beside) => {
            let path = rest
                .splitn(2, |byte| *byte == b'\n')
                .nth(1)
                .unwrap_or_default();
            return Ok(Some(Recorded::Beside(PathBuf::from(OsStr::from_bytes(
                path,
            )))));
        }
        Some(Word::Memory) => Kind::Memory,
        Some(Word::DiskShort) => Kind::Disk(Left::Short),
        Some(Word::DiskBound) => Kind::Disk(Left::Bound),
    };
    let number =
        |field: Option<&[u8]>| -> Option<u64> { std::str::from_utf8(field?).ok()?.parse().ok() };
    let (Some(built), Some(size), Some(path)) =
        (number(fields.next()), number(fields.next()), fields.next())
    else {
        return Ok(None);
    };
    Ok(Some(Recorded::Sessions(Record {
        sessions: PathBuf::from(OsStr::from_bytes(path)),
        kind,
        built,
        size,
    })))
}

/// removes what `state`'s builds kept pending the store's adds before Shikumi's cache, beside the
/// state directory and in `root`: nothing reads it since, and the copy in memory would hold its
/// bytes until a reboot. what isn't there is nothing to remove.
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

/// a directory's name under the root: its path's hash, so two state directories or worktrees
/// never share one, and what it's called, for whoever lists the root.
fn name(disk: &Path) -> String {
    let hash = Sha256::digest(disk.as_os_str().as_bytes()).to_hex();
    let called = disk.file_name().map_or_else(
        || "directory".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    format!("{}-{called}", &hash[..32])
}

/// makes the directory `target`, closed to everyone else, if it isn't there: every directory
/// under the root, and a move's copy on disk, since a worktree's sessions are the user's alone.
pub fn make(target: &Path) -> io::Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(target) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

fn unix_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        })
}

struct Filesystem {
    /// whether it's a memory filesystem, which only Linux's tmpfs is here.
    memory: bool,
    free: u64,
    size: u64,
}

/// tmpfs's magic number, as Linux's `include/uapi/linux/magic.h` defines it, which `statfs`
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

/// the size of the filesystem `path` is on and what's free there, none where it can't be read:
/// the one read of a filesystem's room, which the memory root and the cache's bound share.
/// `statvfs` counts blocks in its fragment size, which `statfs`'s block size needn't be.
pub fn space_at(path: &Path) -> Option<Space> {
    let stat = rustix::fs::statvfs(path).ok()?;
    Some(Space {
        size: stat.f_blocks.saturating_mul(stat.f_frsize),
        free: stat.f_bavail.saturating_mul(stat.f_frsize),
    })
}

/// what the filesystem `path` is on and `machine` have free, as a root reads its own; none where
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

/// whether a program can run from the filesystem `path` is on, none where it can't be read: a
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

/// bytes free on the filesystem `path` is on, none where it can't be read: what a build checks a
/// memory filesystem against before a unit's run directory goes there.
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
    // on: a planted meminfo gives its own numbers, and one that can't be read gives no room.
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

    // the flag alone decides: a mount that forbids execution places executables by copy, and
    // one that doesn't by a link, whatever else it says.
    #[test]
    fn a_mount_flagged_noexec_runs_nothing_and_any_other_runs_programs() {
        use rustix::fs::StatVfsMountFlags as Flags;
        assert!(!executes(Flags::NOEXEC));
        assert!(!executes(Flags::NOEXEC | Flags::NOSUID | Flags::NODEV));
        assert!(executes(Flags::empty()));
        assert!(executes(Flags::NOSUID | Flags::NODEV | Flags::RDONLY));
    }

    // the read is of the mount the path is on: a tmpfs mounted `MS_NOEXEC`, in a user and mount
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

    // a move in leaves the reserve available on the machine as well as free on the memory
    // filesystem, since what it copies there takes the machine's memory too: a machine just over
    // the reserve holds it now, but not with a worktree moved in, until what goes out for it
    // makes the room back.
    #[test]
    fn a_move_in_leaves_the_reserve_available_on_the_machine() {
        let just_over = Room {
            available: RESERVE + 100,
            ..roomy()
        };
        assert!(just_over.holds_reserve());
        assert!(
            !just_over.lands(0, 1000),
            "a move in was let take the machine under the reserve"
        );
        assert!(just_over.lands(1000, 1000));
    }

    // what builds kept pending the store's adds before Shikumi's cache, beside the state
    // directory and in the memory root, goes, and a second removal finds nothing to do.
    #[test]
    fn what_builds_kept_pending_before_the_cache_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, _) = setup(directory.path());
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
    /// a meminfo there that no test writes, a state directory, and a worktree's sessions
    /// directory, none of them made.
    fn setup(directory: &Path) -> (Root, StateDir, PathBuf) {
        let root = Root {
            dir: directory.join("root"),
            machine: Machine::at(&directory.join("meminfo")),
        };
        make(&root.dir).unwrap();
        let state = StateDir::new(directory.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let sessions = directory.join("worktree/.shikumi/roots/sessions");
        (root, state, sessions)
    }

    /// a build placed in `root` with `room` free, its build lock taken first.
    fn place_at(
        root: &Root,
        room: Option<Room>,
        state: &StateDir,
        sessions: &Path,
    ) -> io::Result<Placed> {
        place_in(
            (Some(root), root.building()?),
            room,
            state,
            sessions,
            |_| {},
        )
    }

    fn record(root: &Root, sessions: &Path) -> Record {
        match read_record(&root.record_of(sessions)).unwrap() {
            Some(Recorded::Sessions(record)) => record,
            other => panic!("the worktree's record reads {other:?}"),
        }
    }

    fn on_disk(state: &StateDir) -> Dirs {
        Dirs {
            engine: state.engine(),
            handed: state.handed(),
        }
    }

    // the bound is a quarter of the memory filesystem and an eighth of the machine, whichever is
    // less, and the reserve has to hold on both.
    #[test]
    fn the_bound_is_the_lesser_share_and_the_reserve_holds_on_both() {
        assert_eq!(roomy().bound(), 4 * GIB);
        let small_machine = Room {
            total: 16 * GIB,
            ..roomy()
        };
        assert_eq!(small_machine.bound(), 2 * GIB);
        assert!(roomy().holds_reserve());
        assert!(!short().holds_reserve());
        let machine_short = Room {
            available: GIB,
            ..roomy()
        };
        assert!(!machine_short.holds_reserve());
    }

    // a worktree's first build with room puts its sessions in memory behind a link at their path,
    // and works beside them there, with the disk's directories to go on in once memory fills.
    #[test]
    fn a_first_build_with_room_homes_its_sessions_in_memory_and_works_beside_them() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, sessions) = setup(directory.path());
        let placed = place_at(&root, Some(roomy()), &state, &sessions).unwrap();
        let Work::InMemory { memory, disk } = &placed.work else {
            panic!("a first build with room worked at {:?}", placed.work);
        };
        assert_eq!(
            std::fs::read_link(&sessions).unwrap(),
            root.home_of(&sessions)
        );
        assert!(root.home_of(&sessions).is_dir());
        assert!(memory.engine.starts_with(&root.dir) && memory.engine.is_dir());
        assert!(memory.handed.starts_with(&root.dir) && memory.handed.is_dir());
        assert_eq!(disk, &on_disk(&state));
        let recorded = record(&root, &sessions);
        assert_eq!(recorded.kind, Kind::Memory);
        assert!(recorded.built > 0);
    }

    // a worktree first built under the reserve works on disk, and says that's why.
    #[test]
    fn a_first_build_under_the_reserve_works_on_disk_and_says_why() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, sessions) = setup(directory.path());
        let placed = place_at(&root, Some(short()), &state, &sessions).unwrap();
        assert_eq!(placed.work, Work::OnDisk(on_disk(&state), Left::Short));
        assert!(
            !std::fs::symlink_metadata(&sessions)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(record(&root, &sessions).kind, Kind::Disk(Left::Short));
    }

    // a room that can't be read can't keep the reserve: the build works on disk and says the
    // room was unread, not that a reading fell short, whether the sessions are new or in memory.
    #[test]
    fn a_build_whose_room_cant_be_read_works_on_disk_and_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, sessions) = setup(directory.path());
        let placed = place_at(&root, None, &state, &sessions).unwrap();
        assert_eq!(placed.work, Work::Unread(on_disk(&state)));
        drop(placed);
        let other = directory.path().join("other-sessions");
        place_at(&root, Some(roomy()), &state, &other).unwrap();
        let placed = place_at(&root, None, &state, &other).unwrap();
        assert_eq!(placed.work, Work::Unread(on_disk(&state)));
    }

    // a build that starts under the reserve keeps its worktree's sessions in memory, what they
    // held still there for its units to seed from, alone or beside another build of the user, and
    // works on disk: its run directories, and so its outputs, go there from its first run.
    #[test]
    fn a_build_under_the_reserve_keeps_its_sessions_in_memory_and_works_on_disk() {
        for beside_another in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (root, state, sessions) = setup(directory.path());
            let other = directory.path().join("other/.shikumi/roots/sessions");
            let running =
                beside_another.then(|| place_at(&root, Some(roomy()), &state, &other).unwrap());
            drop(place_at(&root, Some(roomy()), &state, &sessions).unwrap());
            std::fs::write(sessions.join("kept"), "x").unwrap();
            let placed = place_at(&root, Some(short()), &state, &sessions).unwrap();
            assert_eq!(
                placed.work,
                Work::OnDisk(on_disk(&state), Left::Short),
                "beside another build: {beside_another}"
            );
            assert_eq!(
                std::fs::read_link(&sessions).unwrap(),
                root.home_of(&sessions),
                "the sessions left memory, beside another build: {beside_another}"
            );
            assert_eq!(std::fs::read(sessions.join("kept")).unwrap(), b"x");
            assert_eq!(record(&root, &sessions).kind, Kind::Memory);
            drop((placed, running));
            assert_eq!(
                root.orphans(&upkeeping(&root)).unwrap(),
                Vec::<PathBuf>::new()
            );
        }
    }

    // a restart empties the root and leaves the link: the next build makes the directory again,
    // empty, and goes on in memory.
    #[test]
    fn a_link_whose_directory_went_with_a_restart_gets_an_empty_one() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, sessions) = setup(directory.path());
        drop(place_at(&root, Some(roomy()), &state, &sessions).unwrap());
        std::fs::remove_dir(root.home_of(&sessions)).unwrap();
        let placed = place_at(&root, Some(roomy()), &state, &sessions).unwrap();
        assert!(matches!(placed.work, Work::InMemory { .. }));
        assert!(sessions.is_dir());
        assert_eq!(std::fs::read_dir(&sessions).unwrap().count(), 0);
    }

    // without a memory root a build works on disk, and a link left from when there was one is
    // replaced by a directory.
    #[test]
    fn without_a_root_a_build_works_on_disk() {
        let directory = tempfile::tempdir().unwrap();
        let (_, state, sessions) = setup(directory.path());
        std::fs::create_dir_all(sessions.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(directory.path().join("gone"), &sessions).unwrap();
        let cache = crate::CacheDir::new(directory.path().join("cache"));
        let building = Locks::Cache(&cache).building().unwrap();
        let placed = place_in((None, building), None, &state, &sessions, |_| {}).unwrap();
        assert_eq!(placed.work, Work::NoRoot(on_disk(&state)));
        assert!(
            !std::fs::symlink_metadata(&sessions)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    // the sweep takes out what serves nothing: a deleted worktree's sessions, a link that leads
    // elsewhere now, a deleted state directory's run directories and a worktree on disk that's
    // gone. what a live worktree or state directory uses stays, and so does its record.
    #[test]
    fn the_sweep_takes_only_what_serves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, live) = setup(directory.path());
        let deleted = directory.path().join("deleted/.shikumi/roots/sessions");
        let moved = directory.path().join("moved/.shikumi/roots/sessions");
        let on_disk = directory.path().join("on-disk/.shikumi/roots/sessions");
        for sessions in [&live, &deleted, &moved] {
            drop(place_at(&root, Some(roomy()), &state, sessions).unwrap());
        }
        drop(place_at(&root, Some(short()), &state, &on_disk).unwrap());
        let gone_state = StateDir::new(directory.path().join("gone-state"));
        std::fs::create_dir_all(gone_state.root()).unwrap();
        drop(place_at(&root, Some(roomy()), &gone_state, &live).unwrap());
        shikumi_tree::remove_tree(&directory.path().join("deleted")).unwrap();
        std::fs::remove_file(&moved).unwrap();
        std::os::unix::fs::symlink(directory.path(), &moved).unwrap();
        shikumi_tree::remove_tree(&directory.path().join("on-disk")).unwrap();
        shikumi_tree::remove_tree(gone_state.root()).unwrap();
        let upkeep = upkeeping(&root);
        let going = root.orphans(&upkeep).unwrap();
        let named: Vec<String> = going
            .iter()
            .map(|dir| dir.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(going.len(), 4, "{named:?}");
        assert!(root.home_of(&live).is_dir());
        let mut kept: Vec<PathBuf> = root
            .records()
            .unwrap()
            .into_iter()
            .map(|r| r.sessions)
            .collect();
        kept.sort();
        assert_eq!(kept, vec![live.clone()]);
        assert!(state.root().is_dir());
        assert!(
            in_root(&root, &state).engine.is_dir(),
            "the live state directory's run directories went"
        );
        // what the sweep took out is returned again until it's removed.
        assert_eq!(root.orphans(&upkeep).unwrap().len(), 4);
        assert_eq!(root.leftovers(&upkeep).unwrap(), Vec::<PathBuf>::new());
    }

    /// the root's upkeep lock, which no other holder has in a test.
    fn upkeeping(root: &Root) -> Upkeeping {
        Locks::Root(root)
            .upkeep()
            .unwrap()
            .expect("nothing else holds a test root's upkeep")
    }

    // what moves that stopped part way left goes with the next sweep: a copy into memory of a
    // worktree still on disk is taken out of use, and the sessions a move in replaced and a copy
    // out of memory that didn't land are found where they are. the worktrees, their records and
    // what's in memory for one stay.
    #[test]
    fn the_sweep_takes_what_a_stopped_move_left() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, in_memory) = setup(directory.path());
        let on_disk = directory.path().join("on-disk/.shikumi/roots/sessions");
        drop(place_at(&root, Some(roomy()), &state, &in_memory).unwrap());
        drop(place_at(&root, Some(short()), &state, &on_disk).unwrap());
        let copied_in = root.move_ends(&on_disk, Direction::In).copy;
        let Replaced::Aside(left) = root.move_ends(&on_disk, Direction::In).replaced else {
            unreachable!("a move in puts what it replaces aside");
        };
        let coming = root.move_ends(&in_memory, Direction::Out).copy;
        for dir in [&copied_in, &left, &coming] {
            std::fs::create_dir_all(dir.join("key/session")).unwrap();
            std::fs::write(dir.join("key/session/f"), "x").unwrap();
        }
        let upkeep = upkeeping(&root);
        assert_eq!(
            root.orphans(&upkeep).unwrap(),
            vec![root.going(&copied_in).unwrap()]
        );
        assert!(!copied_in.exists(), "the copy in memory stayed in use");
        let mut left_on_disk = root.leftovers(&upkeep).unwrap();
        left_on_disk.sort();
        let mut expected = vec![left, coming];
        expected.sort();
        assert_eq!(left_on_disk, expected);
        assert!(root.home_of(&in_memory).is_dir());
        assert!(on_disk.is_dir());
        let mut kept: Vec<PathBuf> = root
            .records()
            .unwrap()
            .into_iter()
            .map(|record| record.sessions)
            .collect();
        kept.sort();
        let mut both = vec![in_memory, on_disk];
        both.sort();
        assert_eq!(
            kept, both,
            "a worktree's record went with what its move left"
        );
    }

    // a worktree's sessions copied into memory take the disk's place only if no build of it
    // started since the copy began, and the same holds the other way.
    #[test]
    fn a_move_lands_only_if_no_build_started_since_it_began() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, sessions) = setup(directory.path());
        drop(place_at(&root, Some(short()), &state, &sessions).unwrap());
        std::fs::write(sessions.join("on-disk"), "x").unwrap();
        let since = record(&root, &sessions).built;
        let upkeep = upkeeping(&root);
        let home = root.move_ends(&sessions, Direction::In).copy;
        make(&home).unwrap();
        std::fs::write(home.join("copied"), "x").unwrap();
        // a build started meanwhile.
        drop(place_at(&root, Some(short()), &state, &sessions).unwrap());
        assert_eq!(
            root.land(&upkeep, &sessions, Direction::In, since).unwrap(),
            None
        );
        let since = record(&root, &sessions).built;
        let aside = root
            .land(&upkeep, &sessions, Direction::In, since)
            .unwrap()
            .expect("nothing built");
        assert!(aside.join("on-disk").exists());
        assert!(sessions.join("copied").exists());
        assert_eq!(record(&root, &sessions).kind, Kind::Memory);
        // a move in once it's in lands nothing.
        let since = record(&root, &sessions).built;
        assert_eq!(
            root.land(&upkeep, &sessions, Direction::In, since).unwrap(),
            None
        );
        let copied = root.move_ends(&sessions, Direction::Out).copy;
        make(&copied).unwrap();
        std::fs::write(copied.join("back"), "x").unwrap();
        let going = root
            .land(&upkeep, &sessions, Direction::Out, since)
            .unwrap()
            .expect("nothing built");
        assert!(going.join("copied").exists());
        assert!(sessions.join("back").exists());
        assert!(
            !std::fs::symlink_metadata(&sessions)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(record(&root, &sessions).kind, Kind::Disk(Left::Bound));
        // a worktree the bound took out stays out as it builds, until it's moved back.
        let placed = place_at(&root, Some(roomy()), &state, &sessions).unwrap();
        assert_eq!(placed.work, Work::OnDisk(on_disk(&state), Left::Bound));
    }

    // a record keeps its build time when its owner writes its size, and reads back whole,
    // whatever its path holds.
    #[test]
    fn a_size_keeps_the_rest_of_the_record() {
        let directory = tempfile::tempdir().unwrap();
        let (root, state, _) = setup(directory.path());
        let sessions = directory.path().join("a\nb/.shikumi/roots/sessions");
        drop(place_at(&root, Some(roomy()), &state, &sessions).unwrap());
        let before = record(&root, &sessions);
        root.set_size(&sessions, 591 << 20).unwrap();
        let after = record(&root, &sessions);
        assert_eq!(after.size, 591 << 20);
        assert_eq!(
            (after.built, after.kind, &after.sessions),
            (before.built, before.kind, &sessions)
        );
    }
}
