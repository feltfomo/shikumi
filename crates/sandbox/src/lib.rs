//! the owned sandbox: Shikumi runs a unit's program itself, in unprivileged namespaces it sets up,
//! where the program sees only what it's given: its declared inputs bound read-only, its output
//! directory, a few device nodes and a private root on tmpfs. a build slot keeps its namespaces for
//! the build and changes what its runs see by the difference between them. there's no network, no
//! view of the host's processes and no way to gain privileges. this crate doesn't know what a unit,
//! an action or a store path is; the engine decides what to bind.
//!
//! it runs on Linux only. macOS has no per-unit sandbox, since no Seatbelt profile provides one,
//! so there [`Sandbox::probe`] says it's unavailable and every unit runs as a derivation. what a
//! run sees and what outlives it are in docs/explanation/architecture.md, under Execution.

mod after_drop;
mod cause;
#[cfg(target_os = "linux")]
mod linux;

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

pub use after_drop::after_drop;
pub use cause::{Cause, Setting, Setup};

/// a host path the program sees at `target`, an absolute path inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bind {
    pub source: PathBuf,
    pub target: PathBuf,
    pub writable: bool,
}

/// what to run and what it may see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spec {
    /// the program, by its path inside the sandbox.
    pub program: PathBuf,
    /// what the program sees as its own name.
    pub arg0: OsString,
    pub args: Vec<OsString>,
    /// the whole environment; nothing of the caller's leaks in.
    pub env: Vec<(OsString, OsString)>,
    /// mounted in order, each target made right before its mount, so a bind whose target is
    /// under an earlier bind's lands inside that one.
    pub binds: Vec<Bind>,
    /// what's bound read-only by name into one of `binds`, given as what changed since the slot's
    /// last run, so a run's work on it follows that change rather than how many there are.
    pub entries: Option<Entries>,
    /// files created in the sandbox's root with these contents, such as `/etc/passwd`.
    pub files: Vec<(PathBuf, Vec<u8>)>,
    /// directories created in the root that aren't bind targets, such as `/build`.
    pub dirs: Vec<PathBuf>,
    /// the working directory inside the sandbox.
    pub cwd: PathBuf,
    pub hostname: String,
    /// the user and group the program runs as inside, which the caller's own map to.
    pub uid: u32,
    pub gid: u32,
}

/// host paths bound read-only into a writable directory bind of a [`Spec`], each at its name
/// there, handed as the difference from the entries the slot's last run had: a writable
/// directory bound at the store's directory with a run's inputs as its entries gives a program a
/// store it can write its output into with nothing in it but its inputs. a slot keeps every
/// entry it was handed until a later run removes it, and a run that gives no entries has none.
/// none may share another bind's target or lie under one, and no other bind may lie under the
/// directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entries {
    /// the target of the writable directory bind they're in, the same for every run of a slot.
    pub within: PathBuf,
    /// how many runs of the slot have taken entries before this one. the slot refuses a run
    /// handed against any other count, since the difference would then be from entries it
    /// doesn't have, and an entry the caller thinks gone could stay.
    pub after: u64,
    /// the names that go, each one the slot has.
    pub removed: Vec<OsString>,
    /// the entries that come, each by a name the slot doesn't have once `removed` have gone. one
    /// whose source changed is removed and added again.
    pub added: Vec<Entry>,
}

/// one of [`Entries`]: a host path shown at `name` in their directory, as a link if it's one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// a name directly in their directory, as one component of a target is.
    pub name: OsString,
    pub source: PathBuf,
}

/// a line to look for in what a program writes, and where to say once it's been written whole: a
/// program can say part of its work is done before it exits.
#[derive(Debug)]
pub struct Watch {
    /// the whole line, without its newline.
    pub line: Vec<u8>,
    pub seen: tokio::sync::oneshot::Sender<()>,
}

/// how a sandboxed program ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

impl Exit {
    pub fn success(self) -> bool {
        self == Self::Code(0)
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Code(code) => write!(f, "exit code {code}"),
            Self::Signal(signal) => write!(f, "signal {signal}"),
        }
    }
}

/// monotonic-clock readings around one run: when the run was asked for, when the sandbox's process
/// was sent it, when that process began and ended its setup and the program was about to start, and
/// when the run was seen to end. the slot's setup is in two parts: before the send, working out
/// the run's binds against the last run's and emptying what that run left, and after it, in the
/// slot's process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    pub prepare_ns: u64,
    pub spawn_ns: u64,
    pub setup_start_ns: u64,
    pub setup_end_ns: u64,
    pub exit_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub exit: Exit,
    pub times: Times,
    /// the end of what the program wrote to stdout and stderr together, at most [`LOG_TAIL`]
    /// bytes, for a failure's message.
    pub log: Vec<u8>,
    /// the inotify limit the slot ran into on the way to this run, if it did.
    pub unwatched: Option<WatchLimit>,
}

