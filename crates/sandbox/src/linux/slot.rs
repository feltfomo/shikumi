//! a slot as Shikumi holds it. that's what its last run had bound, the difference the next run
//! makes to that, and its view, which it empties between runs, so nothing a run leaves reaches the
//! next.
//! the slot's process, which makes the changes and mounts the view, is the parent module's.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use rustix::fs::{IFlags, Timestamps, XattrFlags};
use rustix::io::Errno;
use shikumi_parallel::thread::Dedicated;
use shikumi_tree::Keep;
use shikumi_witness::AsFound;
use shikumi_witness::copy::Room;

use super::{
    Check, Descriptors, InScratch, Leaks, Life, Message, Mode, Mount, Output, Prepared, Reach, Run,
    Stacks, Strings, Unmount, cstr, diagnosed, id_map, next_message, now_ns, pipe, send,
    socket_pair, spawn_and_wait, tail,
};
use crate::{
    Bind, Cause, Entries, Entry, Exit, Full, Network, Ran, SandboxError, Setup, Spec, Times, Watch,
    WatchLimit,
};

/// a path inside the sandbox in its one spelling, absolute, without `.` or `..`, and without
/// repeated or trailing slashes. a target is made as the caller's user on the host's filesystem, so
/// one that climbed out with `..` would make files beside the root. the slot's lookups key a
/// target by its bytes, so two spellings of one path would be two targets.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Target(PathBuf);

impl Target {
    fn new(path: PathBuf) -> Result<Self, SandboxError> {
        // a target already spelled once, as every one the engine makes is, is taken as it is.
        let bytes = path.as_os_str().as_bytes();
        let spelled_once = bytes == b"/"
            || bytes
                .strip_prefix(b"/")
                .is_some_and(|below| below.split(|&b| b == b'/').all(one_name));
        if spelled_once {
            return Ok(Self(path));
        }
        let mut components = path.components();
        let plain = components.next() == Some(std::path::Component::RootDir)
            && components.all(|c| matches!(c, std::path::Component::Normal(_)));
        if !plain {
            return Err(invalid(
                &path,
                "a sandbox target has to be an absolute path without `.` or `..`",
            ));
        }
        Ok(Self(path.components().collect()))
    }

    /// the target's bytes, which the slot compares targets by.
    fn key(&self) -> &[u8] {
        self.0.as_os_str().as_bytes()
    }

    /// the target below the root, as the slot's process looks it up there and the slot's
    /// lookups key it.
    fn below_root(&self) -> Result<Arc<CStr>, SandboxError> {
        let below = CString::new(&self.key()[1..]).map_err(|nul| at(self)(nul.into()))?;
        Ok(Arc::from(below))
    }

    /// whether the target is `other` or lies below it.
    fn within(&self, other: &Target) -> bool {
        self.key()
            .strip_prefix(other.key())
            .is_some_and(|rest| rest.is_empty() || rest[0] == b'/' || other.key() == b"/")
    }

    /// each directory above the target but `/`, outermost first.
    fn above(&self) -> impl Iterator<Item = &Path> {
        let bytes = self.key();
        (1..bytes.len())
            .filter(|&at| bytes[at] == b'/')
            .map(|at| Path::new(OsStr::from_bytes(&bytes[..at])))
    }
}

impl std::ops::Deref for Target {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Target {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// where `path`, a target or a directory above one, lies in the control namespace, under the root.
fn under(root: &Path, path: &Path) -> PathBuf {
    root.join(path.strip_prefix("/").expect("a target is absolute"))
}

/// a bind as a slot has it made. it holds what it's checked against when the next run asks for one
/// at the same target, and whether its source is a directory, which a bind made again keeps. only
/// a new one has its source looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Applied {
    target: Target,
    source: PathBuf,
    writable: bool,
    directory: bool,
}

impl Applied {
    /// whether it's a writable directory, the program's own, which no other bind may lie in.
    fn writable_directory(&self) -> bool {
        self.writable && self.directory
    }
}

/// a slot's lasting binds, in the order they're made. a run has a handful, since its closure
/// goes as its entries, so each is found by looking through them.
#[derive(Debug, Default)]
struct Lasting {
    list: Vec<Applied>,
    /// whether a bind comes before one it lies under, so a later mount hides it. such a list is
    /// made whole each run, since changing one of its binds changes what the others show. a bind
    /// lies under another when its target, or a directory above it, is the other's target.
    inverted: bool,
}

impl Lasting {
    fn with_capacity(binds: usize) -> Self {
        Self {
            list: Vec::with_capacity(binds),
            inverted: false,
        }
    }

    #[cfg(test)]
    fn new(list: Vec<Applied>) -> Self {
        let mut lasting = Self::with_capacity(list.len());
        for bind in list {
            lasting.push(bind);
        }
        lasting
    }

    /// adds a bind after the ones it has.
    fn push(&mut self, bind: Applied) {
        self.inverted |= self
            .list
            .iter()
            .any(|earlier| earlier.target.within(&bind.target));
        self.list.push(bind);
    }

    /// where the binds at `target` are, in the list's order.
    fn at<'a>(&'a self, target: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
        self.list
            .iter()
            .enumerate()
            .filter(move |(_, bind)| bind.target.key() == target)
            .map(|(index, _)| index)
    }
}

/// the entries a slot has, from the first run that handed any until one hands none, changed by
/// what each run hands it, so working a run out costs what changed, not how many there are. an
/// entry is bound in the slot's view, or stands there as a link if its source is one.
#[derive(Debug, Default)]
struct Members {
    /// how many runs have taken entries.
    taken: u64,
    /// the bound entries by name, in the order of `checks`, which removing one by a swap with
    /// the last keeps.
    bound: IndexMap<Box<[u8]>, Member>,
    /// each bound entry's check, which the slot's process reads after a run. it's changed between
    /// runs, when the process holds no run.
    checks: Arc<Vec<Check>>,
    /// the bound entries' names, which the process tells a change it hears by, shared and
    /// changed as `checks` are.
    names: Arc<HashSet<Box<[u8]>>>,
    /// the entries whose sources are links, by name, with what each says.
    links: BTreeMap<Box<[u8]>, PathBuf>,
}

/// a bound entry's source, and whether it's a directory, which its mountpoint is made as.
#[derive(Debug)]
struct Member {
    source: PathBuf,
    directory: bool,
}

/// what a run does with a slot's entries.
#[derive(Debug)]
enum Handoff {
    /// it hands them, as the difference from those the slot has.
    Given(Entries),
    /// it hands none, so those the slot has go.
    Dropped,
}

/// whether the slot's process has a slot's entries bound as a run starts, which decides what the
/// run binds of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mounted {
    /// no, since the process is new, and so is its view, so the run binds every one.
    New,
    /// yes, in the view the process has had since it started, so the run binds and takes down
    /// what changed.
    Kept,
}

/// what taking a run's entries changes, the entries the slot's process takes down, those it binds
/// and looks up after the run, and the links that go.
#[derive(Default)]
struct Taken {
    unmounts: Vec<Unmount>,
    mounts: Vec<Mount>,
    made: Vec<Check>,
    stale: Vec<CString>,
}

/// whether `name` is one name in a directory, not empty, not `.` or `..`, and without a `/`.
fn one_name(name: &[u8]) -> bool {
    !name.is_empty() && name != b"." && name != b".." && !name.contains(&b'/')
}

impl Members {
    fn is_empty(&self) -> bool {
        self.bound.is_empty() && self.links.is_empty()
    }

    fn has(&self, name: &[u8]) -> bool {
        self.bound.contains_key(name) || self.links.contains_key(name)
    }

    /// the target of the entry named `name`, a name in its one spelling.
    fn target(within: &Target, name: &[u8]) -> Target {
        Target(within.join(OsStr::from_bytes(name)))
    }

    /// takes `handoff` into the slot's record of its entries in the view at `within`, and says what
    /// the slot's process changes for it.
    fn take(
        &mut self,
        root: &Path,
        within: &Target,
        handoff: Handoff,
        mounted: Mounted,
    ) -> Result<Taken, SandboxError> {
        match handoff {
            Handoff::Given(entries) => self.change(root, within, entries, mounted),
            Handoff::Dropped => {
                let mut taken = Taken::default();
                if mounted == Mounted::Kept {
                    taken.unmounts = self.unmounts(root, within)?;
                }
                for name in std::mem::take(&mut self.links).into_keys() {
                    taken
                        .stale
                        .push(c_under(root, &Self::target(within, &name))?);
                }
                self.bound.clear();
                self.checks = Arc::default();
                self.names = Arc::default();
                Ok(taken)
            }
        }
    }

    /// takes every bound entry down, the last first.
    fn unmounts(&self, root: &Path, within: &Target) -> Result<Vec<Unmount>, SandboxError> {
        self.bound
            .iter()
            .rev()
            .map(|(name, member)| {
                Ok(Unmount {
                    target: c_under(root, &Self::target(within, name))?,
                    directory: member.directory,
                    reuse: None,
                })
            })
            .collect()
    }

    /// takes `entries`, the difference from what the slot has.
    fn change(
        &mut self,
        root: &Path,
        within: &Target,
        entries: Entries,
        mounted: Mounted,
    ) -> Result<Taken, SandboxError> {
        let Entries {
            after,
            removed,
            added,
        } = entries;
        if after != self.taken {
            return Err(invalid(
                within,
                "a run's entries were handed against another run than its slot's last",
            ));
        }
        self.taken += 1;
        let mut taken = Taken::default();
        for name in removed {
            let name = name.into_vec();
            let target = Self::target(within, &name);
            if let Some((index, _, member)) = self.bound.swap_remove_full(&*name) {
                Arc::make_mut(&mut self.checks).swap_remove(index);
                Arc::make_mut(&mut self.names).remove(&*name);
                if mounted == Mounted::Kept {
                    taken.unmounts.push(Unmount {
                        target: c_under(root, &target)?,
                        directory: member.directory,
                        reuse: None,
                    });
                }
            } else if self.links.remove(&*name).is_some() {
                taken.stale.push(c_under(root, &target)?);
            } else {
                return Err(invalid(
                    &target,
                    "a run removed an entry its slot doesn't have",
                ));
            }
        }
        let new = match mounted {
            Mounted::Kept => self.bound.len(),
            Mounted::New => 0,
        };
        for Entry { name, source } in added {
            let name = name.into_vec().into_boxed_slice();
            let target = Self::target(within, &name);
            if !one_name(&name) {
                return Err(invalid(
                    &target,
                    "an entry's name is one name, not `.` or `..`",
                ));
            }
            if self.has(&name) {
                return Err(invalid(
                    &target,
                    "a run added an entry its slot has already",
                ));
            }
            let metadata = std::fs::symlink_metadata(&source).map_err(at(&source))?;
            // a link is shown as that link, as a daemon's sandbox shows an input that's one.
            if metadata.is_symlink() {
                let text = std::fs::read_link(&source).map_err(at(&source))?;
                self.links.insert(name, text);
                continue;
            }
            Arc::make_mut(&mut self.checks).push(Check {
                target: target.below_root()?,
                identity: (metadata.dev(), metadata.ino()),
            });
            let directory = metadata.is_dir();
            Arc::make_mut(&mut self.names).insert(name.clone());
            self.bound.insert(name, Member { source, directory });
        }
        // a mountpoint a removed entry leaves is renamed to the one an added entry of its kind
        // needs, so the view keeps its mountpoints across runs.
        let mut reusable = Reusable::default();
        for (at, unmount) in taken.unmounts.iter().enumerate() {
            reusable.of(unmount.directory).push(at);
        }
        for ((name, member), check) in self.bound.iter().zip(self.checks.iter()).skip(new) {
            let target = c_under(root, &Self::target(within, name))?;
            if let Some(at) = reusable.of(member.directory).pop() {
                taken.unmounts[at].reuse = Some(target.clone());
            }
            taken.mounts.push(Mount {
                source: c(&member.source)?,
                target,
                // the view they're in is mounted when the slot's process starts.
                ancestors: Vec::new(),
                directory: member.directory,
                read_only: true,
            });
            taken.made.push(check.clone());
        }
        Ok(taken)
    }
}

/// the mountpoints a run's removed entries leave, by where they are among its unmounts, kept apart
/// by kind, since a directory's mountpoint can stand only for a directory and a file's for a file.
#[derive(Debug, Default)]
struct Reusable {
    files: Vec<usize>,
    directories: Vec<usize>,
}

impl Reusable {
    fn of(&mut self, directory: bool) -> &mut Vec<usize> {
        if directory {
            &mut self.directories
        } else {
            &mut self.files
        }
    }
}

/// what a program can change about the view beyond its entries, as it was when the slot's process
/// mounted it, so emptying it between runs puts that back too. that's its mode, its times, its
/// extended attributes, ACLs among them, and its inode flags.
#[derive(Debug)]
struct Recorded {
    mode: u32,
    times: Timestamps,
    attributes: Vec<(CString, Vec<u8>)>,
    flags: Option<IFlags>,
}

/// what the slot's process and the thread that waits for it share, the slot's setup, which stays
/// alive until the process has ended, and the run it was last sent, until the next is worked out.
struct Shared {
    prepared: Prepared,
    run: Mutex<Option<Arc<Run>>>,
}

/// a slot's process, and how Shikumi talks to it. dropping it ends the process.
struct Process {
    life: Arc<Life>,
    shared: Arc<Shared>,
    commands: OwnedFd,
    reports: tokio::net::unix::pipe::Receiver,
    /// the thread held for the process's life, handed to `ending` when the process is ended.
    thread: Option<Dedicated<()>>,
    ending: Arc<Ending>,
}

/// a slot whose process is running, and what its last run left bound.
struct Live {
    process: Process,
    uid: u32,
    gid: u32,
    lasting: Lasting,
    written: Written,
    /// the directories the slot's process watches, as of its last run.
    watched: Watched,
    /// the view its process handed over, shared with the blocking pool while a run is worked
    /// out there. only its drop takes it.
    view: Option<Arc<Opened>>,
    members: Members,
    /// how many runs the slot has made.
    runs: u64,
}

impl Drop for Live {
    fn drop(&mut self) {
        // the view's descriptor can be the last hold on its copy of the tmpfs, which closing it
        // frees with whatever the last run left there, and the slot's records can name a whole
        // closure's entries. neither is work for the thread dropping them, often a runtime's. the
        // process is still ended here, so the slot's wait for its thread starts at once.
        let view = self.view.take();
        let records = (
            std::mem::take(&mut self.members),
            std::mem::take(&mut self.lasting),
            std::mem::take(&mut self.written),
            std::mem::take(&mut self.watched),
        );
        crate::after_drop(move || drop((view, records)));
    }
}

/// the threads of a slot's processes that were ended, which come back once the kernel has ended
/// every process of theirs. a process is ended wherever its `Process` is dropped, inside a run's
/// future among other places, so its thread is kept here for the slot to wait for.
#[derive(Debug, Default)]
struct Ending(Mutex<Vec<Dedicated<()>>>);

impl Ending {
    fn threads(&self) -> std::sync::MutexGuard<'_, Vec<Dedicated<()>>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, thread: Dedicated<()>) {
        let mut threads = self.threads();
        for ended in threads.extract_if(.., |thread| thread.is_finished()) {
            let _ = ended.wait();
        }
        threads.push(thread);
    }

    /// waits for every thread handed over so far.
    fn join(&self) {
        for thread in std::mem::take(&mut *self.threads()) {
            let _ = thread.wait();
        }
    }

    fn is_empty(&self) -> bool {
        self.threads().is_empty()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // the process is killed, and the kernel ends every process its runs started before it
        // can be reaped, which its thread waits for.
        self.life.cancel();
        if let Some(thread) = self.thread.take() {
            self.ending.push(thread);
        }
    }
}

/// where a slot is in its life.
enum State {
    /// no process of the slot's runs, since none has run yet, or the last found a bind changed or
    /// its output moved. the slot's entries stay, which the next run binds whole, in the new view
    /// of a new process.
    Fresh(Members),
    /// the slot's process waits for the next run.
    Idle(Box<Live>),
    /// the slot's process has ended, or a run holds it. a run takes it out for its whole length
    /// and puts it back only once it has ended cleanly, so a run that fails part way, or is
    /// dropped, leaves the slot ended and its process ends with the run.
    Ended,
}

/// a build slot's sandbox, one user namespace and its mount namespaces, kept from the slot's first
/// run until it's dropped or starts again, which ends them and everything in them.
pub(crate) struct Slot {
    root: PathBuf,
    view: crate::View,
    network: Network,
    state: State,
    leaks: Leaks,
    ending: Arc<Ending>,
    /// where a test holds each of the slot's threads once it has reaped the slot's process, to
    /// stand for a kernel slow to end the slot's namespaces.
    #[cfg(test)]
    hold: Option<Arc<tests::Hold>>,
    /// where a test sees which threads open the slot's view and drop it.
    #[cfg(test)]
    seen: Option<Arc<tests::Seen>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.state = State::Ended;
        // a thread comes back only once the kernel has taken down the slot's namespaces and every
        // mount of its last closure in them, so it's waited for off the runtime's workers. a slot
        // that was ended has nothing left to wait for.
        if !self.ending.is_empty() {
            let ending = self.ending.clone();
            crate::after_drop(move || ending.join());
        }
    }
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.state {
            State::Fresh(_) => "fresh",
            State::Idle(_) => "idle",
            State::Ended => "ended",
        };
        f.debug_struct("Slot")
            .field("root", &self.root)
            .field("state", &state)
            .finish()
    }
}

fn invalid(path: &Path, why: &'static str) -> SandboxError {
    SandboxError::Io {
        path: path.to_owned(),
        source: io::Error::new(io::ErrorKind::InvalidInput, why),
    }
}

/// an I/O failure at `path`, as the run reports it.
fn at(path: &Path) -> impl FnOnce(io::Error) -> SandboxError + use<> {
    let path = path.to_owned();
    move |source| SandboxError::Io { path, source }
}

/// the directory a target is in, by its bytes, or `None` for `/`.
fn parent(target: &[u8]) -> Option<&[u8]> {
    and_above(target).nth(1)
}

/// a target's bytes and each directory above it, by their bytes, nearest first, up to `/`.
fn and_above(target: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(Some(target), |path| {
        match path.iter().rposition(|&b| b == b'/') {
            Some(0) if path.len() > 1 => Some(&path[..1]),
            Some(0) | None => None,
            Some(slash) => Some(&path[..slash]),
        }
    })
}

fn c(path: &Path) -> Result<CString, SandboxError> {
    cstr(path).map_err(at(path))
}

/// `path` under the root as the control namespace has it.
fn c_under(root: &Path, path: &Path) -> Result<CString, SandboxError> {
    c(&under(root, path))
}

fn nul_free(bytes: Vec<u8>, what: &str) -> Result<CString, SandboxError> {
    CString::new(bytes).map_err(|_| {
        SandboxError::Run(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the program's {what} holds a NUL"),
        ))
    })
}

/// the directories `path` needs that `made` lacks, outermost first, now counted in `made`. a
/// directory is made only with every one above it, so the walk up from `path` stops at the first
/// one already there.
fn unmade<'a>(path: &'a Path, made: &mut BTreeSet<PathBuf>) -> Vec<&'a Path> {
    let mut missing: Vec<&Path> = path
        .ancestors()
        .take_while(|ancestor| *ancestor != Path::new("/") && !made.contains(*ancestor))
        .collect();
    missing.reverse();
    made.extend(missing.iter().map(|ancestor| ancestor.to_path_buf()));
    missing
}

/// the directories above `target`, every one, under the root, outermost first. they're for what's
/// made each run whatever the last made, and for the view's way from the root.
fn every_above(root: &Path, target: &Target) -> Result<Vec<CString>, SandboxError> {
    target.above().map(|above| c_under(root, above)).collect()
}

