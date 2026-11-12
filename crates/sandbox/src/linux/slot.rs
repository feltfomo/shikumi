//! a slot as Shikumi holds it: what its last run had bound, the difference the next run makes to
//! that, and the writable directories it empties between runs, so nothing a run leaves reaches the
//! next. the slot's process, which makes the changes, is the parent module's.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::ops::Bound;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{
    Descriptors, Ended, Leaks, Life, Message, Mode, Mount, Prepared, Run, Stacks, Strings, Unmount,
    cstr, diagnosed, id_map, next_message, now_ns, pipe, send, socket_pair, spawn_and_wait, tail,
};
use crate::{Bind, Cause, Exit, Ran, SandboxError, Setup, Spec, Times, Watch};

/// a bind as a slot has it made: what it's checked against when the next run asks for one at the
/// same target.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Applied {
    target: PathBuf,
    source: PathBuf,
    writable: bool,
    directory: bool,
}

/// what the owner of a writable directory can change about it beyond its entries, as it was when
/// the slot first bound it, so emptying it between runs puts that back too: its mode, its times,
/// its extended attributes, ACLs among them, and its inode flags.
#[derive(Debug)]
struct Recorded {
    mode: u32,
    times: [libc::timespec; 2],
    attributes: Vec<(CString, Vec<u8>)>,
    flags: Option<libc::c_long>,
}

/// what the slot's process and the thread that waits for it share: the slot's setup and the run it
/// was last sent, which stay alive until the process has ended.
struct Shared {
    prepared: Prepared,
    run: Mutex<Option<Arc<Run>>>,
}

/// a slot whose process is running, and what its last run left bound.
struct Live {
    life: Arc<Life>,
    shared: Arc<Shared>,
    commands: OwnedFd,
    reports: tokio::net::unix::pipe::Receiver,
    uid: u32,
    gid: u32,
    applied: Vec<Applied>,
    /// whether `applied` has a bind before one it lies under, as [`inverted`] says.
    inverted: bool,
    files: BTreeMap<PathBuf, Vec<u8>>,
    recorded: BTreeMap<PathBuf, Recorded>,
    /// how many runs the slot has made.
    runs: u64,
    /// the thread held for the slot's process's life, joined once that's ended.
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Live {
    fn drop(&mut self) {
        // its runs' processes die with it, by their death signal, and its namespaces with them.
        self.life.cancel();
        if let Some(thread) = self.thread.take() {
            // the process was just killed, or ends itself once a starting first process has
            // exec'd, but the thread comes back only once the kernel has taken down the slot's
            // namespaces and every mount of its last closure in them. so a slot dropped on the
            // runtime, as a build's slots are at its end, is joined on the blocking pool rather
            // than holding a worker; with no runtime, as at exit, it's joined here.
            let join = move || drop(thread.join());
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn_blocking(join)),
                Err(_) => join(),
            }
        }
    }
}

/// where a slot is in its life.
enum State {
    /// no run has started the slot's process yet.
    Fresh,
    /// the slot's process waits for the next run.
    Idle(Live),
    /// the slot's process has ended, or a run holds it. a run takes it out for its whole length
    /// and puts it back only once it has ended cleanly, so a run that fails part way, or is
    /// dropped, leaves the slot ended and its process ends with the run.
    Ended,
}