/// an inotify limit a slot's process ran into. it then looks up every bind a program could reach
/// after every run, not only those it heard a change above: as safe, and slower the more a run
/// binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchLimit {
    /// making the instance each slot holds failed with EMFILE, which is either the user's
    /// instance limit or the process's open-file limit (Linux 5.12 and 7.3
    /// fs/notify/inotify/inotify_user.c, `inotify_new_group`, then `anon_inode_getfd`).
    Instances,
    /// adding a watch failed with ENOSPC, the user's watch limit (the same file,
    /// `inotify_new_watch`).
    Watches,
}

impl WatchLimit {
    /// the sysctl that sets the limit.
    pub fn setting(self) -> &'static str {
        match self {
            Self::Instances => "fs.inotify.max_user_instances",
            Self::Watches => "fs.inotify.max_user_watches",
        }
    }
}

impl fmt::Display for WatchLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let setting = self.setting();
        let limit = match self {
            Self::Instances => format!("this user's {setting} or the open-file limit"),
            Self::Watches => format!("this user's {setting}"),
        };
        write!(
            f,
            "the owned sandbox's build slots reached {limit}, so after each run they looked up \
             every input a program could reach rather than watching them, which is slower; a \
             higher {setting} lets them watch"
        )
    }
}

/// how much of a program's output a run keeps.
pub const LOG_TAIL: usize = 64 * 1024;

/// whether the sandbox can start here, and if not, why and what would let it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Available,
    Unavailable(Cause),
}

#[derive(Debug)]
pub enum SandboxError {
    /// the sandbox couldn't be set up, at this step.
    Setup(Cause),
    /// a host path the run needs couldn't be read.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// the run started but its process failed in a way that isn't the program's.
    Run(std::io::Error),
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(cause) => write!(f, "the owned sandbox can't start: {cause}"),
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Run(error) => write!(f, "running the owned sandbox: {error}"),
        }
    }
}

impl std::error::Error for SandboxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Setup(_) => None,
            Self::Io { source, .. } => Some(source),
            Self::Run(error) => Some(error),
        }
    }
}

/// the owned sandbox, rooted at an empty host directory each slot mounts its private root on.
/// every slot mounts its own in a mount namespace of its own, so slots side by side share the
/// directory, and the host's stays empty.
#[derive(Debug, Clone)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// `root` must be an empty directory the caller owns.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// a build slot's sandbox, which keeps its namespaces and its root from its first run until
    /// it's dropped, and changes the root between runs by what each run binds differently.
    /// `cleared` names the targets of writable directories it empties, and puts back as it first
    /// found them, before every run but the first, so nothing a run leaves there reaches the next.
    pub fn slot(&self, cleared: Vec<PathBuf>) -> Slot {
        Slot {
            #[cfg(target_os = "linux")]
            inner: linux::Slot::new(self.root.clone(), cleared),
            #[cfg(not(target_os = "linux"))]
            _cleared: cleared,
        }
    }

    /// whether a run can set itself up here, found by setting a slot and a run up the way every
    /// one is, with no program: a restriction that lets one step through and stops a later one, as
    /// AppArmor's on Ubuntu does, is caught as surely as one that refuses the first.
    pub async fn probe(&self) -> Availability {
        #[cfg(target_os = "linux")]
        {
            match linux::probe(&self.root).await {
                Ok(()) => Availability::Available,
                Err(cause) => Availability::Unavailable(cause),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Availability::Unavailable(Cause::Platform)
        }
    }
}

/// a build slot's sandbox; see [`Sandbox::slot`]. dropping it ends its namespaces and every process
/// in them, which the kernel finishes after the drop; [`Slot::end`] waits for it.
#[derive(Debug)]
pub struct Slot {
    #[cfg(target_os = "linux")]
    inner: linux::Slot,
    #[cfg(not(target_os = "linux"))]
    _cleared: Vec<PathBuf>,
}

impl Slot {
    /// runs `spec` in the slot and waits for it, telling `watch`, if any, when the program writes
    /// its line. the spec is taken whole, since working out the run moves it off the runtime's
    /// threads. a run that fails to set up, or whose future is dropped, ends the slot, and every
    /// later run on it fails; one whose program fails leaves it as it was.
    pub async fn run(&mut self, spec: Spec, watch: Option<Watch>) -> Result<Ran, SandboxError> {
        #[cfg(target_os = "linux")]
        {
            self.inner.run(spec, linux::Mode::Run, watch).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (spec, watch);
            Err(SandboxError::Setup(Cause::Platform))
        }
    }

    /// ends the slot as dropping it does, and waits until every process its runs started is gone,
    /// so whatever they could write can then be removed. it blocks, so async code calls it off the
    /// runtime's workers.
    pub fn end(self) {
        #[cfg(target_os = "linux")]
        self.inner.end();
    }
}