/// the mounts that make `binds`, in order, with the directories each needs made first, each made
/// once in a run. one made by an earlier run is still there, and making it again is fine. a bind
/// may lie only below read-only ones (see [`plan`]), where nothing can be made, so a target
/// under an earlier bind lands at a directory that bind's source has, or its mount fails.
fn mounts(root: &Path, binds: &[&Applied]) -> Result<Vec<Mount>, SandboxError> {
    let mut made = BTreeSet::new();
    let mut mounts = Vec::with_capacity(binds.len());
    for bind in binds {
        let mut ancestors = Vec::new();
        if let Some(parent) = bind.target.parent() {
            for ancestor in unmade(parent, &mut made) {
                ancestors.push(c_under(root, ancestor)?);
            }
        }
        mounts.push(Mount {
            source: c(&bind.source)?,
            target: c_under(root, &bind.target)?,
            ancestors,
            directory: bind.directory,
            read_only: !bind.writable,
        });
    }
    Ok(mounts)
}

/// which binds a run keeps of the slot's.
#[derive(Debug)]
struct Kept {
    /// for each bind of the run, whether the slot keeps it.
    next: Vec<bool>,
    /// for each bind the slot had, whether it stays for the run.
    previous: Vec<bool>,
}

/// which of `next` the slot keeps from `previous`, each one that's the same bind, under binds that
/// are all kept too, in `previous` and in `next`. a bind under one that changes goes with it.
/// `held` says, for each bind of `next`, where `previous` has the same bind, if it has it.
/// neither list is inverted, so no two binds share a target and every bind enclosing one comes
/// before it.
fn kept_by(previous: &Lasting, next: &Lasting, held: &[Option<usize>]) -> Kept {
    let mut kept = Kept {
        next: Vec::with_capacity(next.list.len()),
        previous: vec![false; previous.list.len()],
    };
    if previous.inverted || next.inverted {
        kept.next.resize(next.list.len(), false);
        return kept;
    }
    for (bind, &held) in next.list.iter().zip(held) {
        let enclosing_kept = parent(bind.target.key()).is_none_or(|parent| {
            and_above(parent).all(|above| match next.at(above).next() {
                Some(again) => kept.next[again],
                None => previous.at(above).next().is_none(),
            })
        });
        let held = held.filter(|_| enclosing_kept);
        if let Some(held) = held {
            kept.previous[held] = true;
        }
        kept.next.push(held.is_some());
    }
    kept
}

/// a run's changes to the slot, and the binds the slot then has.
struct Planned {
    run: Run,
    /// each of the spec's sorted directories that's shown as the host has it, and why.
    as_found: Vec<(OsString, AsFound)>,
    lasting: Lasting,
    written: Written,
}

/// what a slot wrote into its root rather than bound, the spec's files, by their targets, and
/// the links standing for inputs that are links themselves, by their targets, with what they say.
#[derive(Debug, Default)]
struct Written {
    files: BTreeMap<Target, Vec<u8>>,
    links: BTreeMap<Target, PathBuf>,
}

/// what a slot's last run left that the next is worked out against.
struct Previous<'a> {
    lasting: &'a Lasting,
    written: &'a Written,
    /// the view as the slot holds it, to empty of what the run left there, or `None` in a slot
    /// that keeps its view.
    view: Option<&'a Opened>,
    /// whether the slot hasn't made a run since its process started.
    first: bool,
}

/// what a slot keeps across its runs, and working one out changes.
struct Carried<'a> {
    members: &'a mut Members,
    watched: &'a mut Watched,
}