/// a build slot's sandbox: one user namespace and its mount namespaces, kept from the slot's first
/// run until it's dropped, which ends them and everything in them.
pub(crate) struct Slot {
    root: PathBuf,
    /// the targets of writable directories emptied before each run but the first.
    cleared: Vec<PathBuf>,
    state: State,
    leaks: Leaks,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.state {
            State::Fresh => "fresh",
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

/// refuses a target that isn't a plain absolute path. a target is made as the caller's user on the
/// host's filesystem, so one that climbed out with `..` would make files beside the root.
fn plain(target: &Path) -> Result<(), SandboxError> {
    let mut components = target.components();
    let plain = components.next() == Some(std::path::Component::RootDir)
        && components.all(|c| matches!(c, std::path::Component::Normal(_)));
    if plain {
        Ok(())
    } else {
        Err(invalid(
            target,
            "a sandbox target has to be an absolute path without `.` or `..`",
        ))
    }
}

/// where `target`, a path inside the sandbox, lies in the control namespace, under the root.
fn inside(root: &Path, target: &Path) -> Result<PathBuf, SandboxError> {
    plain(target)?;
    Ok(root.join(target.strip_prefix("/").expect("an absolute path")))
}

/// `target` in its one spelling, without repeated or trailing slashes, which the slot's lookups
/// need: they key a target by its bytes, so two spellings of one path would be two targets. a
/// target already spelled that way, as every one the engine makes is, is taken as it is.
fn canonical(target: PathBuf) -> PathBuf {
    let bytes = target.as_os_str().as_bytes();
    let spelled_once = !bytes.windows(2).any(|pair| pair == b"//")
        && (bytes.len() <= 1 || bytes.last() != Some(&b'/'));
    if spelled_once {
        target
    } else {
        target.components().collect()
    }
}

/// a canonical target's bytes, which the slot's lookups key it by: hashing them once costs a
/// fraction of hashing a path component by component, and a run looks up its whole closure.
fn key(target: &Path) -> &[u8] {
    target.as_os_str().as_bytes()
}

/// a canonical target and each directory above it, by their bytes, nearest first, up to `/`.
fn and_above(target: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::successors(Some(target), |path| {
        match path.iter().rposition(|&b| b == b'/') {
            Some(0) if path.len() > 1 => Some(&path[..1]),
            Some(0) | None => None,
            Some(slash) => Some(&path[..slash]),
        }
    })
}

/// binds by target, each target's in their order in the list.
struct ByTarget<'a>(HashMap<&'a [u8], Vec<&'a Applied>>);

impl<'a> ByTarget<'a> {
    fn of(binds: impl IntoIterator<Item = &'a Applied>) -> Self {
        let mut at: HashMap<&[u8], Vec<&Applied>> = HashMap::new();
        for bind in binds {
            at.entry(key(&bind.target)).or_default().push(bind);
        }
        Self(at)
    }

    fn at(&self, target: &[u8]) -> &[&'a Applied] {
        self.0.get(target).map_or(&[], Vec::as_slice)
    }

    fn holds(&self, bind: &Applied) -> bool {
        self.at(key(&bind.target)).contains(&bind)
    }
}

fn c(path: &Path) -> Result<CString, SandboxError> {
    cstr(path).map_err(at(path))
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

/// the mounts that make `binds`, in order, with the directories each needs made first. within one
/// run, a directory is made once, unless a later mount hides it: then a target there makes its
/// ancestors again, inside the mount. one made by an earlier run is still there, and making it
/// again is fine.
fn mounts(root: &Path, binds: &[&Applied]) -> Result<Vec<Mount>, SandboxError> {
    let mut made = BTreeSet::new();
    let mut mounts = Vec::with_capacity(binds.len());
    for bind in binds {
        let mut ancestors = Vec::new();
        if let Some(parent) = bind.target.parent() {
            for ancestor in unmade(parent, &mut made) {
                ancestors.push(c(&inside(root, ancestor)?)?);
            }
        }
        // paths order by component, so the ones the mount hides are those from the target up to
        // its first path that isn't below it.
        while let Some(hidden) = made
            .range::<Path, _>((Bound::Included(bind.target.as_path()), Bound::Unbounded))
            .next()
            .filter(|made| made.starts_with(&bind.target))
            .cloned()
        {
            made.remove(&hidden);
        }
        mounts.push(Mount {
            source: c(&bind.source)?,
            target: c(&inside(root, &bind.target)?)?,
            ancestors,
            directory: bind.directory,
            read_only: !bind.writable,
        });
    }
    Ok(mounts)
}

/// whether a bind comes before one it lies under, so a later mount hides it: such a list is made
/// whole each run, since changing one of its binds changes what the others show. a bind lies under
/// another when its target, or a directory above it, is the other's target, so each bind is
/// checked against those few paths rather than against every other bind: a run binds its whole
/// closure, thousands of paths for a crate deep in a workspace.
fn inverted(binds: &[Applied]) -> bool {
    let mut last: HashMap<&[u8], usize> = HashMap::with_capacity(binds.len());
    for (i, bind) in binds.iter().enumerate() {
        last.insert(key(&bind.target), i);
    }
    binds.iter().enumerate().any(|(i, bind)| {
        and_above(key(&bind.target)).any(|at| last.get(at).is_some_and(|&later| later > i))
    })
}

/// a slot's binds, with what [`inverted`] says of them and each one by its target.
struct Binds<'a> {
    list: &'a [Applied],
    inverted: bool,
    at: ByTarget<'a>,
}

/// which of `next` the slot keeps from `previous`, given by target: one that's the same bind,
/// under binds that are all kept too, in `previous` and in `next`. a bind under one that changes
/// goes with it. neither list is inverted, so every bind enclosing one comes before it, and each
/// bind looks only at the binds at the directories above its target, as [`inverted`] does.
fn kept_by(previous: &Binds<'_>, next: &[Applied], next_inverted: bool) -> Vec<bool> {
    if previous.inverted || next_inverted {
        return vec![false; next.len()];
    }
    // the binds of `next` worked out so far, at each target, and whether each is kept.
    let mut seen_at: HashMap<&[u8], Vec<(&Applied, bool)>> = HashMap::with_capacity(next.len());
    let mut kept = Vec::with_capacity(next.len());
    for bind in next {
        let enclosing = || and_above(key(&bind.target)).skip(1);
        let keep = previous.at.holds(bind)
            && enclosing().all(|at| {
                seen_at
                    .get(at)
                    .is_none_or(|seen| seen.iter().all(|&(_, kept)| kept))
            })
            && enclosing().all(|at| {
                previous.at.at(at).iter().all(|other| {
                    seen_at.get(at).is_some_and(|seen| {
                        seen.iter().any(|&(again, kept)| kept && again == *other)
                    })
                })
            });
        seen_at
            .entry(key(&bind.target))
            .or_default()
            .push((bind, keep));
        kept.push(keep);
    }
    kept
}

/// a run's changes to the slot, and the binds the slot then has.
struct Planned {
    run: Run,
    applied: Vec<Applied>,
    /// whether `applied` is inverted, so the next run needn't work it out again.
    inverted: bool,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

/// works out a run of `spec` on a slot that last had `previous` and `files`.
fn plan(
    root: &Path,
    spec: Spec,
    mode: Mode,
    fresh_scratch: bool,
    previous: (&[Applied], bool),
    files: &BTreeMap<PathBuf, Vec<u8>>,
) -> Result<Planned, SandboxError> {
    let scratch_of = |target: &Path| spec.dirs.iter().any(|dir| target.starts_with(dir));
    let previous = Binds {
        list: previous.0,
        inverted: previous.1,
        at: ByTarget::of(previous.0),
    };
    let mut lasting = Vec::with_capacity(spec.binds.len());
    let mut per_run = Vec::new();
    for Bind {
        source,
        target,
        writable,
    } in spec.binds
    {
        plain(&target)?;
        let target = canonical(target);
        // a bind the slot holds already shows what its source was when it was made, so only a
        // new one is looked up on the host: a run's cost on this side follows what changed.
        let held = previous
            .at
            .at(key(&target))
            .iter()
            .find(|bind| bind.source == source && bind.writable == writable);
        let directory = match held {
            Some(bind) => bind.directory,
            None => std::fs::metadata(&source).map_err(at(&source))?.is_dir(),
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
        }
    }
    let lasting_inverted = inverted(&lasting);
    let keep = kept_by(&previous, &lasting, lasting_inverted);
    let staying = ByTarget::of(
        lasting
            .iter()
            .zip(&keep)
            .filter(|(_, kept)| **kept)
            .map(|(bind, _)| bind),
    );
    let unmounts = previous
        .list
        .iter()
        .rev()
        .filter(|bind| !staying.holds(bind))
        .map(|bind| {
            Ok(Unmount {
                target: c(&inside(root, &bind.target)?)?,
                directory: bind.directory,
            })
        })
        .collect::<Result<_, SandboxError>>()?;
    let added: Vec<&Applied> = lasting
        .iter()
        .zip(&keep)
        .filter(|(_, kept)| !**kept)
        .map(|(bind, _)| bind)
        .collect();
    let next_files: BTreeMap<PathBuf, Vec<u8>> = spec.files.iter().cloned().collect();
    let mut stale_files = Vec::new();
    for path in files.keys().filter(|path| !next_files.contains_key(*path)) {
        stale_files.push(c(&inside(root, path)?)?);
    }
    let mut made = BTreeSet::new();
    let mut file_dirs = Vec::new();
    let mut written = Vec::new();
    for (path, contents) in &next_files {
        if files.get(path) == Some(contents) {
            continue;
        }
        if let Some(parent) = path.parent() {
            for ancestor in unmade(parent, &mut made) {
                file_dirs.push(c(&inside(root, ancestor)?)?);
            }
        }
        written.push((c(&inside(root, path)?)?, contents.clone()));
    }
    let mut scratch = Vec::with_capacity(spec.dirs.len());
    for dir in &spec.dirs {
        let mut ancestors = Vec::new();
        if let Some(parent) = dir.parent() {
            for ancestor in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
                if ancestor != Path::new("/") {
                    ancestors.push(c(&inside(root, ancestor)?)?);
                }
            }
        }
        scratch.push((ancestors, c(&inside(root, dir)?)?));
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
        mode,
        unmounts,
        stale_files,
        file_dirs,
        files: written,
        mounts: mounts(root, &added)?,
        scratch,
        fresh_scratch,
        scratch_mounts: mounts(root, &per_run.iter().collect::<Vec<_>>())?,
        hostname: spec.hostname.as_bytes().to_vec(),
        cwd: c(&spec.cwd)?,
        program: c(&spec.program)?,
        argv: Strings::new(argv),
        envp: Strings::new(envp),
    };
    Ok(Planned {
        run,
        applied: lasting,
        inverted: lasting_inverted,
        files: next_files,
    })
}

/// a directory's extended attributes, by name, with their values.
fn attributes(path: &CString) -> io::Result<Vec<(CString, Vec<u8>)>> {
    // SAFETY: the path is NUL-terminated, and a null buffer asks only for the size.
    let size = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOTSUP) => Ok(Vec::new()),
            _ => Err(error),
        };
    }
    let mut names = vec![0u8; size as usize];
    // SAFETY: the path is NUL-terminated, and the buffer is valid for its length.
    let size = unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    if size < 0 {
        return Err(io::Error::last_os_error());
    }
    names.truncate(size as usize);
    let mut found = Vec::new();
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = CString::new(name).expect("a split on NUL leaves none");
        // SAFETY: both strings are NUL-terminated, and a null buffer asks only for the size.
        let size =
            unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut value = vec![0u8; size as usize];
        // SAFETY: both strings are NUL-terminated, and the buffer is valid for its length.
        let size = unsafe {
            libc::lgetxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        value.truncate(size as usize);
        found.push((name, value));
    }
    Ok(found)
}