/// works out a run of `spec` on a slot whose last run left `previous`, with its view at `view`,
/// empties the view of what that run left, and makes this run's sorted copies in it.
fn plan(
    root: &Path,
    view: &Target,
    spec: Spec,
    mode: Mode,
    leaks: Leaks,
    previous: Previous<'_>,
    carried: Carried<'_>,
) -> Result<Planned, SandboxError> {
    let Carried { members, watched } = carried;
    // what the run does with the slot's entries. a run without entries takes down those the slot
    // has.
    let handoff = match spec.entries {
        Some(entries) => Some(Handoff::Given(entries)),
        None => (!members.is_empty()).then_some(Handoff::Dropped),
    };
    // no bind or file may lie at the view or in it, where only the entries and what the program
    // writes are.
    let in_view = |target: &Target| target.within(view);
    let dirs = spec
        .dirs
        .into_iter()
        .map(Target::new)
        .collect::<Result<Vec<_>, _>>()?;
    let scratch_of = |target: &Target| dirs.iter().any(|dir| target.within(dir));
    let had = previous.lasting;
    let mut lasting = Lasting::with_capacity(spec.binds.len());
    // for each lasting bind, where the slot has the same one already.
    let mut held = Vec::with_capacity(spec.binds.len());
    let mut per_run = Vec::new();
    let mut links = BTreeMap::new();
    for Bind {
        source,
        target,
        writable,
    } in spec.binds
    {
        let target = Target::new(target)?;
        if in_view(&target) {
            return Err(invalid(&target, "a bind lies at the slot's view or in it"));
        }
        // a bind the slot holds already shows what its source was when it was made, so only a
        // new one is looked up on the host. a run's cost on this side follows what changed.
        let same = had.at(target.key()).find(|&index| {
            had.list[index].source == source && had.list[index].writable == writable
        });
        let directory = match same.map(|index| &had.list[index]) {
            Some(bind) => bind.directory,
            None => {
                let metadata = std::fs::symlink_metadata(&source).map_err(at(&source))?;
                // a source that's a link is shown as that link, as a daemon's sandbox shows an
                // input that's one. a bind would follow it in the control namespace, where host
                // paths resolve, and show the program whatever on the host it names.
                if metadata.is_symlink() {
                    links.insert(target, std::fs::read_link(&source).map_err(at(&source))?);
                    continue;
                }
                metadata.is_dir()
            }
        };
        let applied = Applied {
            target,
            source,
            writable,
            directory,
        };
        if scratch_of(&applied.target) {
            per_run.push(applied);
        } else {
            lasting.push(applied);
            held.push(same);
        }
    }
    // nothing empties a writable bind but the view between runs, so a bind in one would find
    // whatever the last run left on its way, a link to elsewhere among it.
    let writable: Vec<&Target> = lasting
        .list
        .iter()
        .chain(&per_run)
        .filter(|bind| bind.writable_directory())
        .map(|bind| &bind.target)
        .collect();
    if let Some(inside) = lasting.list.iter().chain(&per_run).find(|bind| {
        writable
            .iter()
            .any(|outer| bind.target.within(outer) && bind.target != **outer)
    }) {
        return Err(invalid(
            &inside.target,
            "a bind lies in a writable directory the run binds, which nothing empties between runs",
        ));
    }
    let kept = kept_by(had, &lasting, &held);
    // a process's view is as new as the process, so a run that's its first binds every entry.
    let mounted = if previous.first {
        Mounted::New
    } else {
        Mounted::Kept
    };
    // the view is emptied while the last run's entries are still the slot's, which keeps their
    // mountpoints. a process's first run finds it as the process mounted it.
    if let Some(opened) = previous.view.filter(|_| !previous.first) {
        clear(opened, members).map_err(at(view))?;
    }
    let mut taken = match handoff {
        Some(handoff) => members.take(root, view, handoff, mounted)?,
        None => Taken::default(),
    };
    let reach = if leaks.unchecked_binds {
        Reach::default()
    } else {
        let held_entries = (!members.bound.is_empty())
            .then(|| (view.key(), taken.made.len() < members.bound.len()));
        let mut reach = reach(root, held_entries, watched)?;
        reach.made.append(&mut taken.made);
        reach.entries = members.checks.clone();
        reach.names = members.names.clone();
        reach
    };
    let (mut shown, mut as_found) = (Vec::new(), Vec::new());
    let mut room = Room::of_a_unit();
    for Entry { name, source } in spec.sorted {
        let target = Members::target(view, name.as_bytes());
        if !one_name(name.as_bytes()) || members.has(name.as_bytes()) {
            return Err(invalid(
                &target,
                "a directory shown sorted is one name in the view that no entry has",
            ));
        }
        let metadata = std::fs::symlink_metadata(&source).map_err(at(&source))?;
        if !metadata.is_dir() {
            return Err(invalid(&source, "only a directory is shown sorted"));
        }
        let copied = match previous.view {
            Some(opened) => sorted_copy(opened, &name, &source, &mut room),
            None => Err(AsFound::Refused),
        };
        let at = c_under(root, &target)?;
        // the copy is bound over itself, so its program can't write it either.
        let (from, identity) = match copied {
            Ok(identity) => (at.clone(), identity),
            Err(why) => {
                as_found.push((name, why));
                (c(&source)?, (metadata.dev(), metadata.ino()))
            }
        };
        let mount = Mount {
            source: from,
            target: at,
            ancestors: Vec::new(),
            directory: true,
            read_only: true,
        };
        let check = Check {
            target: target.below_root()?,
            identity,
        };
        shown.push((mount, check));
    }
    let mut unmounts = taken.unmounts;
    for (bind, _) in had
        .list
        .iter()
        .zip(&kept.previous)
        .rev()
        .filter(|(_, stays)| !**stays)
    {
        unmounts.push(Unmount {
            target: c_under(root, &bind.target)?,
            directory: bind.directory,
            reuse: None,
        });
    }
    let added: Vec<&Applied> = lasting
        .list
        .iter()
        .zip(&kept.next)
        .filter(|(_, kept)| !**kept)
        .map(|(bind, _)| bind)
        .collect();
    let next_files = spec
        .files
        .into_iter()
        .map(|(path, contents)| {
            let target = Target::new(path)?;
            if in_view(&target) {
                return Err(invalid(&target, "a file lies at the slot's view or in it"));
            }
            Ok((target, contents))
        })
        .collect::<Result<BTreeMap<_, _>, SandboxError>>()?;
    let files = &previous.written.files;
    let mut stale_files = taken.stale;
    for path in files.keys().filter(|path| !next_files.contains_key(*path)) {
        stale_files.push(c_under(root, path)?);
    }
    for path in previous.written.links.keys() {
        if !links.contains_key(path) {
            stale_files.push(c_under(root, path)?);
        }
    }
    // every link is made afresh each run. one in a directory the slot empties went with it.
    let mut made_links = Vec::with_capacity(links.len() + members.links.len());
    let entry_links = members
        .links
        .iter()
        .map(|(name, text)| (Members::target(view, name), text));
    for (target, text) in links
        .iter()
        .map(|(target, text)| (target.clone(), text))
        .chain(entry_links)
    {
        made_links.push((
            every_above(root, &target)?,
            c_under(root, &target)?,
            c(text)?,
        ));
    }
    let mut made_mounts = mounts(root, &added)?;
    let scratch_mounts = mounts(root, &per_run.iter().collect::<Vec<_>>())?;
    made_mounts.append(&mut taken.mounts);
    let mut made = BTreeSet::new();
    let mut file_dirs = Vec::new();
    let mut written = Vec::new();
    for (path, contents) in &next_files {
        if files.get(path) == Some(contents) {
            continue;
        }
        if let Some(parent) = path.parent() {
            for ancestor in unmade(parent, &mut made) {
                file_dirs.push(c_under(root, ancestor)?);
            }
        }
        written.push((c_under(root, path)?, contents.clone()));
    }
    let mut scratch = Vec::with_capacity(dirs.len());
    for dir in &dirs {
        scratch.push((every_above(root, dir)?, c_under(root, dir)?));
    }
    let argv = std::iter::once(&spec.arg0)
        .chain(&spec.args)
        .map(|arg| nul_free(arg.as_bytes().to_vec(), "argument"))
        .collect::<Result<_, _>>()?;
    let envp = spec
        .env
        .iter()
        .map(|(name, value)| {
            let mut entry = Vec::with_capacity(name.len() + value.len() + 1);
            entry.extend_from_slice(name.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(value.as_bytes());
            nul_free(entry, "environment")
        })
        .collect::<Result<_, _>>()?;
    let run = Run {
        stamps: Default::default(),
        unmounts_cpu_ns: Default::default(),
        mode,
        unmounts,
        stale_files,
        file_dirs,
        files: written,
        mounts: made_mounts,
        scratch,
        fresh_scratch: leaks.fresh_scratch(previous.first),
        scratch_mounts,
        output: match spec.output {
            Some(Entry { name, source }) => {
                let name = name.into_vec();
                let target = Members::target(view, &name);
                if !one_name(&name) || members.has(&name) {
                    return Err(invalid(
                        &target,
                        "a run's output is one name in the view that no entry has",
                    ));
                }
                let metadata = std::fs::metadata(&source).map_err(at(&source))?;
                let check = Check {
                    target: target.below_root()?,
                    identity: (metadata.dev(), metadata.ino()),
                };
                Some(Output {
                    source: c(&source)?,
                    target: c_under(root, &target)?,
                    check,
                })
            }
            None => None,
        },
        shown,
        view_in_scratch: if dirs.iter().any(|dir| view.within(dir)) {
            Some(InScratch {
                ancestors: every_above(root, view)?,
                target: c_under(root, view)?,
            })
        } else {
            None
        },
        links: made_links,
        reach,
        hostname: spec.hostname.as_bytes().to_vec(),
        cwd: c(&spec.cwd)?,
        program: c(&spec.program)?,
        argv: Strings::new(argv),
        envp: Strings::new(envp),
        // made as libc's rlimit, since the slot's process sets it through `sys`, whose failure
        // report reads libc's errno. rustix's setrlimit makes the system call itself and returns
        // its errno, leaving libc's as it was (rustix 1.1.6, the linux_raw backend Linux builds
        // take), so a refusal would be reported with a stale one.
        descriptor_limit: shikumi_descriptors::given_back().map(|limit| {
            let (rlim_cur, rlim_max) = limit.raw();
            libc::rlimit { rlim_cur, rlim_max }
        }),
        file_limit: spec.file_bytes.map(|bytes| libc::rlimit {
            rlim_cur: bytes,
            rlim_max: bytes,
        }),
    };
    Ok(Planned {
        run,
        as_found,
        lasting,
        written: Written {
            files: next_files,
            links,
        },
    })
}

/// the directories a slot's process watches, by their targets' bytes, each with its path under the
/// root as that process is given it.
type Watched = HashMap<Box<[u8]>, Arc<CStr>>;

/// what the slot's process watches and looks up for the view's entries, a program being able to
/// remove or rename an entry's mountpoint from a mount namespace of its own, where it's no
/// mountpoint, taking the bind out of every namespace or moving it (Linux 7.3 fs/namei.c,
/// `vfs_rmdir` and `vfs_rename` refuse only a mountpoint of the caller's own namespace). the
/// directories watched are the view and those above it, in the root.
///
/// a directory counts as watched already only while the slot keeps an entry in the view, since
/// only then is its path sure to lead to the directory the process took up. when the view has no
/// kept entry any more, the process starts its watches over, so none outlives the entries.
///
/// `entries` is the view, with whether the slot keeps any of its entries. it's none where the
/// slot binds none. their checks are the slot's to give.
fn reach(
    root: &Path,
    entries: Option<(&[u8], bool)>,
    watched: &mut Watched,
) -> Result<Reach, SandboxError> {
    let Some((view, kept_among)) = entries else {
        let renew = !watched.is_empty();
        watched.clear();
        return Ok(Reach {
            renew,
            ..Reach::default()
        });
    };
    let dirs: Vec<&[u8]> = and_above(view).collect();
    let mut paths = Vec::with_capacity(dirs.len());
    let mut taken_up = Vec::new();
    for &dir in &dirs {
        match watched.get(dir).filter(|_| kept_among) {
            Some(path) => paths.push(path.clone()),
            None => taken_up.push(dir),
        }
    }
    let still = paths.len();
    let renew = still != watched.len();
    if renew {
        watched.retain(|dir, _| dirs.contains(&&**dir));
    }
    for dir in taken_up {
        let path = match watched.get(dir) {
            Some(path) => path.clone(),
            None => {
                let path: Arc<CStr> = Arc::from(c_under(root, Path::new(OsStr::from_bytes(dir)))?);
                watched.insert(dir.into(), path.clone());
                path
            }
        };
        paths.push(path);
    }
    let way = view
        .split(|&b| b == b'/')
        .filter(|part| !part.is_empty())
        .map(Box::from)
        .collect();
    Ok(Reach {
        dirs: paths,
        watched: still,
        renew,
        way,
        ..Reach::default()
    })
}

/// a directory's extended attributes, by name, with their values.
fn attributes(directory: &OwnedFd) -> io::Result<Vec<(CString, Vec<u8>)>> {
    let size = match rustix::fs::flistxattr_query(directory) {
        Ok(size) => size,
        Err(Errno::NOTSUP) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names = vec![0u8; size];
    let size = rustix::fs::flistxattr(directory, &mut names[..])?;
    names.truncate(size);
    let mut found = Vec::new();
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = CString::new(name).expect("a split on NUL leaves none");
        let mut value = vec![0u8; rustix::fs::fgetxattr_query(directory, &name)?];
        let size = rustix::fs::fgetxattr(directory, &name, &mut value[..])?;
        value.truncate(size);
        found.push((name, value));
    }
    Ok(found)
}

/// a directory's inode flags, or `None` where its filesystem has none.
fn flags(directory: impl AsFd) -> io::Result<Option<IFlags>> {
    match rustix::fs::ioctl_getflags(directory) {
        Ok(flags) => Ok(Some(flags)),
        Err(Errno::NOTTY | Errno::NOTSUP | Errno::INVAL) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// the view as a slot's process handed it over, a descriptor of a copy of the view's tmpfs
/// without the slot's binds, and what the view's directory was when the process mounted it.
#[derive(Debug)]
pub(crate) struct Opened {
    fd: Arc<OwnedFd>,
    recorded: Recorded,
    #[cfg(test)]
    witness: Option<tests::Witness>,
}

impl Opened {
    /// the view `handed` names, which `open_tree` gives as a descriptor that only names it.
    fn new(handed: OwnedFd) -> io::Result<Self> {
        let flags = rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&handed, ".", flags, rustix::fs::Mode::empty())?;
        let recorded = record(&fd)?;
        Ok(Self {
            fd: Arc::new(fd),
            recorded,
            #[cfg(test)]
            witness: None,
        })
    }

    /// the view, with `seen` told which thread this is and which drops it.
    #[cfg(test)]
    fn witnessed(mut self, seen: Option<Arc<tests::Seen>>) -> Self {
        self.witness = seen.map(tests::Witness::new);
        self
    }
}

fn record(directory: &OwnedFd) -> io::Result<Recorded> {
    let stat = rustix::fs::fstat(directory)?;
    let at = |tv_sec, tv_nsec| rustix::fs::Timespec { tv_sec, tv_nsec };
    Ok(Recorded {
        mode: stat.st_mode & 0o7777,
        times: Timestamps {
            last_access: at(stat.st_atime, stat.st_atime_nsec as _),
            last_modification: at(stat.st_mtime, stat.st_mtime_nsec as _),
        },
        attributes: attributes(directory)?,
        flags: flags(directory)?,
    })
}

/// empties the view but for the mountpoints of `entries` in it, and puts back what the view was
/// when its process mounted it. the mountpoints are empty in the copy the slot holds, which has
/// none of the binds the slot's process makes in the view, and the process takes down any it no
/// longer needs. a mountpoint is known by its name, and nothing is asked of it. why the view is
/// listed whole is in docs/architecture/sandbox.md, under Why slots. a program may have taken
/// every permission off the view, so it's emptied before anything else is read of it.
fn clear(opened: &Opened, entries: &Members) -> io::Result<()> {
    let (directory, recorded) = (&*opened.fd, &opened.recorded);
    shikumi_tree::empty(directory.as_fd(), &mut |relative| {
        // an entry's name has no `/`, so only a name directly in the view can be one.
        if entries.bound.contains_key(relative) {
            Keep::Whole
        } else {
            Keep::No
        }
    })?;
    if let Some(flags) = recorded.flags
        && self::flags(directory)? != Some(flags)
    {
        rustix::fs::ioctl_setflags(directory, flags)?;
    }
    for (name, _) in attributes(directory)? {
        if !recorded.attributes.iter().any(|(kept, _)| *kept == name) {
            rustix::fs::fremovexattr(directory, &name)?;
        }
    }
    for (name, value) in &recorded.attributes {
        rustix::fs::fsetxattr(directory, name, value, XattrFlags::empty())?;
    }
    rustix::fs::fchmod(directory, rustix::fs::Mode::from_raw_mode(recorded.mode))?;
    rustix::fs::futimens(directory, &recorded.times)?;
    Ok(())
}

/// makes the sorted copy of the directory `source` at `name` in the view, which the next run's
/// [`clear`] takes away, and gives what tells its directory from any other. it's made through the
/// view's own descriptor, so the slot's process, which can't allocate, does nothing for it. one
/// that can't be made leaves nothing at `name`.
fn sorted_copy(
    opened: &Opened,
    name: &OsStr,
    source: &Path,
    room: &mut Room,
) -> Result<(u64, u64), AsFound> {
    let view = &*opened.fd;
    rustix::fs::mkdirat(view, name, rustix::fs::Mode::from_raw_mode(0o755))
        .map_err(|_| AsFound::Refused)?;
    let into = Path::new(&format!("/proc/self/fd/{}", view.as_raw_fd())).join(name);
    let made = shikumi_witness::copy::fill(source, &into, room).and_then(|()| {
        let metadata = std::fs::symlink_metadata(&into).map_err(|_| AsFound::Refused)?;
        Ok((metadata.dev(), metadata.ino()))
    });
    if made.is_err() {
        shikumi_tree::remove_tree(&into).map_err(|_| AsFound::Refused)?;
    }
    made
}

/// the view's tmpfs options, its directory's mode and its two bounds.
fn view_options(view: &crate::View) -> CString {
    CString::new(format!(
        "mode=0755,size={},nr_inodes={}",
        view.size.get(),
        view.inodes()
    ))
    .expect("numbers hold no NUL")
}

/// which of the view's bounds is reached, if either is, or `None` where it can't be asked.
fn full(view: &Opened) -> Option<Full> {
    let room = rustix::fs::fstatvfs(&*view.fd).ok()?;
    if room.f_bavail == 0 {
        Some(Full::Bytes)
    } else if room.f_favail == 0 {
        Some(Full::Inodes)
    } else {
        None
    }
}

impl Slot {
    pub(crate) fn new(root: PathBuf, view: crate::View, network: Network) -> Self {
        Self {
            root,
            view,
            network,
            state: State::Fresh(Members::default()),
            leaks: Leaks::default(),
            ending: Arc::default(),
            #[cfg(test)]
            hold: None,
            #[cfg(test)]
            seen: None,
        }
    }

    /// a slot without the defences `leaks` names, for an escape test's control.
    #[cfg(test)]
    pub(crate) fn leaky(root: PathBuf, view: crate::View, leaks: Leaks) -> Self {
        let mut slot = Self::new(root, view, Network::Own);
        slot.leaks = leaks;
        slot
    }

    /// ends each slot's process, if it has one, and waits until every process the slots have had,
    /// and every process their runs started, are gone, a run's whose future was dropped included.
    /// every slot is ended before any is waited for, so the kernel takes their namespaces down
    /// side by side. it blocks for as long as the kernel takes to end them, so what the slots'
    /// drops leave, their views among it, is freed here too.
    pub(crate) fn end_all(slots: impl IntoIterator<Item = Self>) {
        crate::after_drop::here(|| {
            let mut slots: Vec<Self> = slots.into_iter().collect();
            for slot in &mut slots {
                slot.state = State::Ended;
            }
            for slot in &slots {
                slot.ending.join();
            }
        });
    }

    /// starts the slot's process, for a first run as `uid` and `gid`, with the entries it has,
    /// and takes the view the process mounts.
    async fn start(&self, uid: u32, gid: u32, members: Members) -> Result<Live, SandboxError> {
        let view = Target::new(self.view.target.clone())?;
        let failed = SandboxError::Run;
        let (report_read, report_write) = pipe().map_err(failed)?;
        let (commands, theirs) = socket_pair().map_err(failed)?;
        let null = Path::new("/dev/null");
        let stdin = OwnedFd::from(std::fs::File::open(null).map_err(at(null))?);
        let caller_uid = rustix::process::geteuid().as_raw();
        let caller_gid = rustix::process::getegid().as_raw();
        let (slot_uid, slot_gid) = self.leaks.slot_identity(uid, gid);
        let prepared = Prepared {
            report: report_write.as_raw_fd(),
            commands: theirs.as_raw_fd(),
            stdin: stdin.as_raw_fd(),
            stacks: Stacks::new(),
            root: c(&self.root)?,
            uid_map: id_map(slot_uid, caller_uid),
            gid_map: id_map(slot_gid, caller_gid),
            run_uid_map: id_map(uid, uid),
            run_gid_map: id_map(gid, gid),
            view_dirs: every_above(&self.root, &view)?,
            view: c_under(&self.root, &view)?,
            view_options: view_options(&self.view),
            network: self.network,
            leaks: self.leaks,
        };
        let descriptors = Descriptors {
            _report: report_write,
            _commands: theirs,
            _stdin: stdin,
        };
        let shared = Arc::new(Shared {
            prepared,
            run: Mutex::new(None),
        });
        let life = Arc::new(Life::default());
        #[cfg(test)]
        let hold = self.hold.clone();
        let thread = {
            let (shared, life) = (shared.clone(), life.clone());
            // the thread is held for the slot's whole life, as [`spawn_and_wait`] says. dropping
            // the slot ends its process, and the thread then reaps it, drops what was prepared and
            // its ends of the pipes, and comes back to be joined. it's a thread of its own, not
            // the runtime's blocking pool, whose shutdown waits for its threads. a slot dropped
            // after its runtime would wait for a runtime waiting for it.
            shikumi_parallel::thread::dedicated("slot", move || {
                // a failure here has reported itself to the slot, or ended its process,
                // which closes the pipes the slot reads.
                let _ = spawn_and_wait(&shared.prepared, &life);
                #[cfg(test)]
                if let Some(hold) = hold {
                    hold.wait();
                }
                drop(descriptors);
                drop(shared);
            })
            .map_err(SandboxError::Run)?
        };
        let mut process = Process {
            life,
            shared,
            commands,
            reports: tokio::net::unix::pipe::Receiver::from_owned_fd(report_read)
                .map_err(failed)?,
            thread: Some(thread),
            ending: self.ending.clone(),
        };
        // the process sends its view before it takes its first command. one that ended first
        // failed a step of its setup, which its report says. the view is opened in the job that
        // receives it, and the descriptor it came in is closed there, off the runtime's thread.
        let commands = process.commands.try_clone().map_err(SandboxError::Run)?;
        let in_view = at(&view);
        #[cfg(test)]
        let seen = self.seen.clone();
        let handed = shikumi_parallel::start_blocking(move || {
            let Some(fd) = super::receive_view(&commands).map_err(SandboxError::Run)? else {
                return Ok(None);
            };
            let opened = Opened::new(fd).map_err(in_view)?;
            #[cfg(test)]
            let opened = opened.witnessed(seen);
            Ok(Some(Arc::new(opened)))
        })
        .await
        .map_err(|e| SandboxError::Run(io::Error::other(e)))??;
        let Some(opened) = handed else {
            return Err(process
                .why_ended(io::Error::other(
                    "the slot's process ended before it handed its view over",
                ))
                .await);
        };
        Ok(Live {
            process,
            uid,
            gid,
            lasting: Lasting::default(),
            written: Written::default(),
            watched: Watched::default(),
            view: Some(opened),
            members,
            runs: 0,
        })
    }

    /// the slot's process, started for `uid` and `gid` if it has none.
    async fn live(&mut self, uid: u32, gid: u32) -> Result<Box<Live>, SandboxError> {
        let live = match std::mem::replace(&mut self.state, State::Ended) {
            State::Ended => {
                return Err(SandboxError::Run(io::Error::other(
                    "the build slot's sandbox ended with an earlier run's failure",
                )));
            }
            State::Fresh(members) => Box::new(self.start(uid, gid, members).await?),
            State::Idle(live) => live,
        };
        if (live.uid, live.gid) != (uid, gid) {
            self.state = State::Idle(live);
            return Err(SandboxError::Run(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a build slot runs every program as the user and group its first one ran as",
            )));
        }
        Ok(live)
    }

    /// the slot's view as Shikumi reaches it, starting the slot's process if it has none. it's a
    /// descriptor no host path names, good until the slot starts again.
    #[cfg(test)]
    pub(crate) async fn view(&mut self, uid: u32, gid: u32) -> Result<Arc<OwnedFd>, SandboxError> {
        let live = self.live(uid, gid).await?;
        let fd = live.opened().fd.clone();
        self.state = State::Idle(live);
        Ok(fd)
    }

    /// runs `spec` and waits for it, telling `watch`, if any, when the program writes its line.
    /// dropping the future ends the slot and kills the run's whole process tree.
    pub(crate) async fn run(
        &mut self,
        spec: Spec,
        mode: Mode,
        watch: Option<Watch>,
    ) -> Result<Ran, SandboxError> {
        let prepare_ns = now_ns();
        let mut live = self.live(spec.uid, spec.gid).await?;
        let live_ns = now_ns();
        let asked = Asked {
            root: self.root.clone(),
            view: Target::new(self.view.target.clone())?,
            leaks: self.leaks,
            spec,
            mode,
            watch,
            prepare_ns,
            live_ns,
        };
        let Done { ran, next } = live.run(asked).await?;
        match next {
            Next::Idle => self.state = State::Idle(live),
            // the slot's binds aren't what it holds them to be, so it starts again, and the next
            // run has a new view. the process ends as `live` is dropped, its view with it.
            Next::Fresh => {
                self.state = State::Fresh(std::mem::take(&mut live.members));
            }
            Next::Ended => {}
        }
        ran
    }
}

/// a run as a slot was asked for it.
struct Asked {
    root: PathBuf,
    view: Target,
    leaks: Leaks,
    spec: Spec,
    mode: Mode,
    watch: Option<Watch>,
    prepare_ns: u64,
    live_ns: u64,
}

/// a run that reached its end, how it went, and what the slot is after it.
struct Done {
    ran: Result<Ran, SandboxError>,
    next: Next,
}

/// what a slot is after a run that reached its end.
enum Next {
    /// as the run left it, to run again.
    Idle,
    /// to start again, since a bind a program could reach changed, or the output's moved.
    Fresh,
    /// ended, since a step failed and its state is unknown.
    Ended,
}

impl Live {
    fn opened(&self) -> &Arc<Opened> {
        self.view
            .as_ref()
            .expect("only a live slot's drop takes its view")
    }

    /// one run. an error means the slot's state is unknown, and the slot ends.
    async fn run(&mut self, asked: Asked) -> Result<Done, SandboxError> {
        let Asked {
            root,
            view,
            leaks,
            spec,
            mode,
            watch,
            prepare_ns,
            live_ns,
        } = asked;
        let joined = |e: tokio::task::JoinError| SandboxError::Run(io::Error::other(e));
        // what the previous run left goes before this one is worked out, on the blocking pool.
        let first = self.runs == 0;
        let lasting = std::mem::take(&mut self.lasting);
        let written = std::mem::take(&mut self.written);
        let opened = self.opened().clone();
        let mut watched = std::mem::take(&mut self.watched);
        let mut members = std::mem::take(&mut self.members);
        // the last run ended cleanly, so the slot's process reads it no more, and the entries'
        // checks it shared change in place rather than as a copy.
        *self
            .process
            .shared
            .run
            .lock()
            .expect("no panic holds the slot's run") = None;
        let (planned, carried) = shikumi_parallel::start_blocking(move || {
            let previous = Previous {
                lasting: &lasting,
                written: &written,
                view: (!leaks.kept_view).then_some(&*opened),
                first,
            };
            let carried = Carried {
                members: &mut members,
                watched: &mut watched,
            };
            let planned = plan(&root, &view, spec, mode, leaks, previous, carried);
            (planned, (members, watched))
        })
        .await
        .map_err(joined)?;
        (self.members, self.watched) = carried;
        let Planned {
            run,
            as_found,
            lasting,
            written,
        } = planned?;
        let planned_ns = now_ns();
        let (log_read, log_write) = pipe().map_err(SandboxError::Run)?;
        let run = Arc::new(run);
        *self
            .process
            .shared
            .run
            .lock()
            .expect("no panic holds the slot's run") = Some(run.clone());
        let spawn_ns = now_ns();
        if let Err(error) = send(
            &self.process.commands,
            Arc::as_ptr(&run) as usize,
            &log_write,
        ) {
            return Err(self.process.why_ended(error).await);
        }
        drop(log_write);
        let reports = &mut self.process.reports;
        let reported = async {
            let mut reported = Reported::default();
            while let Some(message) = next_message(reports).await? {
                if reported.take(message) {
                    break;
                }
            }
            Ok::<_, io::Error>(reported)
        };
        let (log, reported) = tokio::join!(tail(log_read, watch), reported);
        let exit_ns = now_ns();
        let reported = reported.map_err(SandboxError::Run)?;
        // an output the program moved is still bound somewhere in the view, under a name the slot
        // never made. ending the slot's namespaces is the one way to take it down that doesn't
        // rest on that name.
        let next = if !reported.clean() {
            Next::Ended
        } else if reported.changed || reported.output_moved {
            Next::Fresh
        } else {
            Next::Idle
        };
        let full = full(self.opened());
        if !matches!(next, Next::Ended) {
            self.runs += 1;
            self.lasting = lasting;
            self.written = written;
        }
        let program = Path::new(OsStr::from_bytes(run.program.as_bytes()));
        let ran = reported.outcome(mode, program).and_then(|(exit, setup)| {
            let (setup_start_ns, setup_end_ns) = setup;
            Ok(Ran {
                exit,
                times: Times {
                    prepare_ns,
                    live_ns,
                    planned_ns,
                    spawn_ns,
                    setup_start_ns,
                    setup_steps: std::array::from_fn(|step| {
                        run.stamps[step].load(std::sync::atomic::Ordering::Relaxed)
                    }),
                    unmounts: crate::Unmounted {
                        entries: u64::try_from(run.unmounts.len()).unwrap_or(u64::MAX),
                        cpu_ns: run
                            .unmounts_cpu_ns
                            .load(std::sync::atomic::Ordering::Relaxed),
                    },
                    setup_end_ns,
                    exit_ns,
                },
                log: log.map_err(SandboxError::Run)?,
                unwatched: reported.unwatched,
                full,
                as_found,
            })
        });
        Ok(Done { ran, next })
    }
}

impl Process {
    /// why the slot's process ended, which `error`, from talking to it, showed. a process whose
    /// setup failed reports the step that stopped it, and one that reported none ended as
    /// `error` says.
    async fn why_ended(&mut self, error: io::Error) -> SandboxError {
        let mut why = SandboxError::Run(error);
        while let Ok(Some(message)) = next_message(&mut self.reports).await {
            if let Message::Failed(step, errno) = message {
                why = SandboxError::Setup(diagnosed(step, errno));
            }
        }
        why
    }
}

/// what a run's processes reported, read once.
#[derive(Debug, Default)]
struct Reported {
    failed: Option<(Setup, i32)>,
    exec_failed: Option<i32>,
    ready: Option<(u64, u64)>,
    exited: Option<libc::c_int>,
    changed: bool,
    output_moved: bool,
    unwatched: Option<WatchLimit>,
}

impl Reported {
    /// takes one message, and says whether it's the run's last.
    fn take(&mut self, message: Message) -> bool {
        match message {
            Message::Failed(step, errno) => {
                self.failed.get_or_insert((step, errno));
                true
            }
            Message::ExecFailed(errno) => {
                self.exec_failed.get_or_insert(errno);
                false
            }
            Message::Ready(start, end) => {
                self.ready = Some((start, end));
                false
            }
            Message::Exited(status) => {
                self.exited = Some(status);
                true
            }
            Message::Changed => {
                self.changed = true;
                false
            }
            Message::OutputMoved => {
                self.output_moved = true;
                false
            }
            Message::Unwatched(limit) => {
                self.unwatched = Some(limit);
                false
            }
        }
    }

    /// whether the slot is as the run left it, its first process ended and no step failed. a
    /// program that failed, or couldn't be executed, leaves the slot to run again.
    fn clean(&self) -> bool {
        self.exited.is_some() && self.failed.is_none()
    }

    /// how the run ended, the program's exit and when its setup started and ended, or why it
    /// couldn't start.
    fn outcome(&self, mode: Mode, program: &Path) -> Result<(Exit, (u64, u64)), SandboxError> {
        if let Some((step, errno)) = self.failed {
            return Err(SandboxError::Setup(diagnosed(step, errno)));
        }
        if let Some(errno) = self.exec_failed {
            let error = io::Error::from_raw_os_error(errno);
            return Err(SandboxError::Run(io::Error::new(
                error.kind(),
                format!("executing {}: {error}", program.display()),
            )));
        }
        if self.output_moved {
            return Err(SandboxError::Run(io::Error::other(
                "the program removed or moved its output directory, which the slot binds from \
                 its run directory, so what it wrote isn't there",
            )));
        }
        let Some(times) = self.ready else {
            return Err(SandboxError::Run(io::Error::other(
                "the slot's process ended before the run's setup finished",
            )));
        };
        let exit = match (mode, self.exited) {
            (Mode::Probe, _) => Exit::Code(0),
            (Mode::Run, Some(raw)) if libc::WIFEXITED(raw) => Exit::Code(libc::WEXITSTATUS(raw)),
            (Mode::Run, Some(raw)) if libc::WIFSIGNALED(raw) => Exit::Signal(libc::WTERMSIG(raw)),
            (Mode::Run, other) => {
                return Err(SandboxError::Run(io::Error::other(format!(
                    "the slot's process ended without saying how the program did ({other:?})"
                ))));
            }
        };
        Ok((exit, times))
    }
}

/// sets up a slot as a run does, its view included, with one read-only bind and one writable
/// device, and stops before any program. the read-only bind is the root's own parent, which exists
/// wherever the root does.
pub(crate) async fn probe(root: &Path) -> Result<(), Cause> {
    let spec = Spec {
        program: PathBuf::from("/"),
        arg0: OsString::from("probe"),
        args: Vec::new(),
        env: Vec::new(),
        binds: vec![
            Bind {
                source: root.parent().unwrap_or(Path::new("/")).to_owned(),
                target: PathBuf::from("/probe"),
                writable: false,
            },
            Bind {
                source: PathBuf::from("/dev/null"),
                target: PathBuf::from("/dev/null"),
                writable: true,
            },
        ],
        entries: None,
        output: None,
        sorted: Vec::new(),
        files: vec![(PathBuf::from("/etc/probe"), b"probe\n".to_vec())],
        dirs: vec![PathBuf::from("/build")],
        cwd: PathBuf::from("/build"),
        hostname: "localhost".to_owned(),
        uid: 1000,
        gid: 100,
        file_bytes: None,
    };
    // the view is mounted as every slot's is. its size doesn't change whether it mounts.
    let view = crate::View {
        target: PathBuf::from("/probe-view"),
        size: std::num::NonZeroU64::new(1 << 20).expect("a mebibyte isn't zero"),
    };
    let mut slot = Slot::new(root.to_owned(), view, Network::Own);
    match slot.run(spec, Mode::Probe, None).await {
        Ok(_) => Ok(()),
        Err(SandboxError::Setup(cause)) => Err(cause),
        Err(other) => Err(Cause::Failed(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;
    use std::time::Duration;

    fn kept(previous: &[Applied], next: &[Applied]) -> Vec<bool> {
        let previous = Lasting::new(previous.to_vec());
        let held: Vec<Option<usize>> = next
            .iter()
            .map(|bind| previous.list.iter().position(|had| had == bind))
            .collect();
        let kept = kept_by(&previous, &Lasting::new(next.to_vec()), &held);
        // a bind of the last run stays exactly when the run has it again and keeps it.
        let stays: Vec<bool> = previous
            .list
            .iter()
            .map(|bind| {
                next.iter()
                    .zip(&kept.next)
                    .any(|(again, &kept)| kept && again == bind)
            })
            .collect();
        assert_eq!(kept.previous, stays, "{previous:?} -> {next:?}");
        kept.next
    }

    fn inverted(binds: &[Applied]) -> bool {
        Lasting::new(binds.to_vec()).inverted
    }

    fn applied(target: &str, source: &str, writable: bool) -> Applied {
        let target = Target::new(PathBuf::from(target)).unwrap();
        Applied {
            target,
            source: PathBuf::from(source),
            writable,
            directory: true,
        }
    }

    // the lookups walk a target's directories by its bytes, so the walk has to give what
    // `Path::ancestors` gives for a target in its one spelling, the root included once.
    #[test]
    fn a_target_s_directories_are_its_ancestors() {
        for target in ["/", "/a", "/nix/store/abc-name", "/a/b/c/d"] {
            let walked: Vec<&[u8]> = and_above(target.as_bytes()).collect();
            let ancestors: Vec<&[u8]> = Path::new(target)
                .ancestors()
                .map(|path| path.as_os_str().as_bytes())
                .collect();
            assert_eq!(walked, ancestors, "{target}");
        }
    }

    // clearing the view keeps its entries' mountpoints, a directory's and a file's, and only
    // those. whatever else a run left goes, a directory whose name an entry's only starts with
    // and what's inside a mountpoint on the host's side among it, and the view's own mode comes
    // back as it was.
    #[test]
    fn clearing_keeps_only_the_entries_mountpoints() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        for made in ["x", "xx", "w/v"] {
            std::fs::create_dir_all(view.join(made)).unwrap();
        }
        for file in ["f", "left", "w/left"] {
            std::fs::write(view.join(file), b"left").unwrap();
        }
        let opened = Opened::new(OwnedFd::from(std::fs::File::open(&view).unwrap())).unwrap();
        std::fs::set_permissions(&view, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut members = Members::default();
        for (name, directory) in [("x", true), ("f", false)] {
            let member = Member {
                source: PathBuf::from("/s"),
                directory,
            };
            members.bound.insert(name.as_bytes().into(), member);
        }
        clear(&opened, &members).unwrap();
        let mut left: Vec<String> = walk(&view);
        left.sort();
        assert_eq!(left, ["f", "x"]);
        let mode = std::fs::metadata(&view).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, opened.recorded.mode & 0o777);
    }

    fn walk(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if entry.file_type().unwrap().is_dir() {
                found.extend(
                    walk(&entry.path())
                        .into_iter()
                        .map(|below| format!("{name}/{below}")),
                );
            }
            found.push(name);
        }
        found
    }

    // a target spelled with a doubled or trailing slash, or through `.`, is the same path, and has
    // to be the same key, or a bind spelled two ways would be made again every run.
    #[test]
    fn a_target_has_one_spelling() {
        for spelling in [
            "/nix//store/a",
            "/nix/store/a/",
            "/nix/store//a//",
            "/nix/./store/a",
            "/nix/store/a/.",
        ] {
            let target = Target::new(PathBuf::from(spelling)).unwrap();
            assert_eq!(target.key(), b"/nix/store/a", "{spelling}");
        }
        for root in ["/", "//", "/."] {
            assert_eq!(
                Target::new(PathBuf::from(root)).unwrap().key(),
                b"/",
                "{root}"
            );
        }
    }

    fn bind(target: &str, source: &str) -> Applied {
        applied(target, source, false)
    }

    // a run whose inputs differ from the last run's in one path changes only that path. the store
    // and every other input stay bound.
    #[test]
    fn a_changed_input_is_the_only_change() {
        let store = Applied {
            writable: true,
            ..bind("/nix/store", "/view")
        };
        let previous = [
            store.clone(),
            bind("/nix/store/a", "/s/a"),
            bind("/nix/store/b", "/s/b"),
        ];
        let next = [
            store,
            bind("/nix/store/a", "/s/a"),
            bind("/nix/store/c", "/s/c"),
        ];
        assert_eq!(kept(&previous, &next), [true, true, false]);
    }

    // the diff's definition, comparing every bind with every other. it's what [`inverted`] and
    // [`kept`] have to agree with while looking only at each bind's ancestors.
    fn inverted_by_definition(binds: &[Applied]) -> bool {
        binds.iter().enumerate().any(|(i, earlier)| {
            binds[i + 1..]
                .iter()
                .any(|later| earlier.target.starts_with(&later.target))
        })
    }

    fn kept_by_definition(previous: &[Applied], next: &[Applied]) -> Vec<bool> {
        if inverted_by_definition(previous) || inverted_by_definition(next) {
            return vec![false; next.len()];
        }
        let mut kept = vec![false; next.len()];
        for (i, bind) in next.iter().enumerate() {
            let encloses = |other: &Applied| {
                other.target != bind.target && bind.target.starts_with(&other.target)
            };
            kept[i] = previous.contains(bind)
                && next[..i]
                    .iter()
                    .zip(&kept)
                    .all(|(other, &kept)| kept || !encloses(other))
                && previous
                    .iter()
                    .filter(|other| encloses(other))
                    .all(|other| {
                        next.iter()
                            .zip(&kept)
                            .any(|(again, &kept)| kept && again == other)
                    });
        }
        kept
    }

    // lists drawn from a few nested targets and two sources each, so stacked, nested, inverted,
    // kept and changed binds all come up many times over.
    #[test]
    fn the_diff_agrees_with_its_definition() {
        const TARGETS: [&str; 7] = ["/a", "/a/b", "/a/b/c", "/a/bc", "/d", "/d/e", "/a/b/c/f"];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next_random = move |below: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % below
        };
        let mut list = |length: u64| -> Vec<Applied> {
            (0..length)
                .map(|_| {
                    let target = TARGETS[next_random(7) as usize];
                    let source = if next_random(2) == 0 { "/one" } else { "/two" };
                    applied(target, source, next_random(4) == 0)
                })
                .collect()
        };
        let (mut inverted_lists, mut some_kept) = (0, 0);
        for round in 0..20_000 {
            let previous = list(round % 6);
            let mut next = list(round % 5);
            // most runs share binds with the last, as a slot's do.
            next.extend(previous.iter().take(round as usize % 4).cloned());
            assert_eq!(inverted(&next), inverted_by_definition(&next), "{next:?}");
            let kept = kept(&previous, &next);
            assert_eq!(
                kept,
                kept_by_definition(&previous, &next),
                "{previous:?} -> {next:?}"
            );
            inverted_lists += usize::from(inverted(&next));
            some_kept += usize::from(kept.contains(&true));
        }
        assert!(
            inverted_lists > 1000 && some_kept > 1000,
            "{inverted_lists} {some_kept}"
        );
    }

    /// what [`reach`] gives for a view at `/nix/store`, with whether the slot keeps an entry
    /// there. it gives the directories watched already and the ones taken up, and whether the
    /// watches start over.
    fn reached(kept: Option<bool>, watched: &mut Watched) -> (Vec<String>, Vec<String>, bool) {
        let entries = kept.map(|kept| (&b"/nix/store"[..], kept));
        let reach = reach(Path::new("/root"), entries, watched).unwrap();
        let text = |path: &Arc<CStr>| path.to_string_lossy().into_owned();
        (
            reach.dirs[..reach.watched].iter().map(text).collect(),
            reach.dirs[reach.watched..].iter().map(text).collect(),
            reach.renew,
        )
    }

    // the view and every directory above it are watched while the slot binds entries there, kept
    // watched while it keeps one, taken up again once it kept none, and let go of once it binds
    // none.
    #[test]
    fn the_view_s_entries_are_watched_by_their_directories() {
        let mut watched = Watched::default();
        let (already, taken_up, renew) = reached(Some(false), &mut watched);
        assert!(already.is_empty() && !renew);
        assert_eq!(taken_up, ["/root/nix/store", "/root/nix", "/root/"]);
        let (already, taken_up, renew) = reached(Some(true), &mut watched);
        assert_eq!((already.len(), taken_up.len(), renew), (3, 0, false));
        let (already, taken_up, renew) = reached(Some(false), &mut watched);
        assert_eq!((already.len(), taken_up.len(), renew), (0, 3, true));
        let (already, taken_up, renew) = reached(None, &mut watched);
        assert!(already.is_empty() && taken_up.is_empty() && renew && watched.is_empty());
    }

    // a bind under one whose source changed goes with it, since the old mount took it along.
    #[test]
    fn a_bind_under_a_changed_one_is_made_again() {
        let previous = [bind("/a", "/one"), bind("/a/b", "/s/b")];
        let next = [bind("/a", "/two"), bind("/a/b", "/s/b")];
        assert_eq!(kept(&previous, &next), [false, false]);
    }

    /// a slot like the engine's, its view at the store's directory, and the host directory its
    /// inputs are in.
    struct World {
        _directory: tempfile::TempDir,
        root: PathBuf,
        store: PathBuf,
        /// what every process its runs start carries, unique to the world, so tests side by side
        /// in one process never count each other's.
        marker: String,
    }

    static WORLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    impl World {
        fn new() -> Self {
            Self::in_dir(&std::env::temp_dir())
        }

        /// a world in a temporary directory under `parent`.
        fn in_dir(parent: &Path) -> Self {
            let directory = tempfile::tempdir_in(parent).unwrap();
            let root = directory.path().join("root");
            let store = directory.path().join("inputs");
            for dir in [&root, &store] {
                std::fs::create_dir(dir).unwrap();
            }
            let number = WORLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Self {
                _directory: directory,
                root,
                store,
                marker: format!("shikumi-slot-{}-{number}", std::process::id()),
            }
        }

        fn slot(&self, leaks: Leaks) -> Slot {
            self.slot_at("/nix/store", leaks)
        }

        /// a slot whose view is at `target`.
        fn slot_at(&self, target: &str, leaks: Leaks) -> Slot {
            let view = crate::View {
                target: PathBuf::from(target),
                size: std::num::NonZeroU64::new(64 << 20).unwrap(),
            };
            Slot::leaky(self.root.clone(), view, leaks)
        }

        /// an input's directory on the host, holding a file `f` that says its name.
        fn source(&self, name: &str) -> PathBuf {
            let source = self.store.join(name);
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("f"), name).unwrap();
            source
        }

        /// [`World::spec`] with `inputs` handed to the slot as its entries in the store view, as
        /// the engine hands a unit's closure.
        fn handed(&self, script: &str, handing: &mut Handing, inputs: &[&str]) -> Spec {
            let entries: Vec<_> = inputs
                .iter()
                .map(|name| (*name, self.source(name)))
                .collect();
            let mut spec = self.spec(script, Vec::new());
            spec.entries = Some(handing.entries(&entries));
            spec
        }

        /// busybox's shell running `script`, busybox bound at [`BUSYBOX`], out of the store view's
        /// way, with `inputs` bound too.
        fn spec(&self, script: &str, inputs: Vec<Bind>) -> Spec {
            let mut binds = vec![
                Bind {
                    source: shikumi_testing::busybox_package(),
                    target: PathBuf::from(BUSYBOX),
                    writable: false,
                },
                Bind {
                    source: PathBuf::from("/dev/null"),
                    target: PathBuf::from("/dev/null"),
                    writable: true,
                },
            ];
            binds.extend(inputs);
            Spec {
                program: PathBuf::from(bb()),
                arg0: OsString::from("busybox"),
                args: ["sh", "-c", script].iter().map(OsString::from).collect(),
                env: vec![
                    (OsString::from("PATH"), OsString::from("/path-not-set")),
                    (
                        OsString::from(shikumi_testing::MARKER),
                        OsString::from(&self.marker),
                    ),
                ],
                binds,
                entries: None,
                output: None,
                sorted: Vec::new(),
                files: vec![(PathBuf::from("/etc/passwd"), b"root:x:0:0::/:/\n".to_vec())],
                dirs: vec![PathBuf::from("/build")],
                cwd: PathBuf::from("/build"),
                hostname: "localhost".to_owned(),
                uid: 1000,
                gid: 100,
                file_bytes: None,
            }
        }
    }

    /// what a test's runs handed one slot as its entries, so the next run's are the difference.
    #[derive(Debug, Default)]
    struct Handing {
        had: BTreeMap<OsString, PathBuf>,
        runs: u64,
    }

    impl Handing {
        /// the entries that leave the slot with `inputs`, by name and source, once every run so
        /// far took its own.
        fn entries(&mut self, inputs: &[(&str, PathBuf)]) -> Entries {
            let next: BTreeMap<OsString, PathBuf> = inputs
                .iter()
                .map(|(name, source)| (OsString::from(name), source.clone()))
                .collect();
            let removed = self
                .had
                .iter()
                .filter(|(name, source)| next.get(*name) != Some(*source))
                .map(|(name, _)| name.clone())
                .collect();
            let added = next
                .iter()
                .filter(|(name, source)| self.had.get(*name) != Some(*source))
                .map(|(name, source)| Entry {
                    name: name.clone(),
                    source: source.clone(),
                })
                .collect();
            let entries = Entries {
                after: self.runs,
                removed,
                added,
            };
            self.had = next;
            self.runs += 1;
            entries
        }
    }

    /// where a test's slot binds busybox's package.
    const BUSYBOX: &str = "/busybox";

    /// busybox's path in a test's slot.
    fn bb() -> String {
        let below = shikumi_testing::busybox()
            .strip_prefix(shikumi_testing::busybox_package())
            .expect("busybox is in its package")
            .to_owned();
        Path::new(BUSYBOX)
            .join(below)
            .to_string_lossy()
            .into_owned()
    }

    /// two runs of busybox scripts in one slot, `leaks` left out of it, with what each printed.
    fn two_runs(leaks: Leaks, first: &str, second: &str) -> (String, String) {
        let world = World::new();
        let mut slot = world.slot(leaks);
        shikumi_testing::runtime().block_on(async {
            let mut printed = Vec::new();
            for script in [first, second] {
                let ran = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    slot.run(world.spec(script, Vec::new()), Mode::Run, None),
                )
                .await
                .expect("a run ended within a minute")
                .expect("the slot ran");
                printed.push(String::from_utf8_lossy(&ran.log).into_owned());
            }
            (printed.remove(0), printed.remove(0))
        })
    }

    /// whether the second of two runs saw `trace` from the first, in the slot and in its leaky
    /// control, which has to show it so the test can fail.
    fn caught(leaks: Leaks, first: &str, second: &str, trace: &str) {
        let (_, seen) = two_runs(Leaks::default(), first, second);
        assert!(
            !seen.contains(trace),
            "the second run in a slot saw what the first left: {seen}"
        );
        let (_, leaked) = two_runs(leaks, first, second);
        assert!(
            leaked.contains(trace),
            "the leaky control didn't leak, so the test can't fail: {leaked}"
        );
    }

    // a file a run leaves in its working directory doesn't reach the next run in its slot.
    #[test]
    fn a_file_left_in_build_doesnt_reach_the_next_run() {
        let bb = bb();
        caught(
            Leaks {
                shared_scratch: true,
                ..Leaks::default()
            },
            "echo trace-in-build > /build/left",
            &format!("{bb} cat /build/left"),
            "trace-in-build",
        );
    }

    // runs share their slot's network namespace, but a run has no capability over it, so a
    // loopback one run brings up isn't up for the next. the control runs as root in the slot's
    // user namespace, which owns the network namespace, so its change does reach the next run.
    // what a run could still leave there is a socket, which goes with its processes
    // (`a_process_a_run_starts_ends_with_it`).
    #[test]
    fn a_network_change_doesnt_reach_the_next_run() {
        let bb = bb();
        caught(
            Leaks {
                root_in_slot: true,
                ..Leaks::default()
            },
            &format!("{bb} ip link set lo up"),
            &format!("{bb} ip link show lo"),
            "LOOPBACK,UP",
        );
    }

    // a socket a run leaves in its slot's network namespace goes with the process holding it, so
    // the next run can bind the same port. the control keeps the run's processes past the run,
    // and its listener refuses the bind. a listener stands for every socket of the namespace's
    // here, an abstract unix one included. the test's busybox binds no unix socket, and both live
    // exactly as long as their process.
    #[test]
    fn a_socket_a_run_leaves_doesnt_reach_the_next_run() {
        let bb = bb();
        caught(
            Leaks {
                shared_pid: true,
                ..Leaks::default()
            },
            &format!("{bb} setsid {bb} nc -l -p 47123 > /dev/null 2>&1 & {bb} sleep 1"),
            &format!("{bb} timeout 1 {bb} nc -l -p 47123 2>&1; true"),
            "in use",
        );
    }

    /// whether any process this test can see holds the network namespace `namespace`, as a
    /// `/proc/<pid>/ns/net` link names one.
    fn held(namespace: &str) -> bool {
        std::fs::read_dir("/proc")
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                std::fs::read_link(entry.path().join("ns/net"))
                    .is_ok_and(|link| link.to_string_lossy() == namespace)
            })
    }

    // the network namespace a slot's runs share is its process's alone, one of its own, held while
    // the slot lives, and gone once it's ended, with nothing kept open on it. a run has no /proc,
    // so the namespace is read from the slot's process outside it.
    #[test]
    fn a_slot_s_network_namespace_goes_with_it() {
        let world = World::new();
        let namespace = shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            slot.run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            let pid = live(&slot)
                .process
                .life
                .state
                .load(std::sync::atomic::Ordering::SeqCst);
            assert!(pid > 0, "the slot's process isn't running after its run");
            let namespace = std::fs::read_link(format!("/proc/{pid}/ns/net"))
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let own = std::fs::read_link("/proc/self/ns/net").unwrap();
            assert_ne!(
                namespace,
                own.to_string_lossy(),
                "the slot's process is in the test's own network namespace"
            );
            assert!(
                held(&namespace),
                "the slot's network namespace isn't held while it lives"
            );
            drop(slot);
            namespace
        });
        let gone = shikumi_testing::within(Duration::from_secs(10), || !held(&namespace));
        assert!(
            gone,
            "an ended slot's network namespace {namespace} is still held"
        );
    }

    /// two runs in one slot, `leaks` left out of it, each handed `named`, an input at a name of
    /// the kind the engine names a library by, as an entry of the store view, with what each
    /// printed.
    fn two_named_runs(leaks: Leaks, named: &str, first: &str, second: &str) -> (String, String) {
        let world = World::new();
        let mut slot = world.slot(leaks);
        let mut handing = Handing::default();
        shikumi_testing::runtime().block_on(async {
            let mut printed = Vec::new();
            for script in [first, second] {
                let spec = world.handed(script, &mut handing, &[named]);
                let ran = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    slot.run(spec, Mode::Run, None),
                )
                .await
                .expect("a run ended within a minute")
                .expect("the slot ran");
                printed.push(String::from_utf8_lossy(&ran.log).into_owned());
            }
            (printed.remove(0), printed.remove(0))
        })
    }

    // what a run leaves in the store view beside a named input, posing as another named input,
    // is gone before the next run. the named inputs are entries of the store view, emptied of
    // what a run left whatever its name.
    #[test]
    fn what_a_run_leaves_beside_a_named_input_doesnt_reach_the_next_run() {
        let bb = bb();
        let (named, first, second) = (
            ".shikumi-lib",
            format!(
                "{bb} mkdir /nix/store/.shikumi-next; echo trace-named > /nix/store/.shikumi-next/f"
            ),
            format!("{bb} cat /nix/store/.shikumi-next/f; {bb} cat /nix/store/.shikumi-lib/f"),
        );
        let (_, seen) = two_named_runs(Leaks::default(), named, &first, &second);
        assert!(
            !seen.contains("trace-named"),
            "the second run in a slot saw what the first left beside its named input: {seen}"
        );
        assert!(
            seen.contains(".shikumi-lib"),
            "the second run couldn't read its named input: {seen}"
        );
        let leaks = Leaks {
            kept_view: true,
            ..Leaks::default()
        };
        let (_, leaked) = two_named_runs(leaks, named, &first, &second);
        assert!(
            leaked.contains("trace-named"),
            "the leaky control didn't leak, so the test can't fail: {leaked}"
        );
    }

    // a run can't write the slot's root, which the next run would see.
    #[test]
    fn a_write_to_the_root_doesnt_reach_the_next_run() {
        let bb = bb();
        caught(
            Leaks {
                writable_root: true,
                ..Leaks::default()
            },
            &format!("echo trace-in-root > /left; {bb} mkdir /made; true"),
            &format!("{bb} cat /left; {bb} ls /"),
            "trace-in-root",
        );
    }

    // what a run leaves in its store directory beside its output, entries and the directory's own
    // mode and times, is gone before the next run.
    #[test]
    fn what_a_run_leaves_in_its_store_doesnt_reach_the_next_run() {
        let bb = bb();
        caught(
            Leaks {
                kept_view: true,
                ..Leaks::default()
            },
            &format!(
                "echo x > /nix/store/trace-entry; {bb} mkdir /nix/store/trace-dir; \
                 {bb} chmod 0751 /nix/store; {bb} touch -d @7 /nix/store"
            ),
            &format!("{bb} ls /nix/store; {bb} stat -c 'mode-%a-time-%Y' /nix/store"),
            "trace-entry",
        );
        let bb = self::bb();
        let (_, seen) = two_runs(
            Leaks::default(),
            &format!("{bb} chmod 0751 /nix/store; {bb} touch -d @7 /nix/store"),
            &format!("{bb} stat -c 'mode-%a-time-%Y' /nix/store"),
        );
        assert!(
            !seen.contains("mode-751") && !seen.contains("time-7\n"),
            "the store directory's mode or times reached the next run: {seen}"
        );
    }

    // a program owns its store directory, as under a daemon, and may take every permission off
    // it. the next run in its slot, another unit's, runs as if it hadn't.
    #[test]
    fn a_store_directory_its_program_locked_doesnt_fail_the_next_run() {
        let bb = bb();
        let world = World::new();
        let mut slot = world.slot(Leaks::default());
        shikumi_testing::runtime().block_on(async {
            for script in [
                format!("echo x > /nix/store/left; {bb} chmod 0 /nix/store"),
                format!("{bb} ls -a /nix/store; {bb} stat -c 'mode-%a' /nix/store"),
            ] {
                let ran = slot
                    .run(world.spec(&script, Vec::new()), Mode::Run, None)
                    .await;
                let ran = ran.unwrap_or_else(|error| {
                    panic!("a run after one that locked its store directory failed: {error}")
                });
                assert!(ran.exit.success(), "{}", String::from_utf8_lossy(&ran.log));
                let log = String::from_utf8_lossy(&ran.log);
                assert!(!log.contains("left") && !log.contains("mode-0\n"), "{log}");
            }
        });
    }

    // a run's program can't change the slot's mount table, by itself or in a namespace of its own.
    #[test]
    fn the_mount_table_doesnt_reach_the_next_run() {
        let bb = bb();
        caught(
            Leaks {
                root_in_slot: true,
                ..Leaks::default()
            },
            &format!(
                "{bb} mount -t tmpfs none /etc && echo trace-mounted > /etc/left; \
                 {bb} unshare -Urm {bb} sh -c \
                 '{bb} mount -t tmpfs none /etc; echo nested > /etc/left'; true"
            ),
            &format!("{bb} cat /etc/left; {bb} cat /etc/passwd"),
            "trace-mounted",
        );
    }

    // a process a run starts, however it detaches, ends with the run.
    #[test]
    fn a_process_a_run_starts_ends_with_it() {
        let bb = bb();
        let world = World::new();
        let marker = world.marker.clone();
        // the process lets go of the run's output, so the run can end while it lives on.
        let script = format!("{bb} setsid {bb} sleep 1000 > /dev/null 2>&1 & echo started");
        for (leaks, outlives) in [
            (Leaks::default(), false),
            (
                Leaks {
                    shared_pid: true,
                    ..Leaks::default()
                },
                true,
            ),
        ] {
            let mut slot = world.slot(leaks);
            shikumi_testing::runtime().block_on(async {
                let ran = slot
                    .run(world.spec(&script, Vec::new()), Mode::Run, None)
                    .await
                    .unwrap();
                assert!(ran.exit.success());
            });
            let left = shikumi_testing::running(&marker);
            for pid in &left {
                // SAFETY: kill sends a signal. the pid is a process this test started.
                unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
            }
            assert_eq!(
                !left.is_empty(),
                outlives,
                "processes left after the run: {left:?}"
            );
            drop(slot);
        }
    }

    // a view holds at most its bound, and a program that writes more is refused there rather than
    // filling memory. the slot then says it's full, so the failure can name the bound. one that
    // fails for anything else leaves it with room.
    #[test]
    fn a_program_that_fills_its_view_is_refused_at_its_bound() {
        let bb = bb();
        let world = World::new();
        let view = crate::View {
            target: PathBuf::from("/nix/store"),
            size: std::num::NonZeroU64::new(1 << 20).unwrap(),
        };
        let mut slot = Slot::leaky(world.root.clone(), view, Leaks::default());
        shikumi_testing::runtime().block_on(async {
            for (script, full) in [
                (
                    format!("{bb} yes | {bb} head -c 4194304 > /nix/store/out"),
                    Some(Full::Bytes),
                ),
                (
                    format!("{bb} yes | {bb} head -c 4096 > /nix/store/out; exit 1"),
                    None,
                ),
            ] {
                let ran = slot
                    .run(world.spec(&script, Vec::new()), Mode::Run, None)
                    .await
                    .unwrap();
                assert!(!ran.exit.success(), "{}", String::from_utf8_lossy(&ran.log));
                assert_eq!(ran.full, full, "{}", String::from_utf8_lossy(&ran.log));
            }
        });
    }

    // a view holds at most its bound in files and directories as well as in bytes. a program that
    // made too many empty ones fills it as surely as one that wrote too much.
    #[test]
    fn a_program_that_fills_its_view_s_inodes_is_refused_at_its_bound() {
        let bb = bb();
        let world = World::new();
        let view = crate::View {
            target: PathBuf::from("/nix/store"),
            size: std::num::NonZeroU64::new(1 << 20).unwrap(),
        };
        let mut slot = Slot::leaky(world.root.clone(), view, Leaks::default());
        let script = format!(
            "{bb} mkdir /nix/store/d && cd /nix/store/d && {bb} seq 1 4096 | {bb} xargs {bb} touch"
        );
        shikumi_testing::runtime().block_on(async {
            let ran = slot
                .run(world.spec(&script, Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            let log = String::from_utf8_lossy(&ran.log);
            assert!(!ran.exit.success(), "{log}");
            assert_eq!(
                ran.full,
                Some(Full::Inodes),
                "a view out of inodes wasn't said to be full: {log}"
            );
        });
    }

    // a run that filled its view and also changed a bind sends its slot back to start again. that
    // the view was full is still known, so the failure can name the bound.
    #[test]
    fn a_run_that_filled_its_view_and_changed_a_bind_says_its_view_was_full() {
        let world = World::new();
        let view = crate::View {
            target: PathBuf::from("/store"),
            size: std::num::NonZeroU64::new(1 << 20).unwrap(),
        };
        let mut slot = Slot::leaky(world.root.clone(), view, Leaks::default());
        let mut handing = Handing::default();
        shikumi_testing::runtime().block_on(async {
            let spec = store_probe_spec(&world, "fill-plant-input", &mut handing, &["aaaa-a"]);
            let ran = slot.run(spec, Mode::Run, None).await.unwrap();
            let log = String::from_utf8_lossy(&ran.log);
            assert!(!ran.exit.success(), "{log}");
            assert!(
                matches!(slot.state, State::Fresh(_)),
                "the planted input didn't send the slot back to start, so the test can't fail"
            );
            assert_eq!(
                ran.full,
                Some(Full::Bytes),
                "a full view went unsaid once its slot started again: {log}"
            );
        });
    }

    // a view inside a scratch directory, as a store directory under `/build` is in a test run in a
    // Nix build, is shown in every run's fresh scratch with its entries and the run's output, and
    // what a run leaves there beside its output is gone by the next. taking the scratch down takes
    // the slot's bind of the output with it, so this fails if the output is checked or taken down
    // after the scratch rather than before.
    #[test]
    fn a_view_inside_a_scratch_directory_is_shown_in_every_run() {
        let bb = bb();
        let world = World::new();
        let mut slot = world.slot_at("/build/store", Leaks::default());
        let mut handing = Handing::default();
        let script = format!(
            "{bb} cat /build/store/aaaa-a/f; {bb} ls /build/store; echo x > /build/store/left; \
             echo written > /build/store/out/f"
        );
        shikumi_testing::runtime().block_on(async {
            for run in 0..2 {
                let output = world.store.join(format!("output-{run}"));
                std::fs::create_dir_all(&output).unwrap();
                let mut spec = world.handed(&script, &mut handing, &["aaaa-a"]);
                spec.output = Some(Entry {
                    name: OsString::from("out"),
                    source: output.clone(),
                });
                let ran = slot
                    .run(spec, Mode::Run, None)
                    .await
                    .unwrap_or_else(|error| panic!("run {run} failed: {error}"));
                let log = String::from_utf8_lossy(&ran.log).into_owned();
                assert!(ran.exit.success(), "run {run}: {log}");
                assert_eq!(log, "aaaa-aaaaa-a\nout\n", "run {run} saw the wrong view");
                let written = std::fs::read_to_string(output.join("f")).unwrap();
                assert_eq!(
                    written, "written\n",
                    "run {run}'s output isn't in its directory"
                );
            }
        });
    }

    // a directory asked for sorted lists in name order at its name in the view, whatever order its
    // own entries were made in, and its program can't write there, as it can't under a derivation.
    #[test]
    fn a_sorted_directory_is_a_copy_its_program_can_t_write() {
        let bb = bb();
        let world = World::new();
        let source = world.store.join("aaaa-s");
        std::fs::create_dir_all(&source).unwrap();
        for name in ["m", "a", "z", "b"] {
            std::fs::write(source.join(name), name).unwrap();
        }
        let mut slot = world.slot(Leaks::default());
        let script = format!(
            "cd /nix/store/aaaa-s; {bb} find . -type f; {bb} cat z; \
             (echo x > planted) 2> /dev/null || echo refused; \
             {bb} rm -f a 2> /dev/null || echo refused"
        );
        shikumi_testing::runtime().block_on(async {
            for run in 0..2 {
                let mut spec = world.spec(&script, Vec::new());
                spec.sorted = vec![Entry {
                    name: OsString::from("aaaa-s"),
                    source: source.clone(),
                }];
                let ran = slot.run(spec, Mode::Run, None).await.unwrap();
                let log = String::from_utf8_lossy(&ran.log).into_owned();
                assert_eq!(ran.as_found, [], "run {run}");
                assert!(ran.exit.success(), "run {run}: {log}");
                assert_eq!(log, "./a\n./b\n./m\n./z\nzrefused\nrefused\n", "run {run}");
            }
        });
        assert_eq!(std::fs::read_dir(&source).unwrap().count(), 4);
    }

    // a directory too large to copy is bound read-only as the host has it, for that run alone, and
    // the run says so. the slot isn't sent back to start for it.
    #[test]
    fn a_directory_no_copy_could_be_made_of_is_shown_as_found() {
        let bb = bb();
        let world = World::new();
        let source = world.store.join("aaaa-s");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("large"), vec![1; 2 << 20]).unwrap();
        let view = crate::View {
            target: PathBuf::from("/store"),
            size: std::num::NonZeroU64::new(1 << 20).unwrap(),
        };
        let mut slot = Slot::leaky(world.root.clone(), view, Leaks::default());
        shikumi_testing::runtime().block_on(async {
            let script = format!(
                "{bb} stat -c %s /store/aaaa-s/large; \
                 (echo x > /store/aaaa-s/planted) 2> /dev/null || echo refused"
            );
            let mut spec = world.spec(&script, Vec::new());
            spec.sorted = vec![Entry {
                name: OsString::from("aaaa-s"),
                source: source.clone(),
            }];
            let ran = slot.run(spec, Mode::Run, None).await.unwrap();
            assert_eq!(ran.as_found, [(OsString::from("aaaa-s"), AsFound::Space)]);
            assert_eq!(String::from_utf8_lossy(&ran.log), "2097152\nrefused\n");
            assert!(
                matches!(slot.state, State::Idle(_)),
                "the slot started again"
            );
            let spec = world.spec(&format!("{bb} ls /store"), Vec::new());
            let ran = slot.run(spec, Mode::Run, None).await.unwrap();
            assert_eq!(
                String::from_utf8_lossy(&ran.log),
                "",
                "it stayed for the next run"
            );
        });
    }

    // a directory of more files than a unit's copies may hold is shown as the host has it, though
    // the view has room for them, since a derivation's build would be shown it so too.
    #[test]
    fn a_directory_of_too_many_files_is_shown_as_found() {
        let world = World::new();
        let source = world.store.join("aaaa-s");
        std::fs::create_dir_all(&source).unwrap();
        for file in 0..=shikumi_witness::copy::COPY_ENTRIES {
            std::fs::write(source.join(file.to_string()), "").unwrap();
        }
        let mut slot = world.slot(Leaks::default());
        let mut spec = world.spec("true", Vec::new());
        spec.sorted = vec![Entry {
            name: OsString::from("aaaa-s"),
            source,
        }];
        let ran = shikumi_testing::runtime().block_on(slot.run(spec, Mode::Run, None));
        assert_eq!(
            ran.unwrap().as_found,
            [(OsString::from("aaaa-s"), AsFound::Space)]
        );
    }

    // an input the slot's previous run had and this one doesn't is gone, and the store lists
    // exactly this run's inputs.
    #[test]
    fn an_input_the_last_run_had_is_gone_from_the_next() {
        let world = World::new();
        let mut slot = world.slot(Leaks::default());
        let bb = bb();
        let script = format!(
            "{bb} ls /nix/store; \
             {bb} cat /nix/store/aaaa-a/f /nix/store/bbbb-b/f /nix/store/cccc-c/f"
        );
        let mut handing = Handing::default();
        shikumi_testing::runtime().block_on(async {
            let mut logs = Vec::new();
            for inputs in [["aaaa-a", "bbbb-b"], ["bbbb-b", "cccc-c"]] {
                let ran = slot
                    .run(
                        world.handed(&script, &mut handing, &inputs),
                        Mode::Run,
                        None,
                    )
                    .await
                    .unwrap();
                logs.push(String::from_utf8_lossy(&ran.log).into_owned());
            }
            let listed: Vec<&str> = logs[1]
                .lines()
                .take_while(|line| !line.contains("No such file"))
                .collect();
            assert_eq!(listed[..2], ["bbbb-b", "cccc-c"]);
            assert!(
                logs[1].contains("can't open '/nix/store/aaaa-a/f': No such file or directory"),
                "{}",
                logs[1]
            );
            assert!(logs[1].contains("bbbb-bcccc-c"), "{}", logs[1]);
        });
    }

    /// the slot's process and what it shares, while it runs.
    fn live(slot: &Slot) -> &Live {
        match &slot.state {
            State::Idle(live) => live,
            State::Fresh(..) | State::Ended => panic!("the slot isn't between runs"),
        }
    }

    /// the slot's process, while it runs.
    fn process(slot: &Slot) -> libc::pid_t {
        live(slot)
            .process
            .life
            .state
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn gone(pid: libc::pid_t) -> bool {
        !Path::new(&format!("/proc/{pid}")).exists()
    }

    /// waits, bounded, until `marker`'s processes and the slot's are all gone.
    fn all_gone(marker: &str, pid: libc::pid_t) {
        shikumi_testing::assert_all_gone(marker);
        let ended = shikumi_testing::within(Duration::from_secs(10), || gone(pid));
        assert!(ended, "the slot's process {pid} outlived the slot");
    }

    // a slot that ran cleanly ends, with its namespaces, when it's dropped.
    #[test]
    fn a_slot_ends_with_its_owner_after_a_clean_run() {
        let world = World::new();
        let pid = shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            let ran = slot
                .run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            assert!(ran.exit.success());
            process(&slot)
        });
        all_gone(&world.marker, pid);
    }

    // a slot that ends lets go of everything its process was given, its setup and its last run's
    // closure among them. an engine runs for weeks and ends a slot with every build.
    #[test]
    fn an_ended_slot_lets_go_of_what_its_process_was_given() {
        let world = World::new();
        let shared = shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            slot.run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            let shared = Arc::downgrade(&live(&slot).process.shared);
            drop(slot);
            shared
        });
        // the slot's thread lets go once it has reaped the slot's process.
        let released =
            shikumi_testing::within(Duration::from_secs(10), || shared.upgrade().is_none());
        assert!(released, "an ended slot kept its setup and its last run");
    }

    /// what [`limited_run`] does when the test below runs it in a process of its own.
    const LIMITED: &str = "SHIKUMI_SLOT_LIMITED";

    // a run that fails before its program starts, here because the run's own pipe can't be made,
    // ends its slot, so the slot's binds and the record of them never part. a later run in a slot
    // that kept going would see an input the failed run had been about to take away.
    #[test]
    fn a_run_that_fails_to_set_up_ends_its_slot() {
        let output = shikumi_testing::rerun("linux::slot::tests::limited_run")
            .env(LIMITED, "1")
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && printed.contains("the slot ended"),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// set in the process [`a_run_s_program_gets_back_the_limit_shikumi_was_started_with`] runs
    /// its run in.
    const GIVEN_BACK: &str = "SHIKUMI_SLOT_GIVEN_BACK";

    /// the soft limit on open descriptors that process starts with.
    const STARTED_AT: u64 = 1000;

    // a build raises its soft limit on open descriptors, and the program a run starts gets back
    // the one the build was started with, through the slot's process as through any other.
    #[test]
    fn a_run_s_program_gets_back_the_limit_shikumi_was_started_with() {
        shikumi_testing::passes_alone("linux::slot::tests::given_back_run", GIVEN_BACK);
    }

    /// one run, after this process lowers its soft limit to [`STARTED_AT`] and raises it as a build
    /// does. it changes this process's limit, so it runs only in a process of its own.
    #[test]
    #[ignore = "run by a_run_s_program_gets_back_the_limit_shikumi_was_started_with alone"]
    fn given_back_run() {
        if std::env::var_os(GIVEN_BACK).is_none() {
            return;
        }
        let hard = shikumi_descriptors::Limit::now().hard;
        assert!(
            hard.is_none_or(|hard| hard > STARTED_AT),
            "the hard limit {hard:?} leaves nothing to raise"
        );
        shikumi_testing::set_descriptor_limit(Some(STARTED_AT), hard);
        let raised = shikumi_descriptors::raise_limit();
        assert!(raised.refused.is_none(), "{raised:?}");
        assert_eq!(shikumi_descriptors::Limit::now().soft, hard);
        let (printed, _) = two_runs(Leaks::default(), "ulimit -S -n", "true");
        assert_eq!(
            printed.trim(),
            STARTED_AT.to_string(),
            "the run's program didn't get back the limit Shikumi started with"
        );
    }

    /// three runs in one slot, the second with no descriptor free for its pipe. it prints whether
    /// the third ran, and what it saw if it did. it changes this process's descriptor limit, so
    /// it runs only in a process of its own.
    #[test]
    #[ignore = "run by a_run_that_fails_to_set_up_ends_its_slot in a process of its own"]
    fn limited_run() {
        if std::env::var_os(LIMITED).is_none() {
            return;
        }
        let world = World::new();
        let mut slot = world.slot(Leaks::default());
        let mut handing = Handing::default();
        let bb = bb();
        let script = format!("{bb} cat /nix/store/aaaa-a/f");
        shikumi_testing::runtime().block_on(async {
            let first = slot
                .run(
                    world.handed(&script, &mut handing, &["aaaa-a"]),
                    Mode::Run,
                    None,
                )
                .await
                .unwrap();
            assert!(first.exit.success());
            // the next run's spec is made first, since making its input opens a file.
            let next = world.handed(&script, &mut handing, &["bbbb-b"]);
            let limit = shikumi_descriptors::Limit::now();
            // SAFETY: dup takes a descriptor this process holds open and returns a new one.
            let free = unsafe { libc::dup(0) };
            // SAFETY: free was just opened by dup, and is closed once.
            unsafe { libc::close(free) };
            let free = u64::try_from(free).expect("dup of standard input gave a descriptor");
            shikumi_testing::set_descriptor_limit(Some(free), limit.hard);
            let second = slot.run(next, Mode::Run, None).await;
            shikumi_testing::set_descriptor_limit(limit.soft, limit.hard);
            assert!(
                second.is_err(),
                "the run made its pipe with no descriptor free"
            );
            match slot
                .run(
                    world.handed(&script, &mut handing, &["bbbb-b"]),
                    Mode::Run,
                    None,
                )
                .await
            {
                Err(_) => println!("the slot ended"),
                Ok(third) => println!("the slot ran on: {}", String::from_utf8_lossy(&third.log)),
            }
        });
    }

    // a run's times start when it's asked for, before the slot works out its binds against the
    // last run's, so the trace's setup covers that work too, and they follow one another in order.
    #[test]
    fn a_run_is_timed_from_when_it_was_asked_for() {
        let world = World::new();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            for _ in 0..2 {
                let asked = now_ns();
                let ran = slot
                    .run(world.spec("true", Vec::new()), Mode::Run, None)
                    .await
                    .unwrap();
                let t = ran.times;
                assert!(asked <= t.prepare_ns, "{t:?}");
                assert!(t.prepare_ns <= t.spawn_ns, "{t:?}");
                assert!(t.spawn_ns <= t.setup_start_ns, "{t:?}");
                assert!(t.setup_start_ns <= t.setup_end_ns, "{t:?}");
                assert!(t.setup_end_ns <= t.exit_ns, "{t:?}");
            }
        });
    }

    // a run's unmounts say how many of the last run's entries it took down. that's none on the
    // slot's first run, the one entry the next run dropped, and every bound entry on a run handed
    // none.
    // the slot's process's CPU time across them is within the step's wall time.
    #[test]
    fn a_run_s_unmounts_count_what_it_took_down_and_their_cpu() {
        let world = World::new();
        let mut slot = world.slot(Leaks::default());
        let mut handing = Handing::default();
        shikumi_testing::runtime().block_on(async {
            let runs = [
                (Some(&["aaaa-a", "bbbb-b", "cccc-c"][..]), 0),
                (Some(&["bbbb-b", "cccc-c", "dddd-d"][..]), 1),
                (None, 3),
            ];
            for (inputs, entries) in runs {
                let spec = match inputs {
                    Some(inputs) => world.handed("true", &mut handing, inputs),
                    None => world.spec("true", Vec::new()),
                };
                let t = slot.run(spec, Mode::Run, None).await.unwrap().times;
                assert_eq!(t.unmounts.entries, entries, "{t:?}");
                let wall = t.setup_steps[0] - t.setup_start_ns;
                assert!(t.unmounts.cpu_ns <= wall, "{t:?}");
            }
        });
    }

    // a program that fails leaves the slot as it was, to run again. a run that can't be set up
    // ends the slot at once.
    #[test]
    fn a_failed_program_keeps_the_slot_and_a_failed_setup_ends_it() {
        let world = World::new();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            let ran = slot
                .run(world.spec("exit 3", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            assert_eq!(ran.exit, Exit::Code(3));
            let pid = process(&slot);
            let ran = slot
                .run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            assert!(ran.exit.success(), "a failed program ended its slot");
            let mut missing = world.spec("true", Vec::new());
            missing.binds.push(Bind {
                source: world.store.join("not-there"),
                target: PathBuf::from("/x-not-there"),
                writable: false,
            });
            assert!(slot.run(missing, Mode::Run, None).await.is_err());
            all_gone(&world.marker, pid);
            assert!(
                slot.run(world.spec("true", Vec::new()), Mode::Run, None)
                    .await
                    .is_err()
            );
        });
    }

    // a run whose future is dropped part way ends the slot and every process it started.
    #[test]
    fn a_cancelled_run_ends_its_slot_and_its_processes() {
        let world = World::new();
        let bb = bb();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            slot.run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            let pid = process(&slot);
            let script = format!("{bb} sleep 1000 & {bb} sleep 1000");
            let started = {
                let run = slot.run(world.spec(&script, Vec::new()), Mode::Run, None);
                tokio::pin!(run);
                tokio::time::timeout(
                    Duration::from_secs(30),
                    shikumi_testing::while_running(run, || {
                        shikumi_testing::running(&world.marker).len() >= 2
                    }),
                )
                .await
            };
            assert!(started.is_ok(), "the program never started");
            all_gone(&world.marker, pid);
            drop(slot);
        });
    }

    // a slot's process killed from outside ends the run it was making, and every process the run
    // started, since it's the init of their PID namespaces.
    #[test]
    fn a_killed_slot_ends_its_run_and_its_processes() {
        let world = World::new();
        let bb = bb();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            slot.run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            let pid = process(&slot);
            let script = format!("{bb} sleep 1000 & {bb} sleep 1000");
            let run = slot.run(world.spec(&script, Vec::new()), Mode::Run, None);
            let killer = async {
                while shikumi_testing::running(&world.marker).len() < 2 {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                // SAFETY: kill sends a signal to the slot's process, which this test owns.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            };
            let (ran, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(run, killer)
            })
            .await
            .expect("the run ended once its slot was killed");
            assert!(ran.is_err(), "a run whose slot was killed reported {ran:?}");
            all_gone(&world.marker, pid);
        });
    }

    /// what [`escape_probe`] does when the sandbox runs this test binary as its program.
    const PROBE: &str = "SHIKUMI_ESCAPE_PROBE";

    /// this test binary, run in a slot as the escape probe doing `action`, with the host's store
    /// bound read-only for its libraries, in a slot from [`probe_slot`], whose view is at
    /// `/out`. the binary's directory is bound too, unless the store holds it, as in a VM that
    /// copied the binary there. two binds at one target make the slot make its whole list again
    /// every run.
    fn probe_spec(action: &str) -> Spec {
        let exe = std::env::current_exe().unwrap();
        let directory = exe.parent().unwrap().to_owned();
        let store = Bind {
            source: PathBuf::from("/nix/store"),
            target: PathBuf::from("/nix/store"),
            writable: false,
        };
        let mut binds = vec![store];
        if !directory.starts_with("/nix/store") {
            binds.push(Bind {
                source: directory.clone(),
                target: directory,
                writable: false,
            });
        }
        binds.push(Bind {
            source: PathBuf::from("/dev/null"),
            target: PathBuf::from("/dev/null"),
            writable: true,
        });
        Spec {
            program: exe.clone(),
            arg0: OsString::from("probe"),
            args: shikumi_testing::only_ignored("linux::slot::tests::escape_probe")
                .iter()
                .map(OsString::from)
                .collect(),
            env: vec![(OsString::from(PROBE), OsString::from(action))],
            binds,
            entries: None,
            output: None,
            sorted: Vec::new(),
            files: Vec::new(),
            dirs: vec![PathBuf::from("/build")],
            cwd: PathBuf::from("/build"),
            hostname: "localhost".to_owned(),
            uid: 1000,
            gid: 100,
            file_bytes: None,
        }
    }

    /// a slot for [`probe_spec`]'s runs, `leaks` left out of it, its view at `/out`.
    fn probe_slot(world: &World, leaks: Leaks) -> Slot {
        world.slot_at("/out", leaks)
    }

    /// what [`killed_owner`] does when the test below runs it in a process of its own. it holds
    /// the directory it works in, and the marker its run carries, which the owner itself mustn't.
    const OWNER: &str = "SHIKUMI_SLOT_OWNER";
    const OWNER_MARKER: &str = "SHIKUMI_SLOT_OWNER_MARKER";
    /// set when the owner's slot leaves out its death signal, for the control.
    const OWNER_UNDYING: &str = "SHIKUMI_SLOT_OWNER_UNDYING";

    /// whether a run outlives the process holding its slot, killed outright, by a second. the
    /// slot leaves out its death signal if `undying`.
    fn outlives_its_owner(undying: bool) -> bool {
        let directory = tempfile::tempdir().unwrap();
        let marker = format!("shikumi-slot-owner-{}-{undying}", std::process::id());
        let mut command = shikumi_testing::rerun("linux::slot::tests::killed_owner");
        command
            .env(OWNER, directory.path())
            .env(OWNER_MARKER, &marker)
            .stdout(std::process::Stdio::piped());
        if undying {
            command.env(OWNER_UNDYING, "1");
        }
        let mut owner = command.spawn().unwrap();
        let mut lines =
            std::io::BufRead::lines(std::io::BufReader::new(owner.stdout.take().unwrap()));
        let running = lines.any(|line| line.is_ok_and(|line| line.contains("owner: running")));
        owner.kill().unwrap();
        owner.wait().unwrap();
        assert!(running, "the owner's run never started");
        shikumi_testing::outlived(&marker, Duration::from_secs(1))
    }

    // the process that holds a slot can be killed outright, as an engine is by SIGKILL or the
    // OOM killer, while a run's program is still working. the program ends with it rather than
    // running on to its own end.
    #[test]
    fn a_run_ends_with_the_process_that_holds_its_slot() {
        assert!(
            !outlives_its_owner(false),
            "a run outlived the process holding its slot"
        );
        assert!(
            outlives_its_owner(true),
            "the leaky control didn't leak, so the test can't fail"
        );
    }

    /// starts a run of a long sleep in a slot, says so once it's running, and waits to be killed.
    #[test]
    #[ignore = "a child process of a_run_ends_with_the_process_that_holds_its_slot"]
    fn killed_owner() {
        let (Some(directory), Ok(marker)) = (std::env::var_os(OWNER), std::env::var(OWNER_MARKER))
        else {
            return;
        };
        let world = World {
            marker,
            ..World::in_dir(Path::new(&directory))
        };
        let mut slot = world.slot(Leaks {
            undying_slot: std::env::var_os(OWNER_UNDYING).is_some(),
            ..Leaks::default()
        });
        let spec = world.spec(&format!("{} sleep 1000", bb()), Vec::new());
        shikumi_testing::runtime().block_on(async {
            let run = slot.run(spec, Mode::Run, None);
            tokio::pin!(run);
            shikumi_testing::while_running(run.as_mut(), || {
                !shikumi_testing::running(&world.marker).is_empty()
            })
            .await;
            println!("owner: running");
            std::io::Write::flush(&mut std::io::stdout()).unwrap();
            tokio::time::sleep(Duration::from_secs(1000)).await;
        });
    }

    /// where the probe finds itself to exec again, since a sandbox has no `/proc`.
    const EXE: &str = "SHIKUMI_ESCAPE_PROBE_EXE";

    /// whether the probe, which clears its death signal, outlives its slot, `leaks` left out of
    /// it, by a second once the slot is dropped.
    fn outlives_its_slot(leaks: Leaks) -> bool {
        let world = World::new();
        let mut spec = probe_spec("orphan");
        let exe = std::env::current_exe().unwrap();
        spec.env.push((OsString::from(EXE), exe.into_os_string()));
        spec.env.push((
            OsString::from(shikumi_testing::MARKER),
            OsString::from(&world.marker),
        ));
        shikumi_testing::runtime().block_on(async {
            let mut slot = probe_slot(&world, leaks);
            let view = slot.view(spec.uid, spec.gid).await.unwrap();
            let ready =
                || rustix::fs::statat(&*view, "ready", rustix::fs::AtFlags::empty()).is_ok();
            let run = slot.run(spec, Mode::Run, None);
            tokio::pin!(run);
            let started = tokio::time::timeout(
                Duration::from_secs(30),
                shikumi_testing::while_running(run, ready),
            )
            .await;
            assert!(started.is_ok(), "the probe never cleared its death signal");
        });
        shikumi_testing::outlived(&world.marker, Duration::from_secs(1))
    }

    // a program can clear any death signal it was started with, which is all that would tie it to
    // its slot otherwise. it ends with its slot anyway, since the slot's process is the init of
    // every process its runs start.
    #[test]
    fn a_program_that_clears_its_death_signal_ends_with_its_slot() {
        assert!(
            !outlives_its_slot(Leaks::default()),
            "a program outlived its dropped slot"
        );
        assert!(
            outlives_its_slot(Leaks {
                shared_slot_pid: true,
                ..Leaks::default()
            }),
            "the leaky control didn't leak, so the test can't fail"
        );
    }

    /// the probe that outlives its slot if it can. it execs itself so the thread it runs on, which
    /// has no death signal, is its process's own, then says it's ready and keeps writing its
    /// directory until it's killed.
    fn orphan() -> ! {
        shikumi_testing::exec_again(&std::env::var_os(EXE).expect("the probe is told where it is"));
        std::fs::write("/out/ready", "").unwrap();
        let mut written = 0u64;
        loop {
            let _ = std::fs::write(format!("/out/alive-{}", written % 64), "");
            written += 1;
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// two probe runs in one slot, `leaks` left out of it. the first leaves a trace, the second
    /// looks for it, and what the second printed comes back.
    fn probed(leaks: Leaks, leave: &str, find: &str) -> String {
        let world = World::new();
        shikumi_testing::runtime().block_on(async {
            let mut slot = probe_slot(&world, leaks);
            let mut printed = String::new();
            for action in [leave, find] {
                let ran = slot.run(probe_spec(action), Mode::Run, None).await.unwrap();
                printed = String::from_utf8_lossy(&ran.log).into_owned();
                assert!(ran.exit.success(), "the probe failed: {printed}");
            }
            printed
        })
    }

    fn probe_caught(leaks: Leaks, leave: &str, find: &str, trace: &str) {
        let seen = probed(Leaks::default(), leave, find);
        assert!(
            seen.contains("probed") && !seen.contains(trace),
            "the second run in a slot saw what the first left: {seen}"
        );
        let leaked = probed(leaks, leave, find);
        assert!(
            leaked.contains(trace),
            "the leaky control didn't leak, so the test can't fail: {leaked}"
        );
    }

    // a SysV IPC object a run leaves doesn't reach the next run in its slot.
    #[test]
    fn an_ipc_object_doesnt_reach_the_next_run() {
        probe_caught(
            Leaks {
                shared_ipc: true,
                ..Leaks::default()
            },
            "ipc-leave",
            "ipc-find",
            "found-ipc",
        );
    }

    // a key a run adds to its user or session keyring doesn't reach the next run in its slot.
    #[test]
    fn a_key_doesnt_reach_the_next_run() {
        probe_caught(
            Leaks {
                shared_keyrings: true,
                ..Leaks::default()
            },
            "key-leave",
            "key-find",
            "found-key",
        );
    }

    // an extended attribute or inode flag a run sets on the slot's view is put back before the
    // next run.
    #[test]
    fn the_view_s_attributes_dont_reach_the_next_run() {
        probe_caught(
            Leaks {
                kept_view: true,
                ..Leaks::default()
            },
            "meta-leave",
            "meta-find",
            "found-meta",
        );
    }

    /// the escape probe, which only does anything as a sandboxed program. it leaves a trace or
    /// looks for one, by the action in its environment.
    #[test]
    #[ignore = "run by the escape tests inside a slot"]
    fn escape_probe() {
        let Ok(action) = std::env::var(PROBE) else {
            return;
        };
        let key: libc::key_t = 0x5348_494b;
        let name = c"shikumi-trace";
        let kind = c"user";
        let attribute = c"user.shikumi-trace";
        let out = c"/out";
        match action.as_str() {
            "ipc-leave" => {
                // SAFETY: shmget and msgget take plain values, no memory.
                assert!(unsafe { libc::shmget(key, 4096, libc::IPC_CREAT | 0o600) } >= 0);
                // SAFETY: as above.
                assert!(unsafe { libc::msgget(key, libc::IPC_CREAT | 0o600) } >= 0);
            }
            "ipc-find" => {
                // SAFETY: shmget and msgget take plain values, no memory.
                let found = unsafe { libc::shmget(key, 0, 0) } >= 0
                    // SAFETY: as above.
                    || unsafe { libc::msgget(key, 0) } >= 0;
                if found {
                    println!("found-ipc");
                }
            }
            "key-leave" => {
                for ring in [KEY_SPEC_USER_KEYRING, KEY_SPEC_SESSION_KEYRING] {
                    // SAFETY: the type and description are NUL-terminated, and the payload is
                    // valid for the one byte given.
                    let added = unsafe {
                        libc::syscall(
                            libc::SYS_add_key,
                            kind.as_ptr(),
                            name.as_ptr(),
                            b"x".as_ptr(),
                            1usize,
                            ring,
                        )
                    };
                    assert!(added >= 0, "{}", io::Error::last_os_error());
                }
            }
            "key-find" => {
                for ring in [KEY_SPEC_USER_KEYRING, KEY_SPEC_SESSION_KEYRING] {
                    // SAFETY: the type and description are NUL-terminated.
                    let found = unsafe {
                        libc::syscall(
                            libc::SYS_keyctl,
                            KEYCTL_SEARCH,
                            ring,
                            kind.as_ptr(),
                            name.as_ptr(),
                            0,
                        )
                    };
                    if found >= 0 {
                        println!("found-key in {ring}");
                    }
                }
            }
            "meta-leave" => {
                // SAFETY: the path and name are NUL-terminated, and the value is valid for the one
                // byte given.
                let set = unsafe {
                    libc::setxattr(out.as_ptr(), attribute.as_ptr(), b"x".as_ptr().cast(), 1, 0)
                };
                // a filesystem without user attributes, as a build directory can be, leaves the
                // mode and the flag to show the reset.
                if set != 0 {
                    let error = io::Error::last_os_error();
                    assert_eq!(error.raw_os_error(), Some(libc::ENOTSUP), "{error}");
                }
                // SAFETY: the path is NUL-terminated.
                assert_eq!(unsafe { libc::chmod(out.as_ptr(), 0o751) }, 0);
                // `nodump`, a flag the owner may set, where the filesystem keeps flags.
                let directory = std::fs::File::open("/out").unwrap();
                if let Some(flags) = flags(&directory).unwrap() {
                    rustix::fs::ioctl_setflags(&directory, flags | IFlags::NODUMP).unwrap();
                    println!("flagged");
                }
            }
            "meta-find" => {
                // SAFETY: the path and name are NUL-terminated, and a null buffer asks only for
                // the size.
                let size = unsafe {
                    libc::getxattr(out.as_ptr(), attribute.as_ptr(), std::ptr::null_mut(), 0)
                };
                let mode = std::fs::metadata("/out").unwrap().mode();
                if size >= 0 || mode & 0o777 == 0o751 {
                    println!("found-meta");
                }
                let directory = std::fs::File::open("/out").unwrap();
                if flags(&directory)
                    .unwrap()
                    .is_some_and(|flags| flags.contains(IFlags::NODUMP))
                {
                    println!("found-meta-flag");
                }
            }
            "plant-input" => plant(Planting::Input),
            "plant-output" => plant(Planting::OutputRemoved),
            "move-output" => plant(Planting::OutputMoved),
            "orphan" => orphan(),
            "read-input" => {
                println!(
                    "{}",
                    std::fs::read_to_string("/store/aaaa-a/f").unwrap_or_default()
                );
            }
            "read-moved" => {
                println!(
                    "{}",
                    std::fs::read_to_string("/store/moved/secret").unwrap_or_default()
                );
            }
            "fill-plant-input" => {
                let mut file = std::fs::File::create("/store/fill").unwrap();
                while std::io::Write::write_all(&mut file, &[b'x'; 65536]).is_ok() {}
                drop(file);
                plant(Planting::Input);
                std::process::exit(1);
            }
            other => panic!("no probe action {other}"),
        }
        println!("probed");
    }

    /// what a planting run does once it's out of the slot's tree. it leaves a tree of its own at an
    /// input's name, or, in place of its output directory's bind, at the output's name, the bind
    /// removed or moved aside.
    #[derive(Clone, Copy)]
    enum Planting {
        Input,
        OutputRemoved,
        OutputMoved,
    }

    /// what a program making its own system calls can do to its store view. in a user and mount
    /// namespace of its own, it keeps the view as its working directory, pivots into a tmpfs and
    /// lets go of the slot's tree, so the input's mountpoint is no mountpoint of its namespace. it
    /// can then remove that directory, which takes the input's bind from every namespace (Linux 7.3
    /// fs/namespace.c, `__detach_mounts`), and leave a tree of its own at the input's name. a user
    /// namespace takes a process with one thread, so the steps run in a forked child, with system
    /// calls only, and its exit code is the step it stopped at.
    fn plant(planting: Planting) {
        // SAFETY: fork takes no memory. the child makes only system calls on static strings and
        // its own stack, as a child of a threaded process may.
        let child = unsafe { libc::fork() };
        if child == 0 {
            plant_input_child(planting);
        }
        assert!(child > 0, "{}", io::Error::last_os_error());
        let mut status = 0;
        // SAFETY: waitpid writes the status into a live local.
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        let code = libc::WEXITSTATUS(status);
        println!("plant stopped at step {} errno {}", code / 32, code % 32);
    }

    /// [`plant`]'s forked child, which never returns. its exit code is the step it stopped at and
    /// the errno that stopped it.
    fn plant_input_child(planting: Planting) -> ! {
        let name = match planting {
            Planting::Input => c"aaaa-a",
            Planting::OutputRemoved | Planting::OutputMoved => c"out",
        };
        let failed = |step: libc::c_int| -> ! {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(0);
            // SAFETY: _exit takes a plain value and ends the child without running anything of
            // the parent's.
            unsafe { libc::_exit(step * 32 + errno.min(31)) }
        };
        // SAFETY: the path is a NUL-terminated static string.
        if unsafe { libc::chdir(c"/store".as_ptr()) } != 0 {
            failed(1);
        }
        // SAFETY: unshare takes plain values.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) } != 0 {
            failed(2);
        }
        let new = c"/build/new".as_ptr();
        // SAFETY: the path is a NUL-terminated static string.
        if unsafe { libc::mkdir(new, 0o755) } != 0 {
            failed(3);
        }
        let bind = libc::MS_BIND | libc::MS_REC;
        let none = std::ptr::null();
        // SAFETY: source and target are a NUL-terminated static string, and a bind reads neither
        // a type nor data, so both are null.
        if unsafe { libc::mount(new, new, none, bind, none.cast()) } != 0 {
            failed(3);
        }
        // SAFETY: the path is a NUL-terminated static string.
        if unsafe { libc::mkdir(c"/build/new/old".as_ptr(), 0o755) } != 0 {
            failed(4);
        }
        let old = c"/build/new/old".as_ptr();
        // SAFETY: both paths are NUL-terminated static strings.
        if unsafe { libc::syscall(libc::SYS_pivot_root, new, old) } != 0 {
            failed(4);
        }
        // SAFETY: the path is a NUL-terminated static string.
        if unsafe { libc::umount2(c"/old".as_ptr(), libc::MNT_DETACH) } != 0 {
            failed(5);
        }
        let gone = match planting {
            // SAFETY: both paths are NUL-terminated static strings.
            Planting::OutputMoved => unsafe { libc::rename(name.as_ptr(), c"moved".as_ptr()) },
            // SAFETY: the path is a NUL-terminated static string.
            _ => unsafe { libc::rmdir(name.as_ptr()) },
        };
        if gone != 0 {
            failed(6);
        }
        // SAFETY: the path is a NUL-terminated static string.
        if unsafe { libc::mkdir(name.as_ptr(), 0o755) } != 0 {
            failed(7);
        }
        // SAFETY: the path is a NUL-terminated static string.
        if unsafe { libc::chdir(name.as_ptr()) } != 0 {
            failed(7);
        }
        let flags = libc::O_WRONLY | libc::O_CREAT;
        // SAFETY: the path is a NUL-terminated static string, and the mode is a plain value.
        let file = unsafe { libc::open(c"f".as_ptr(), flags, 0o644) };
        if file < 0 {
            failed(7);
        }
        // SAFETY: the buffer is a static string at least as long as the count.
        if unsafe { libc::write(file, c"planted".as_ptr().cast(), 7) } != 7 {
            failed(7);
        }
        // SAFETY: _exit takes a plain value and ends the child without running anything of the
        // parent's.
        unsafe { libc::_exit(0) }
    }

    /// the keyrings `add_key` and `keyctl` name by these numbers (Linux 7.3
    /// `include/uapi/linux/keyctl.h`).
    const KEY_SPEC_SESSION_KEYRING: libc::c_long = -3;
    const KEY_SPEC_USER_KEYRING: libc::c_long = -4;
    const KEYCTL_SEARCH: libc::c_long = 10;

    /// the probe run with `action`, with `inputs` in a view at `/store`, in a slot whose view is
    /// there, the host's store bound read-only for the probe's libraries.
    fn store_probe_spec(
        world: &World,
        action: &str,
        handing: &mut Handing,
        inputs: &[&str],
    ) -> Spec {
        let mut spec = probe_spec(action);
        let inputs: Vec<_> = inputs
            .iter()
            .map(|name| (*name, world.source(name)))
            .collect();
        spec.entries = Some(handing.entries(&inputs));
        spec
    }

    /// probe runs in one slot with the input `aaaa-a`, `leaks` left out of it. one plants a tree
    /// at the input's name, the next reads the input, and this gives what that one read. with
    /// `kept`, a run that only reads comes first, so the planting run finds the input's bind kept,
    /// not made.
    fn read_after_planting(leaks: Leaks, kept: bool) -> String {
        let world = World::new();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot_at("/store", leaks);
            let mut handing = Handing::default();
            let mut logs = Vec::new();
            let actions = ["read-input", "plant-input", "read-input"];
            for action in &actions[usize::from(!kept)..] {
                let spec = store_probe_spec(&world, action, &mut handing, &["aaaa-a"]);
                let ran = slot
                    .run(spec, Mode::Run, None)
                    .await
                    .unwrap_or_else(|error| panic!("the {action} run failed: {error}"));
                logs.push(String::from_utf8_lossy(&ran.log).into_owned());
            }
            let read = logs.pop().expect("the last run read");
            let planted = logs.pop().expect("the run before it planted");
            assert!(
                planted.contains("plant stopped at step 0"),
                "the probe couldn't plant its tree, so the test can't fail: {planted}"
            );
            read
        })
    }

    /// a probe run in a slot whose view is at `/store`, `leaks` left out of it, given a host
    /// directory as its output. it gives whether the run came back as a program's own, and
    /// whether the file the program wrote at its output is in that directory.
    fn output_after(leaks: Leaks, action: &str) -> (bool, bool) {
        let world = World::new();
        let output = world.store.join("output");
        std::fs::create_dir_all(&output).unwrap();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot_at("/store", leaks);
            let mut handing = Handing::default();
            let mut spec = store_probe_spec(&world, action, &mut handing, &["aaaa-a"]);
            spec.output = Some(Entry {
                name: OsString::from("out"),
                source: output.clone(),
            });
            let ran = slot.run(spec, Mode::Run, None).await;
            if let Ok(ran) = &ran {
                let log = String::from_utf8_lossy(&ran.log);
                assert!(
                    log.contains("plant stopped at step 0"),
                    "the probe couldn't take its output's bind away, so the test can't fail: {log}"
                );
            }
            (ran.is_ok(), output.join("f").exists())
        })
    }

    // a program can take its output's bind away from a namespace of its own, by removing or
    // renaming its mountpoint, and write where it was. what it wrote is then in the view's memory,
    // not in its run directory. the slot finds the bind gone after the run and fails it, whatever
    // was heard.
    #[test]
    fn a_run_that_takes_its_output_s_bind_away_fails() {
        for action in ["plant-output", "move-output"] {
            assert_eq!(
                output_after(Leaks::default(), action),
                (false, false),
                "a run that took its output's bind away with {action} passed"
            );
            let leaks = Leaks {
                unchecked_output: true,
                ..Leaks::default()
            };
            assert_eq!(
                output_after(leaks, action),
                (true, false),
                "the leaky control didn't leak with {action}, so the test can't fail"
            );
        }
    }

    /// a probe run in a slot whose view is at `/store`, `leaks` left out of it, that moves its
    /// output's bind aside to `moved`, its output a host directory holding `secret`. it gives
    /// whether the slot's process still has a mount at `moved`, and what a second run in the slot
    /// read there.
    fn after_a_moved_output(leaks: Leaks) -> (bool, String) {
        let world = World::new();
        let output = world.store.join("output");
        std::fs::create_dir_all(&output).unwrap();
        std::fs::write(output.join("secret"), "first-run").unwrap();
        shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot_at("/store", leaks);
            let mut handing = Handing::default();
            let mut spec = store_probe_spec(&world, "move-output", &mut handing, &["aaaa-a"]);
            spec.output = Some(Entry {
                name: OsString::from("out"),
                source: output.clone(),
            });
            if let Ok(ran) = slot.run(spec, Mode::Run, None).await {
                let log = String::from_utf8_lossy(&ran.log);
                assert!(
                    log.contains("plant stopped at step 0"),
                    "the probe couldn't move its output's bind, so the test can't fail: {log}"
                );
            }
            let mounted = matches!(slot.state, State::Idle(_)) && {
                let mounts = format!("/proc/{}/mountinfo", process(&slot));
                std::fs::read_to_string(mounts)
                    .unwrap()
                    .lines()
                    .any(|line| {
                        line.split(' ')
                            .nth(4)
                            .is_some_and(|at| at.ends_with("/store/moved"))
                    })
            };
            let spec = store_probe_spec(&world, "read-moved", &mut handing, &["aaaa-a"]);
            let ran = slot.run(spec, Mode::Run, None).await.unwrap();
            (mounted, String::from_utf8_lossy(&ran.log).into_owned())
        })
    }

    // a run that moved its output's bind aside leaves the run's directory bound in the view under
    // a name the slot never made, so neither the slot nor the next run in it keeps it.
    #[test]
    fn a_run_that_moved_its_output_leaves_nothing_of_it_to_the_next_run() {
        let (mounted, read) = after_a_moved_output(Leaks::default());
        assert!(
            !mounted,
            "the moved output's bind stayed in the slot after its run"
        );
        assert!(
            read.contains("probed") && !read.contains("first-run"),
            "the next run reached the moved output: {read}"
        );
        let (mounted, read) = after_a_moved_output(Leaks {
            unchecked_output: true,
            kept_view: true,
            ..Leaks::default()
        });
        assert!(
            mounted && read.contains("first-run"),
            "the leaky control didn't leak, so the test can't fail: {read}"
        );
    }

    // taking the output's bind down after a run can fail. the run's directory could then still be
    // bound in the view, writable, for the next run, so the run fails and the slot ends, as it does
    // for every other unmount that fails.
    #[test]
    fn a_run_whose_output_s_bind_won_t_come_down_ends_its_slot() {
        let world = World::new();
        let output = world.store.join("output");
        std::fs::create_dir_all(&output).unwrap();
        let mut slot = world.slot_at(
            "/store",
            Leaks {
                refused_output_unmount: true,
                ..Leaks::default()
            },
        );
        shikumi_testing::runtime().block_on(async {
            for run in 0..2 {
                let mut spec = world.spec("echo x > /store/out/f", Vec::new());
                spec.output = Some(Entry {
                    name: OsString::from("out"),
                    source: output.clone(),
                });
                let ran = slot.run(spec, Mode::Run, None).await;
                assert!(
                    ran.is_err(),
                    "run {run} passed though its output's bind stayed: {ran:?}"
                );
            }
        });
    }

    // a run's program can't take an input's mount away and leave a tree of its own at its name for
    // the next run with that input to read.
    #[test]
    fn a_run_can_t_plant_an_input_for_the_next_run() {
        let read = read_after_planting(Leaks::default(), false);
        assert!(
            read.contains("aaaa-a") && !read.contains("planted"),
            "the next run read the tree the first left at its input: {read}"
        );
        let leaked = read_after_planting(
            Leaks {
                unchecked_binds: true,
                ..Leaks::default()
            },
            false,
        );
        assert!(
            leaked.contains("planted"),
            "the leaky control didn't leak, so the test can't fail: {leaked}"
        );
    }

    // the same against an input the slot kept from an earlier run, which it looks up only once
    // it has heard a change. removing the mountpoint is heard twice, as a name gone from the
    // store view and as a mount gone from the slot's namespace, and either alone is enough.
    #[test]
    fn a_run_can_t_plant_an_input_the_slot_kept() {
        let names_only = Leaks {
            unheard_mounts: true,
            ..Leaks::default()
        };
        let mounts_only = Leaks {
            unheard_names: true,
            ..Leaks::default()
        };
        for leaks in [Leaks::default(), names_only, mounts_only] {
            let read = read_after_planting(leaks, true);
            assert!(
                read.contains("aaaa-a") && !read.contains("planted"),
                "the next run read the tree left at an input the slot kept, with {leaks:?}: {read}"
            );
        }
        let leaked = read_after_planting(
            Leaks {
                unheard_names: true,
                unheard_mounts: true,
                ..Leaks::default()
            },
            true,
        );
        assert!(
            leaked.contains("planted"),
            "the leaky control didn't leak, so the test can't fail: {leaked}"
        );
    }

    // a slot whose process is refused its watches hears no name change. it still catches the
    // tree left at a kept input's name, since it then looks up every entry after every run, as a
    // slot with no check at all doesn't.
    #[test]
    fn a_slot_refused_its_watches_still_catches_a_planted_input() {
        let refused = Leaks {
            refused_watches: true,
            ..Leaks::default()
        };
        let read = read_after_planting(refused, true);
        assert!(
            read.contains("aaaa-a") && !read.contains("planted"),
            "the next run read the tree left at an input the slot kept: {read}"
        );
        let leaked = read_after_planting(
            Leaks {
                unchecked_binds: true,
                ..refused
            },
            true,
        );
        assert!(
            leaked.contains("planted"),
            "the leaky control didn't leak, so the test can't fail: {leaked}"
        );
    }

    // a slot refused its inotify instance, as at the user's limit, says so with every run that
    // falls back for it, and one that watches says nothing.
    #[test]
    fn a_slot_refused_its_watches_says_which_limit() {
        let bb = bb();
        let world = World::new();
        let read = format!("{bb} cat /nix/store/kept/f");
        let refused = Leaks {
            refused_watches: true,
            ..Leaks::default()
        };
        for (leaks, said) in [
            (refused, Some(WatchLimit::Instances)),
            (Leaks::default(), None),
        ] {
            let mut slot = world.slot(leaks);
            let mut handing = Handing::default();
            shikumi_testing::runtime().block_on(async {
                for run in 0..2 {
                    let spec = world.handed(&read, &mut handing, &["kept"]);
                    let ran = slot
                        .run(spec, Mode::Run, None)
                        .await
                        .unwrap_or_else(|error| panic!("run {run} failed: {error}"));
                    assert!(ran.exit.success(), "{}", String::from_utf8_lossy(&ran.log));
                    assert_eq!(ran.unwatched, said, "run {run} with {leaks:?}");
                }
            });
        }
    }

    // a program that renames and removes files of its own in the store view changes no entry, so
    // the slot goes on with the same process.
    #[test]
    fn a_run_that_renames_its_own_files_keeps_its_slot() {
        let bb = bb();
        let world = World::new();
        let mut slot = world.slot(Leaks::default());
        let mut handing = Handing::default();
        let own = format!(
            "echo x > /nix/store/x && {bb} mv /nix/store/x /nix/store/y && {bb} rm /nix/store/y"
        );
        let read = format!("{bb} cat /nix/store/kept/f");
        shikumi_testing::runtime().block_on(async {
            let mut processes = Vec::new();
            for script in [&read, &own, &own, &read] {
                let ran = slot
                    .run(
                        world.handed(script, &mut handing, &["kept"]),
                        Mode::Run,
                        None,
                    )
                    .await
                    .unwrap_or_else(|error| panic!("a run failed: {error}"));
                assert!(ran.exit.success(), "{}", String::from_utf8_lossy(&ran.log));
                processes.push(process(&slot));
                if script == &read {
                    assert_eq!(String::from_utf8_lossy(&ran.log), "kept");
                }
            }
            processes.dedup();
            assert_eq!(processes.len(), 1, "the slot started again: {processes:?}");
        });
    }

    /// where a test holds a slot's threads once each has reaped its process, standing for a
    /// kernel slow to end the slot's namespaces, until it lets them go.
    #[derive(Debug, Default)]
    pub(super) struct Hold {
        /// how many threads have come to it, and whether they've been let go.
        state: Mutex<(usize, bool)>,
        changed: Condvar,
    }

    impl Hold {
        fn state(&self) -> std::sync::MutexGuard<'_, (usize, bool)> {
            self.state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        pub(super) fn wait(&self) {
            let mut state = self.state();
            state.0 += 1;
            self.changed.notify_all();
            while !state.1 {
                state = self
                    .changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }

        /// waits, bounded, until a thread has come to the hold.
        fn reached(&self) -> bool {
            let state = self.state();
            let (state, _) = self
                .changed
                .wait_timeout_while(state, Duration::from_secs(30), |state| state.0 == 0)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.0 > 0
        }

        fn release(&self) {
            self.state().1 = true;
            self.changed.notify_all();
        }
    }

    /// lets its hold go if it's dropped while the thread panics.
    struct ReleasedOnPanic(Arc<Hold>);

    impl Drop for ReleasedOnPanic {
        fn drop(&mut self) {
            if std::thread::panicking() {
                self.0.release();
            }
        }
    }

    /// calls `waiting`, which may wait for the hold, while a thread lets the hold go once
    /// `waiting` has returned or two seconds have passed. it gives whether `waiting` returned while
    /// the slot's thread was still held, which no wait for that thread can.
    fn returned_while_held(hold: &Arc<Hold>, waiting: impl FnOnce()) -> bool {
        let (returned, told) = std::sync::mpsc::channel::<()>();
        let releaser = {
            let hold = hold.clone();
            std::thread::spawn(move || {
                let early = told.recv_timeout(Duration::from_secs(2)).is_ok();
                hold.release();
                early
            })
        };
        waiting();
        let _ = returned.send(());
        releaser.join().unwrap()
    }

    /// the threads a slot's view was opened on and dropped on, as its [`Witness`] tells them.
    #[derive(Debug, Default)]
    pub(super) struct Seen {
        threads: Mutex<(Option<std::thread::ThreadId>, Option<std::thread::ThreadId>)>,
        changed: Condvar,
    }

    impl Seen {
        fn threads(
            &self,
        ) -> std::sync::MutexGuard<'_, (Option<std::thread::ThreadId>, Option<std::thread::ThreadId>)>
        {
            self.threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }

        fn opened_on(&self) -> Option<std::thread::ThreadId> {
            self.threads().0
        }

        /// waits, bounded, for the view to be dropped, and gives the thread that dropped it.
        fn dropped_on(&self) -> Option<std::thread::ThreadId> {
            let threads = self.threads();
            let (threads, _) = self
                .changed
                .wait_timeout_while(threads, Duration::from_secs(30), |threads| {
                    threads.1.is_none()
                })
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            threads.1
        }
    }

    /// rides in a slot's view. it's made on the thread that opens it, and dropped after its
    /// descriptor, on the thread that drops it.
    #[derive(Debug)]
    pub(super) struct Witness(Arc<Seen>);

    impl Witness {
        pub(super) fn new(seen: Arc<Seen>) -> Self {
            seen.threads().0 = Some(std::thread::current().id());
            Self(seen)
        }
    }

    impl Drop for Witness {
        fn drop(&mut self) {
            self.0.threads().1 = Some(std::thread::current().id());
            self.0.changed.notify_all();
        }
    }

    // a slot starts and ends on a runtime's thread, a build's worker, which opening the view's
    // copy of the tmpfs and letting it go, with what the last run left in it, would hold up. both
    // happen on the blocking pool, even when the slot is dropped from that thread.
    #[test]
    fn a_slot_opens_and_drops_its_view_off_the_thread_that_starts_and_drops_it() {
        let world = World::new();
        let seen = Arc::new(Seen::default());
        let mut slot = world.slot(Leaks::default());
        slot.seen = Some(seen.clone());
        let spec = world.spec("true", Vec::new());
        let runtime = shikumi_testing::runtime();
        let caller = std::thread::current().id();
        runtime.block_on(async {
            drop(slot.view(spec.uid, spec.gid).await.unwrap());
        });
        let opened = seen.opened_on().expect("the slot never opened its view");
        assert_ne!(
            opened, caller,
            "the view was opened on the thread starting the slot"
        );
        {
            let _entered = runtime.enter();
            drop(slot);
        }
        let dropped = seen
            .dropped_on()
            .expect("the slot's view was never dropped");
        assert_ne!(
            dropped, caller,
            "the view was dropped on the thread dropping the slot"
        );
    }

    // slots are ended where blocking is the caller's own work, as a build ends its slots in one
    // job of the blocking pool. each view goes on that thread, not in a job of its own, which
    // would start a pool thread for each when none is idle.
    #[test]
    fn ending_slots_drops_their_views_on_the_thread_ending_them() {
        let world = World::new();
        let seen = Arc::new(Seen::default());
        let mut slot = world.slot(Leaks::default());
        slot.seen = Some(seen.clone());
        let spec = world.spec("true", Vec::new());
        let runtime = shikumi_testing::runtime();
        runtime.block_on(async {
            drop(slot.view(spec.uid, spec.gid).await.unwrap());
        });
        let ending = std::thread::current().id();
        {
            let _entered = runtime.enter();
            Slot::end_all([slot]);
        }
        assert_eq!(
            seen.dropped_on(),
            Some(ending),
            "a slot's view was dropped in a job of its own, not by the thread ending the slot"
        );
    }

    /// a slot in `world` whose runs' threads come to `hold`, with a run of a long sleep started in
    /// it and its future dropped once the sleep runs, which ends the slot's process inside it.
    fn slot_with_a_dropped_run(world: &World, hold: &Arc<Hold>) -> Slot {
        let mut slot = world.slot(Leaks::default());
        slot.hold = Some(hold.clone());
        // a run that fails before its program starts, as one with no busybox does, panics the
        // test below while the hold still keeps the slot's thread, and the slot's drop would wait
        // for that thread for good. this, dropped first, lets the hold go then.
        let _released = ReleasedOnPanic(hold.clone());
        let spec = world.spec(&format!("{} sleep 1000", bb()), Vec::new());
        shikumi_testing::runtime().block_on(async {
            let run = slot.run(spec, Mode::Run, None);
            tokio::pin!(run);
            shikumi_testing::while_running(run, || {
                !shikumi_testing::running(&world.marker).is_empty()
            })
            .await;
        });
        assert!(hold.reached(), "the slot's thread never reaped its process");
        slot
    }

    // a run's future can be dropped before its slot is, as a build that's dropped drops its units'
    // runs first. the slot's process is ended inside that future, and ending the slot afterwards
    // still waits for that process's thread, so nothing a run started is left once it returns.
    #[test]
    fn ending_a_slot_waits_for_a_process_ended_inside_a_dropped_run() {
        let world = World::new();
        let hold = Arc::new(Hold::default());
        let slot = slot_with_a_dropped_run(&world, &hold);
        assert!(
            !returned_while_held(&hold, || Slot::end_all([slot])),
            "ending the slot didn't wait for the process ended inside the dropped run"
        );
    }

    // a slot dropped while its runtime shuts down, as a build's slots are when the runtime that ran
    // the build ends first, still waits for its processes' threads. the runtime drops blocking
    // work it hasn't started, and a wait dropped that way would leave them to no one.
    #[test]
    fn a_slot_dropped_as_its_runtime_shuts_down_still_waits_for_its_processes() {
        let world = World::new();
        let hold = Arc::new(Hold::default());
        let slot = slot_with_a_dropped_run(&world, &hold);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.shutdown_background();
        let _entered = handle.enter();
        assert!(
            !returned_while_held(&hold, || drop(slot)),
            "a slot dropped as its runtime shut down left its processes' threads to no one"
        );
    }

    /// what [`unreadable_flags_run`] does when the test below runs it in a process of its own.
    const UNREADABLE_FLAGS: &str = "SHIKUMI_SLOT_UNREADABLE_FLAGS";

    // the view's inode flags can fail to be read when the slot empties it. the slot can't then
    // tell whether a flag a run set is still there, so the next run fails rather than running
    // with it. a seccomp filter makes the read fail, set in a process of its own once the slot's
    // process has started.
    #[test]
    fn a_view_whose_flags_cant_be_read_fails_the_next_run() {
        let output = shikumi_testing::rerun("linux::slot::tests::unreadable_flags_run")
            .env(UNREADABLE_FLAGS, "1")
            .output()
            .unwrap();
        let printed = String::from_utf8_lossy(&output.stdout);
        let refused = printed.contains("next run failed") || printed.contains("keeps no flags");
        assert!(
            output.status.success() && refused && !printed.contains("found-meta-flag"),
            "a run set a flag the next run kept: {printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// two probe runs in one slot, the first setting an inode flag on the slot's view, the second
    /// after this process stops being able to read inode flags. it prints how the second went. it
    /// changes this process for good, so it runs only in a process of its own.
    #[test]
    #[ignore = "run by a_view_whose_flags_cant_be_read_fails_the_next_run alone"]
    fn unreadable_flags_run() {
        if std::env::var_os(UNREADABLE_FLAGS).is_none() {
            return;
        }
        let world = World::new();
        shikumi_testing::runtime().block_on(async {
            let mut slot = probe_slot(&world, Leaks::default());
            let spec = probe_spec;
            let first = slot.run(spec("meta-leave"), Mode::Run, None).await.unwrap();
            if !String::from_utf8_lossy(&first.log).contains("flagged") {
                println!("the test directory's filesystem keeps no flags");
                return;
            }
            refuse_reading_flags();
            match slot.run(spec("meta-find"), Mode::Run, None).await {
                Ok(ran) => println!("next run: {}", String::from_utf8_lossy(&ran.log)),
                Err(error) => println!("next run failed: {error}"),
            }
        });
    }

    /// makes every `FS_IOC_GETFLAGS` any thread of this process makes from now on fail with EIO,
    /// through a seccomp filter. it checks the call's number, then the low half of its second
    /// argument, the request (`struct seccomp_data` in Linux 5.12
    /// include/uapi/linux/seccomp.h).
    fn refuse_reading_flags() {
        let load = |at: u32| libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16,
            jt: 0,
            jf: 0,
            k: at,
        };
        let unless = |value: u32, skip: u8| libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as u16,
            jt: 0,
            jf: skip,
            k: value,
        };
        let give = |value: u32| libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as u16,
            jt: 0,
            jf: 0,
            k: value,
        };
        let mut filter = [
            load(0),
            unless(libc::SYS_ioctl as u32, 3),
            load(24),
            unless(libc::FS_IOC_GETFLAGS as u32, 1),
            give(libc::SECCOMP_RET_ERRNO | libc::EIO as u32),
            give(libc::SECCOMP_RET_ALLOW),
        ];
        let program = libc::sock_fprog {
            len: filter.len() as u16,
            filter: filter.as_mut_ptr(),
        };
        // SAFETY: PR_SET_NO_NEW_PRIVS takes plain values.
        let set_no_new_privs = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
        assert_eq!(set_no_new_privs, 0);
        // SAFETY: the program points at the live filter, of the length it gives.
        let set = unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_TSYNC,
                &program as *const libc::sock_fprog,
            )
        };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }

    // a bind made before one that covers it is hidden by order, so such a list is made whole.
    #[test]
    fn a_list_where_a_later_bind_covers_an_earlier_one_is_made_whole() {
        let next = [bind("/a/b/c", "/deep"), bind("/a", "/over")];
        assert_eq!(kept(&next, &next), [false, false]);
    }

    /// what a slot keeps between runs, for working runs out without a process.
    #[derive(Default)]
    struct Worked {
        lasting: Lasting,
        written: Written,
        members: Members,
        watched: Watched,
        runs: u64,
    }

    impl Worked {
        /// works `spec` out as the slot's next run, and keeps what the slot would after it.
        fn plan(&mut self, spec: Spec) -> Result<Run, SandboxError> {
            let previous = Previous {
                lasting: &self.lasting,
                written: &self.written,
                view: None,
                first: self.runs == 0,
            };
            let carried = Carried {
                members: &mut self.members,
                watched: &mut self.watched,
            };
            let (root, view) = (Path::new("/root"), Target::new("/nix/store".into())?);
            let planned = plan(
                root,
                &view,
                spec,
                Mode::Run,
                Leaks::default(),
                previous,
                carried,
            )?;
            self.lasting = planned.lasting;
            self.written = planned.written;
            self.runs += 1;
            Ok(planned.run)
        }
    }

    /// a spec with `binds` and `entries`, for a slot whose view is at `/nix/store`.
    fn bare(binds: Vec<Bind>, entries: Option<Entries>) -> Spec {
        Spec {
            program: PathBuf::from("/bin/true"),
            arg0: OsString::from("true"),
            args: Vec::new(),
            env: Vec::new(),
            binds,
            entries,
            output: None,
            sorted: Vec::new(),
            files: Vec::new(),
            dirs: vec![PathBuf::from("/build")],
            cwd: PathBuf::from("/build"),
            hostname: "localhost".to_owned(),
            uid: 1000,
            gid: 100,
            file_bytes: None,
        }
    }

    /// directories named `names` in `directory`, each with its name.
    fn sources<'a>(directory: &Path, names: &[&'a str]) -> Vec<(&'a str, PathBuf)> {
        names
            .iter()
            .map(|name| {
                let source = directory.join(name);
                std::fs::create_dir_all(&source).unwrap();
                (*name, source)
            })
            .collect()
    }

    fn text(path: &CStr) -> String {
        path.to_string_lossy().into_owned()
    }

    fn mounted(run: &Run) -> Vec<String> {
        run.mounts.iter().map(|mount| text(&mount.target)).collect()
    }

    fn unmounted(run: &Run) -> Vec<String> {
        run.unmounts
            .iter()
            .map(|unmount| text(&unmount.target))
            .collect()
    }

    // a run's work on its entries follows what changed. of a thousand entries the slot has, the
    // run that adds one and removes one binds one, takes one down, renaming its mountpoint for
    // the one it binds, and looks up one. the slot's process is given every entry's check to look
    // up only once it hears a change. a run with no entries takes every one down.
    #[test]
    fn a_run_works_out_only_the_entries_that_changed() {
        let directory = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..1001).map(|i| format!("{i:04}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let all = sources(directory.path(), &names);
        let (mut worked, mut handing) = (Worked::default(), Handing::default());
        let mut run = |inputs: Option<&[(&str, PathBuf)]>| {
            let entries = inputs.map(|inputs| handing.entries(inputs));
            worked.plan(bare(Vec::new(), entries)).unwrap()
        };
        let first = run(Some(&all[..1000]));
        assert_eq!(first.mounts.len(), 1000);
        let next = run(Some(&all[1..]));
        assert_eq!(mounted(&next), ["/root/nix/store/1000"]);
        assert_eq!(unmounted(&next), ["/root/nix/store/0000"]);
        // the mountpoint the removed entry leaves is the added one's, renamed.
        let reused = next.unmounts[0].reuse.as_deref().map(text);
        assert_eq!(reused.as_deref(), Some("/root/nix/store/1000"));
        let made: Vec<String> = next
            .reach
            .made
            .iter()
            .map(|check| text(&check.target))
            .collect();
        assert_eq!(made, ["nix/store/1000"]);
        assert_eq!(next.reach.entries.len(), 1000);
        let none = run(None);
        assert!(none.mounts.is_empty());
        assert_eq!(none.unmounts.len(), 1000);
    }

    // an entry whose source changed is taken down and bound again from the new one, and one
    // whose source is a link stands as that link every run until it's removed.
    #[test]
    fn a_changed_entry_is_made_again_and_a_link_each_run() {
        let directory = tempfile::tempdir().unwrap();
        let [one, two] = ["one", "two"].map(|name| sources(directory.path(), &[name]).remove(0).1);
        let link = directory.path().join("link");
        std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        let (mut worked, mut handing) = (Worked::default(), Handing::default());
        let mut run = |inputs: &[(&str, PathBuf)]| {
            let entries = handing.entries(inputs);
            worked.plan(bare(Vec::new(), Some(entries))).unwrap()
        };
        let links = |run: &Run| -> Vec<String> {
            run.links
                .iter()
                .map(|(_, target, _)| text(target))
                .collect()
        };
        let first = run(&[("a", one), ("l", link.clone())]);
        assert_eq!(links(&first), ["/root/nix/store/l"]);
        let moved = run(&[("a", two.clone()), ("l", link)]);
        assert_eq!(unmounted(&moved), ["/root/nix/store/a"]);
        assert_eq!(mounted(&moved), ["/root/nix/store/a"]);
        assert_eq!(text(&moved.mounts[0].source), two.to_string_lossy());
        assert_eq!(links(&moved), ["/root/nix/store/l"]);
        let gone = run(&[("a", two)]);
        assert!(gone.links.is_empty() && gone.mounts.is_empty());
        let stale: Vec<String> = gone.stale_files.iter().map(|path| text(path)).collect();
        assert_eq!(stale, ["/root/nix/store/l"]);
    }

    // a run whose entries the slot can't take as the difference from what it has is refused,
    // which ends the slot. the caller would otherwise think an entry gone that the slot keeps.
    #[test]
    fn entries_the_slot_can_t_take_are_refused() {
        let directory = tempfile::tempdir().unwrap();
        let a = sources(directory.path(), &["a"]).remove(0).1;
        let entry = |name: &str| Entry {
            name: OsString::from(name),
            source: a.clone(),
        };
        let change = |after, removed: &[&str], added: Vec<Entry>| Entries {
            after,
            removed: removed.iter().map(OsString::from).collect(),
            added,
        };
        let inside = Bind {
            source: a.clone(),
            target: PathBuf::from("/nix/store/b"),
            writable: false,
        };
        let at_view = Bind {
            target: PathBuf::from("/nix/store"),
            writable: true,
            ..inside.clone()
        };
        let refused = [
            (
                "a count from another run",
                bare(Vec::new(), Some(change(0, &[], Vec::new()))),
            ),
            (
                "a name it doesn't have",
                bare(Vec::new(), Some(change(1, &["b"], Vec::new()))),
            ),
            (
                "a name it has",
                bare(Vec::new(), Some(change(1, &[], vec![entry("a")]))),
            ),
            (
                "a path for a name",
                bare(Vec::new(), Some(change(1, &[], vec![entry("b/c")]))),
            ),
            (
                "a bind among them",
                bare(vec![inside], Some(change(1, &[], Vec::new()))),
            ),
            (
                "a bind at their view",
                bare(vec![at_view], Some(change(1, &[], Vec::new()))),
            ),
        ];
        for (what, spec) in refused {
            let mut worked = Worked::default();
            worked
                .plan(bare(Vec::new(), Some(change(0, &[], vec![entry("a")]))))
                .unwrap();
            assert!(worked.plan(spec).is_err(), "a run handing {what} was taken");
        }
    }

    // nothing empties a writable bind between runs but the view, so a bind in one is refused. it
    // would find whatever the last run left on its way, such as a link to elsewhere.
    #[test]
    fn a_bind_in_a_writable_bind_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let made = sources(directory.path(), &["work", "input"]);
        let bind = |(_, source): &(&str, PathBuf), target: &str, writable| Bind {
            source: source.clone(),
            target: PathBuf::from(target),
            writable,
        };
        let inside = [
            bind(&made[0], "/work", true),
            bind(&made[1], "/work/a/in", false),
        ];
        let covered = [
            bind(&made[1], "/work/a/in", false),
            bind(&made[0], "/work", true),
        ];
        for binds in [inside, covered] {
            let refused = Worked::default().plan(bare(binds.to_vec(), None));
            assert!(refused.is_err(), "a bind in a writable one was taken");
        }
        let beside = vec![bind(&made[0], "/work", true), bind(&made[1], "/in", false)];
        assert!(Worked::default().plan(bare(beside, None)).is_ok());
    }

    // binds stacked at one target are made whole every run, in the order given, since what that
    // shows a program depends on every one of them.
    #[test]
    fn binds_stacked_at_one_target_are_made_whole_in_order_each_run() {
        let directory = tempfile::tempdir().unwrap();
        let made = sources(directory.path(), &["one", "other", "two", "below"]);
        let source = |name: &str| {
            made.iter()
                .find(|(made, _)| *made == name)
                .unwrap()
                .1
                .clone()
        };
        let at = |target: &str, name: &str| Bind {
            source: source(name),
            target: PathBuf::from(target),
            writable: false,
        };
        let binds = || {
            vec![
                at("/a", "one"),
                at("/b", "other"),
                at("/a", "two"),
                at("/a/c", "below"),
                at("/a", "one"),
            ]
        };
        let made_by = |run: &Run| -> Vec<(String, String)> {
            run.mounts
                .iter()
                .skip_while(|mount| text(&mount.target) == "/root/nix/store")
                .map(|mount| (text(&mount.target), text(&mount.source)))
                .collect()
        };
        let mut worked = Worked::default();
        let first = made_by(&worked.plan(bare(binds(), None)).unwrap());
        let again = worked.plan(bare(binds(), None)).unwrap();
        let wanted: Vec<(String, String)> = binds()
            .iter()
            .map(|bind| {
                let target = format!("/root{}", bind.target.display());
                (target, bind.source.to_string_lossy().into_owned())
            })
            .collect();
        assert_eq!(first, wanted);
        assert_eq!(made_by(&again), wanted);
        let mut taken_down = unmounted(&again);
        taken_down.retain(|target| target != "/root/nix/store");
        taken_down.reverse();
        let targets: Vec<&String> = wanted.iter().map(|(target, _)| target).collect();
        assert_eq!(taken_down.iter().collect::<Vec<_>>(), targets);
    }
}