/// a directory's inode flags, or `None` where its filesystem has none.
fn flags(directory: &std::fs::File) -> io::Result<Option<libc::c_long>> {
    let mut flags: libc::c_long = 0;
    // SAFETY: FS_IOC_GETFLAGS writes one long into a live local.
    if unsafe { libc::ioctl(directory.as_raw_fd(), libc::FS_IOC_GETFLAGS, &mut flags) } != 0 {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOTTY | libc::ENOTSUP | libc::EINVAL) => Ok(None),
            _ => Err(error),
        };
    }
    Ok(Some(flags))
}

fn record(path: &Path) -> io::Result<Recorded> {
    let metadata = std::fs::symlink_metadata(path)?;
    let directory = std::fs::File::open(path)?;
    let at = |seconds: i64, nanos: i64| libc::timespec {
        tv_sec: seconds,
        tv_nsec: nanos,
    };
    Ok(Recorded {
        mode: metadata.mode() & 0o7777,
        times: [
            at(metadata.atime(), metadata.atime_nsec()),
            at(metadata.mtime(), metadata.mtime_nsec()),
        ],
        attributes: attributes(&cstr(path)?)?,
        flags: flags(&directory)?,
    })
}

/// the paths under a cleared directory that the slot has binds at, relative to it, by their bytes,
/// and the directories on the way to them.
struct Mountpoints<'a> {
    at: std::collections::HashSet<&'a [u8]>,
    leading: std::collections::HashSet<&'a [u8]>,
}

impl<'a> Mountpoints<'a> {
    /// the binds of `binds` strictly under `directory`.
    fn under(directory: &Path, binds: &'a [Applied]) -> Self {
        let directory = key(directory);
        let mut mountpoints = Self {
            at: Default::default(),
            leading: Default::default(),
        };
        for bind in binds {
            let Some(relative) = key(&bind.target)
                .strip_prefix(directory)
                .and_then(|rest| rest.strip_prefix(b"/"))
                .filter(|rest| !rest.is_empty())
            else {
                continue;
            };
            mountpoints.at.insert(relative);
            let mut above = relative;
            while let Some(slash) = above.iter().rposition(|&b| b == b'/') {
                above = &above[..slash];
                if !mountpoints.leading.insert(above) {
                    break;
                }
            }
        }
        mountpoints
    }
}

/// empties the writable directory at `source` but for `mountpoints`, and puts back what `recorded`
/// says it was. the mountpoints are empty on the host, since the binds are made in the slot's
/// namespaces only, and the slot's process takes down any it no longer needs. the directory holds
/// a mountpoint for every path of the last run's closure, so each entry costs one lookup of its
/// path's bytes, built in one buffer, rather than a path made and compared component by component.
fn clear(source: &Path, mountpoints: &Mountpoints<'_>, recorded: &Recorded) -> io::Result<()> {
    let mut relative = Vec::new();
    clear_below(source, &mut relative, mountpoints)?;
    let path = cstr(source)?;
    let directory = std::fs::File::open(source)?;
    if let Some(flags) = recorded.flags
        && let Some(current) = self::flags(&directory).ok().flatten()
        && current != flags
    {
        // SAFETY: FS_IOC_SETFLAGS reads one long from a live local.
        if unsafe { libc::ioctl(directory.as_raw_fd(), libc::FS_IOC_SETFLAGS, &flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    for (name, _) in attributes(&path)? {
        if !recorded.attributes.iter().any(|(kept, _)| *kept == name) {
            // SAFETY: both strings are NUL-terminated.
            if unsafe { libc::lremovexattr(path.as_ptr(), name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }
    for (name, value) in &recorded.attributes {
        // SAFETY: the strings are NUL-terminated and the value is valid for its length.
        if unsafe {
            libc::lsetxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
    }
    std::fs::set_permissions(source, std::fs::Permissions::from_mode(recorded.mode))?;
    // SAFETY: the path is NUL-terminated and the times are a live array of two.
    if unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), recorded.times.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn clear_below(
    source: &Path,
    relative: &mut Vec<u8>,
    mountpoints: &Mountpoints<'_>,
) -> io::Result<()> {
    let directory = source.join(OsStr::from_bytes(relative));
    let depth = relative.len();
    for entry in std::fs::read_dir(&directory)? {
        let entry = entry?;
        relative.truncate(depth);
        if depth > 0 {
            relative.push(b'/');
        }
        relative.extend_from_slice(entry.file_name().as_bytes());
        if mountpoints.at.contains(relative.as_slice()) {
            continue;
        }
        // a directory on the way to a mountpoint stays, emptied of everything else.
        if mountpoints.leading.contains(relative.as_slice()) && entry.file_type()?.is_dir() {
            clear_below(source, relative, mountpoints)?;
        } else {
            crate::remove_tree(&entry.path())?;
        }
    }
    relative.truncate(depth);
    Ok(())
}

impl Slot {
    pub(crate) fn new(root: PathBuf, cleared: Vec<PathBuf>) -> Self {
        Self {
            root,
            cleared: cleared.into_iter().map(canonical).collect(),
            state: State::Fresh,
            leaks: Leaks::default(),
        }
    }

    /// a slot without the defences `leaks` names, for an escape test's control.
    #[cfg(test)]
    pub(crate) fn leaky(root: PathBuf, cleared: Vec<PathBuf>, leaks: Leaks) -> Self {
        Self {
            leaks,
            ..Self::new(root, cleared)
        }
    }

    /// starts the slot's process, for a first run as `uid` and `gid`.
    fn start(&self, uid: u32, gid: u32) -> Result<Live, SandboxError> {
        let failed = SandboxError::Run;
        let (report_read, report_write) = pipe().map_err(failed)?;
        let (commands, theirs) = socket_pair().map_err(failed)?;
        let null = Path::new("/dev/null");
        let stdin = OwnedFd::from(std::fs::File::open(null).map_err(at(null))?);
        // SAFETY: geteuid and getegid take no arguments and touch no memory.
        let (caller_uid, caller_gid) = unsafe { (libc::geteuid(), libc::getegid()) };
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
        let thread = {
            let (shared, life) = (shared.clone(), life.clone());
            // the thread is held for the slot's whole life, see [`spawn_and_wait`]; dropping the
            // slot ends its process, and the thread then reaps it, drops what was prepared and its
            // ends of the pipes, and comes back to be joined. it's a thread of its own, not the
            // runtime's blocking pool, whose shutdown waits for its threads: a slot dropped after
            // its runtime would wait for a runtime waiting for it.
            std::thread::Builder::new()
                .name("shikumi-slot".to_owned())
                .spawn(move || {
                    let ended = spawn_and_wait(&shared.prepared, &life);
                    drop(descriptors);
                    if let Ok(Ended {
                        abandoned: true, ..
                    }) = ended
                    {
                        // a first process may still be running on its stack and reading what
                        // was prepared, so they're left to it: freed, they could be reused under
                        // it. this happens only when something else kills the slot's process
                        // during a first process's start.
                        std::mem::forget(shared);
                    }
                })
                .map_err(SandboxError::Run)?
        };
        Ok(Live {
            life,
            shared,
            commands,
            reports: tokio::net::unix::pipe::Receiver::from_owned_fd(report_read)
                .map_err(failed)?,
            uid,
            gid,
            applied: Vec::new(),
            inverted: false,
            files: BTreeMap::new(),
            recorded: BTreeMap::new(),
            runs: 0,
            thread: Some(thread),
        })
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
        let mut live = match std::mem::replace(&mut self.state, State::Ended) {
            State::Ended => {
                return Err(SandboxError::Run(io::Error::other(
                    "the build slot's sandbox ended with an earlier run's failure",
                )));
            }
            State::Fresh => self.start(spec.uid, spec.gid)?,
            State::Idle(live) => live,
        };
        if (live.uid, live.gid) != (spec.uid, spec.gid) {
            self.state = State::Idle(live);
            return Err(SandboxError::Run(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a build slot runs every program as the user and group its first one ran as",
            )));
        }
        let cleared = if self.leaks.kept_view {
            Vec::new()
        } else {
            self.cleared.clone()
        };
        let asked = Asked {
            root: self.root.clone(),
            cleared,
            leaks: self.leaks,
            spec,
            mode,
            watch,
            prepare_ns,
        };
        match live.run(asked).await {
            Ok(Done { ran, kept: true }) => {
                self.state = State::Idle(live);
                ran
            }
            Ok(Done { ran, kept: false }) => ran,
            Err(error) => Err(error),
        }
    }
}

/// a run as a slot was asked for it.
struct Asked {
    root: PathBuf,
    /// the writable directories to empty before it, none in a slot that keeps its view.
    cleared: Vec<PathBuf>,
    leaks: Leaks,
    spec: Spec,
    mode: Mode,
    watch: Option<Watch>,
    prepare_ns: u64,
}

/// a run that reached its end: how it went, and whether the slot is as the run left it, to run
/// again.
struct Done {
    ran: Result<Ran, SandboxError>,
    kept: bool,
}

impl Live {
    /// one run. an error means the slot's state is unknown, and the slot ends.
    async fn run(&mut self, asked: Asked) -> Result<Done, SandboxError> {
        let Asked {
            root,
            cleared,
            leaks,
            spec,
            mode,
            watch,
            prepare_ns,
        } = asked;
        let joined = |e: tokio::task::JoinError| SandboxError::Run(io::Error::other(e));
        // what the previous run left goes before this one is worked out, on the blocking pool.
        let fresh_scratch = leaks.fresh_scratch(self.runs == 0);
        let (applied, inverted) = (std::mem::take(&mut self.applied), self.inverted);
        let files = std::mem::take(&mut self.files);
        let mut recorded = std::mem::take(&mut self.recorded);
        let (planned, recorded) = tokio::task::spawn_blocking(move || {
            let planned = plan(
                &root,
                spec,
                mode,
                fresh_scratch,
                (&applied, inverted),
                &files,
            );
            let planned = planned.and_then(|planned| {
                prepare_cleared(&cleared, &applied, &planned, &mut recorded)?;
                Ok(planned)
            });
            (planned, recorded)
        })
        .await
        .map_err(joined)?;
        self.recorded = recorded;
        let Planned {
            run,
            applied,
            inverted,
            files,
        } = planned?;
        let (log_read, log_write) = pipe().map_err(SandboxError::Run)?;
        let run = Arc::new(run);
        *self
            .shared
            .run
            .lock()
            .expect("no panic holds the slot's run") = Some(run.clone());
        let spawn_ns = now_ns();
        if let Err(error) = send(&self.commands, Arc::as_ptr(&run) as usize, &log_write) {
            // a slot whose setup failed has ended before its first command, and its report says
            // which step stopped it.
            let mut why = SandboxError::Run(error);
            while let Ok(Some(message)) = next_message(&mut self.reports).await {
                if let Message::Failed(step, errno) = message {
                    why = SandboxError::Setup(diagnosed(step, errno));
                }
            }
            return Err(why);
        }
        drop(log_write);
        let reports = &mut self.reports;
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
        let kept = reported.clean();
        if kept {
            self.runs += 1;
            self.applied = applied;
            self.inverted = inverted;
            self.files = files;
        }
        let program = Path::new(OsStr::from_bytes(run.program.as_bytes()));
        let ran = reported.outcome(mode, program).and_then(|(exit, setup)| {
            let (setup_start_ns, setup_end_ns) = setup;
            Ok(Ran {
                exit,
                times: Times {
                    prepare_ns,
                    spawn_ns,
                    setup_start_ns,
                    setup_end_ns,
                    exit_ns,
                },
                log: log.map_err(SandboxError::Run)?,
            })
        });
        Ok(Done { ran, kept })
    }
}

/// what a run's processes reported, read once: why setup failed, why the program couldn't start,
/// when setup started and ended, and how the first process ended.
#[derive(Debug, Default)]
struct Reported {
    failed: Option<(Setup, i32)>,
    exec_failed: Option<i32>,
    ready: Option<(u64, u64)>,
    exited: Option<libc::c_int>,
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
        }
    }

    /// whether the slot is as the run left it: its first process ended and no step failed. a
    /// program that failed, or couldn't be executed, leaves the slot to run again.
    fn clean(&self) -> bool {
        self.exited.is_some() && self.failed.is_none()
    }

    /// how the run ended: the program's exit and when its setup started and ended, or why it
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

/// empties each writable directory in `cleared` the slot kept from its last run, and records each
/// one this run binds for the first time, as it is before any program has written it.
fn prepare_cleared(
    cleared: &[PathBuf],
    previous: &[Applied],
    planned: &Planned,
    recorded: &mut BTreeMap<PathBuf, Recorded>,
) -> Result<(), SandboxError> {
    for target in cleared {
        let Some(bind) = planned
            .applied
            .iter()
            .find(|bind| &bind.target == target && bind.writable && bind.directory)
        else {
            continue;
        };
        if previous.contains(bind) {
            let was = recorded
                .get(&bind.source)
                .expect("a cleared directory is recorded when it's first bound");
            clear(&bind.source, &Mountpoints::under(target, previous), was)
                .map_err(at(&bind.source))?;
        } else {
            recorded.insert(
                bind.source.clone(),
                record(&bind.source).map_err(at(&bind.source))?,
            );
        }
    }
    Ok(())
}

/// sets up a slot as a run does, with one read-only bind and one writable device, and stops
/// before any program. the read-only bind is the root's own parent, which exists wherever the
/// root does.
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
        files: vec![(PathBuf::from("/etc/probe"), b"probe\n".to_vec())],
        dirs: vec![PathBuf::from("/build")],
        cwd: PathBuf::from("/build"),
        hostname: "localhost".to_owned(),
        uid: 1000,
        gid: 100,
    };
    let mut slot = Slot::new(root.to_owned(), Vec::new());
    match slot.run(spec, Mode::Probe, None).await {
        Ok(_) => Ok(()),
        Err(SandboxError::Setup(cause)) => Err(cause),
        Err(other) => Err(Cause::Failed(other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(previous: &[Applied], next: &[Applied]) -> Vec<bool> {
        let previous = Binds {
            list: previous,
            inverted: inverted(previous),
            at: ByTarget::of(previous),
        };
        kept_by(&previous, next, inverted(next))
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

    // clearing keeps the slot's mountpoints and the directories on the way to them, and only
    // those: a file beside a mountpoint, in a directory leading to one or not, goes, as does a
    // directory whose name a mountpoint's path only starts with.
    #[test]
    fn clearing_keeps_only_the_mountpoints_and_the_way_to_them() {
        let dir = tempfile::tempdir().unwrap();
        let view = dir.path().join("view");
        for made in ["x", "y/z", "y/zz", "w/v"] {
            std::fs::create_dir_all(view.join(made)).unwrap();
        }
        for file in ["left", "y/left", "y/z2"] {
            std::fs::write(view.join(file), b"left").unwrap();
        }
        let binds = [
            bind("/store", "/view"),
            bind("/store/x", "/s/x"),
            bind("/store/y/z", "/s/z"),
            bind("/other/w", "/s/w"),
        ];
        let recorded = record(&view).unwrap();
        clear(
            &view,
            &Mountpoints::under(Path::new("/store"), &binds),
            &recorded,
        )
        .unwrap();
        let mut left: Vec<String> = walk(&view);
        left.sort();
        assert_eq!(left, ["x", "y", "y/z"]);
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

    // a target spelled with a doubled or trailing slash is the same path, and has to be the same
    // key, or a bind spelled two ways would be made again every run.
    #[test]
    fn a_target_has_one_spelling() {
        for spelling in ["/nix//store/a", "/nix/store/a/", "/nix/store//a//"] {
            assert_eq!(
                canonical(PathBuf::from(spelling)),
                Path::new("/nix/store/a"),
                "{spelling}"
            );
        }
        assert_eq!(canonical(PathBuf::from("/")), Path::new("/"));
    }

    fn bind(target: &str, source: &str) -> Applied {
        Applied {
            target: PathBuf::from(target),
            source: PathBuf::from(source),
            writable: false,
            directory: true,
        }
    }

    // a run whose inputs differ from the last run's in one path changes only that path: the store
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

    // the diff's definition, comparing every bind with every other: what [`inverted`] and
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
                .map(|_| Applied {
                    target: PathBuf::from(TARGETS[next_random(7) as usize]),
                    source: PathBuf::from(if next_random(2) == 0 { "/one" } else { "/two" }),
                    writable: next_random(4) == 0,
                    directory: true,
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

    // a bind under one whose source changed goes with it, since the old mount took it along.
    #[test]
    fn a_bind_under_a_changed_one_is_made_again() {
        let previous = [bind("/a", "/one"), bind("/a/b", "/s/b")];
        let next = [bind("/a", "/two"), bind("/a/b", "/s/b")];
        assert_eq!(kept(&previous, &next), [false, false]);
    }

    /// a slot like the engine's, its store view emptied between runs, and the view's directory.
    struct World {
        _directory: tempfile::TempDir,
        root: PathBuf,
        view: PathBuf,
        store: PathBuf,
        /// what every process its runs start carries, unique to the world, so tests side by side
        /// in one process never count each other's.
        marker: String,
    }

    static WORLDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    impl World {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("root");
            let view = directory.path().join("view");
            let store = directory.path().join("inputs");
            for dir in [&root, &view, &store] {
                std::fs::create_dir(dir).unwrap();
            }
            let number = WORLDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Self {
                _directory: directory,
                root,
                view,
                store,
                marker: format!("shikumi-slot-{}-{number}", std::process::id()),
            }
        }

        fn slot(&self, leaks: Leaks) -> Slot {
            Slot::leaky(self.root.clone(), vec![PathBuf::from("/nix/store")], leaks)
        }

        /// an input at `/nix/store/<name>`, holding a file `f` that says its name.
        fn input(&self, name: &str) -> Bind {
            let source = self.store.join(name);
            std::fs::create_dir_all(&source).unwrap();
            std::fs::write(source.join("f"), name).unwrap();
            Bind {
                source,
                target: PathBuf::from(format!("/nix/store/{name}")),
                writable: false,
            }
        }

        /// busybox's shell running `script`, with the view as the store and `inputs` in it.
        fn spec(&self, script: &str, inputs: Vec<Bind>) -> Spec {
            let busybox = shikumi_testing::busybox_package();
            let mut binds = vec![
                Bind {
                    source: self.view.clone(),
                    target: PathBuf::from("/nix/store"),
                    writable: true,
                },
                Bind {
                    source: busybox.clone(),
                    target: busybox,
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
                program: shikumi_testing::busybox(),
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
                files: vec![(PathBuf::from("/etc/passwd"), b"root:x:0:0::/:/\n".to_vec())],
                dirs: vec![PathBuf::from("/build")],
                cwd: PathBuf::from("/build"),
                hostname: "localhost".to_owned(),
                uid: 1000,
                gid: 100,
            }
        }
    }

    fn bb() -> String {
        shikumi_testing::busybox().to_string_lossy().into_owned()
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
                // SAFETY: kill sends a signal; the pid is a process this test started.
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
        let busybox = shikumi_testing::busybox_package();
        let busybox = busybox.file_name().unwrap().to_string_lossy().into_owned();
        shikumi_testing::runtime().block_on(async {
            let mut logs = Vec::new();
            for inputs in [vec!["aaaa-a", "bbbb-b"], vec!["bbbb-b", "cccc-c"]] {
                let binds = inputs.iter().map(|name| world.input(name)).collect();
                let ran = slot
                    .run(world.spec(&script, binds), Mode::Run, None)
                    .await
                    .unwrap();
                logs.push(String::from_utf8_lossy(&ran.log).into_owned());
            }
            let listed: Vec<&str> = logs[1]
                .lines()
                .take_while(|line| !line.contains("No such file"))
                .collect();
            assert_eq!(listed[..3], ["bbbb-b", "cccc-c", busybox.as_str()]);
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
            State::Fresh | State::Ended => panic!("the slot isn't between runs"),
        }
    }

    /// the slot's process, while it runs.
    fn process(slot: &Slot) -> libc::pid_t {
        live(slot)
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
        let ended = (0..500).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            gone(pid)
        });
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
    // closure among them: an engine runs for weeks and ends a slot with every build.
    #[test]
    fn an_ended_slot_lets_go_of_what_its_process_was_given() {
        let world = World::new();
        let shared = shikumi_testing::runtime().block_on(async {
            let mut slot = world.slot(Leaks::default());
            slot.run(world.spec("true", Vec::new()), Mode::Run, None)
                .await
                .unwrap();
            let shared = Arc::downgrade(&live(&slot).shared);
            drop(slot);
            shared
        });
        // the slot's thread lets go once it has reaped the slot's process.
        let released = (0..500).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            shared.upgrade().is_none()
        });
        assert!(released, "an ended slot kept its setup and its last run");
    }

    /// what [`limited_run`] does when the test below runs it in a process of its own.
    const LIMITED: &str = "SHIKUMI_SLOT_LIMITED";

    // a run that fails before its program starts, here because the run's own pipe can't be made,
    // ends its slot, so the slot's binds and the record of them never part: a later run in a slot
    // that kept going would see an input the failed run had been about to take away.
    #[test]
    fn a_run_that_fails_to_set_up_ends_its_slot() {
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .args([
                "--exact",
                "linux::slot::tests::limited_run",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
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

    /// three runs in one slot, the second with no descriptor free for its pipe: prints whether
    /// the third ran, and what it saw if it did. it changes this process's descriptor limit, so
    /// it runs only in a process of its own.
    #[test]
    #[ignore = "run by a_run_that_fails_to_set_up_ends_its_slot in a process of its own"]
    fn limited_run() {
        if std::env::var_os(LIMITED).is_none() {
            return;
        }
        let world = World::new();
        // no directory to empty, so nothing opens a descriptor before the run's pipe.
        let mut slot = Slot::leaky(world.root.clone(), Vec::new(), Leaks::default());
        let bb = bb();
        let script = format!("{bb} cat /nix/store/aaaa-a/f");
        let (a, b) = (world.input("aaaa-a"), world.input("bbbb-b"));
        shikumi_testing::runtime().block_on(async {
            let first = slot
                .run(world.spec(&script, vec![a]), Mode::Run, None)
                .await
                .unwrap();
            assert!(first.exit.success());
            let mut limit = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: getrlimit writes one rlimit into a live local.
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
                0
            );
            // SAFETY: dup takes a descriptor this process holds open and returns a new one.
            let free = unsafe { libc::dup(0) };
            // SAFETY: free was just opened by dup, and is closed once.
            unsafe { libc::close(free) };
            let lowered = libc::rlimit {
                rlim_cur: free as libc::rlim_t,
                ..limit
            };
            // SAFETY: setrlimit reads one rlimit from a live local.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lowered) }, 0);
            let second = slot
                .run(world.spec(&script, vec![b.clone()]), Mode::Run, None)
                .await;
            // SAFETY: as above, the limit as it was.
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
            assert!(
                second.is_err(),
                "the run made its pipe with no descriptor free"
            );
            match slot
                .run(world.spec(&script, vec![b]), Mode::Run, None)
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

    // a program that fails leaves the slot as it was, to run again; a run that can't be set up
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
                target: PathBuf::from("/nix/store/x-not-there"),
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
            let run = slot.run(world.spec(&script, Vec::new()), Mode::Run, None);
            let started = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::pin!(run);
                loop {
                    tokio::select! {
                        ended = &mut run => panic!("the run ended by itself: {ended:?}"),
                        () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                    }
                    if shikumi_testing::running(&world.marker).len() >= 2 {
                        break;
                    }
                }
            })
            .await;
            assert!(started.is_ok(), "the program never started");
            all_gone(&world.marker, pid);
            drop(slot);
        });
    }

    // a slot's process killed from outside ends the run it was making, and every process the run
    // started, by their death signal.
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
    /// bound read-only for its libraries and `out`, a directory the slot empties, at `/out`.
    fn probe_spec(out: &Path, action: &str) -> Spec {
        let exe = std::env::current_exe().unwrap();
        let directory = exe.parent().unwrap().to_owned();
        Spec {
            program: exe.clone(),
            arg0: OsString::from("probe"),
            args: [
                "--exact",
                "linux::slot::tests::escape_probe",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ]
            .iter()
            .map(OsString::from)
            .collect(),
            env: vec![(OsString::from(PROBE), OsString::from(action))],
            binds: vec![
                Bind {
                    source: PathBuf::from("/nix/store"),
                    target: PathBuf::from("/nix/store"),
                    writable: false,
                },
                Bind {
                    source: directory.clone(),
                    target: directory,
                    writable: false,
                },
                Bind {
                    source: out.to_owned(),
                    target: PathBuf::from("/out"),
                    writable: true,
                },
                Bind {
                    source: PathBuf::from("/dev/null"),
                    target: PathBuf::from("/dev/null"),
                    writable: true,
                },
            ],
            files: Vec::new(),
            dirs: vec![PathBuf::from("/build")],
            cwd: PathBuf::from("/build"),
            hostname: "localhost".to_owned(),
            uid: 1000,
            gid: 100,
        }
    }

    /// two probe runs in one slot, `leaks` left out of it: the first leaves a trace, the second
    /// looks for it, and what the second printed comes back.
    fn probed(leaks: Leaks, leave: &str, find: &str) -> String {
        let world = World::new();
        shikumi_testing::runtime().block_on(async {
            let mut slot = Slot::leaky(world.root.clone(), vec![PathBuf::from("/out")], leaks);
            let mut printed = String::new();
            for action in [leave, find] {
                let ran = slot
                    .run(probe_spec(&world.view, action), Mode::Run, None)
                    .await
                    .unwrap();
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

    // an extended attribute or inode flag a run sets on a directory the slot empties is put back
    // before the next run.
    #[test]
    fn a_cleared_directory_s_attributes_dont_reach_the_next_run() {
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

    /// the escape probe, which only does anything as a sandboxed program: it leaves a trace or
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
                    let flags = flags | FS_NODUMP_FL;
                    let fd = directory.as_raw_fd();
                    // SAFETY: FS_IOC_SETFLAGS reads one long from a live local.
                    assert_eq!(unsafe { libc::ioctl(fd, libc::FS_IOC_SETFLAGS, &flags) }, 0);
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
                    .is_some_and(|flags| flags & FS_NODUMP_FL != 0)
                {
                    println!("found-meta-flag");
                }
            }
            other => panic!("no probe action {other}"),
        }
        println!("probed");
    }

    /// the keyrings `add_key` and `keyctl` name by these numbers (`include/uapi/linux/keyctl.h`).
    const KEY_SPEC_SESSION_KEYRING: libc::c_long = -3;
    const KEY_SPEC_USER_KEYRING: libc::c_long = -4;
    const KEYCTL_SEARCH: libc::c_long = 10;
    /// the `nodump` inode flag (`include/uapi/linux/fs.h`).
    const FS_NODUMP_FL: libc::c_long = 0x40;

    // a bind made before one that covers it is hidden by order, so such a list is made whole.
    #[test]
    fn a_list_where_a_later_bind_covers_an_earlier_one_is_made_whole() {
        let next = [bind("/a/b/c", "/deep"), bind("/a", "/over")];
        assert_eq!(kept(&next, &next), [false, false]);
    }
}
