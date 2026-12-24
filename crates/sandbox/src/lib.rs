//! the owned sandbox, which runs a unit's program in unprivileged namespaces it sets up, where the
//! program sees only what the engine gives it. this crate doesn't know what a unit, an action or a
//! store path is. the engine decides what to bind. docs/architecture/sandbox.md says what a run
//! sees, how a build slot keeps its namespaces between runs, what outlives a run and the invariant
//! that holds between runs.
//!
//! it runs on Linux only. anywhere else [`Sandbox::probe`] says it's unavailable.

mod after_drop;
mod cause;
pub mod count;
#[cfg(target_os = "linux")]
mod linux;

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

pub use after_drop::after_drop;
pub use cause::{Cause, Setting, Setup};

/// whether this platform has the sandbox at all. where it hasn't, [`Sandbox::probe`] says so.
pub const SUPPORTED: bool = cfg!(target_os = "linux");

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
    /// the whole environment. nothing of the caller's leaks in.
    pub env: Vec<(OsString, OsString)>,
    /// mounted in order, each target made right before its mount, so a bind whose target is
    /// under an earlier bind's lands inside that one. none lies at or under the slot's view.
    pub binds: Vec<Bind>,
    /// what's bound read-only by name into the slot's view, given as what changed since the
    /// slot's last run, so a run's work on it follows that change rather than how many there are.
    /// a run that gives none takes down every entry the slot has.
    pub entries: Option<Entries>,
    /// a host directory shown writable at its name in the view for this run alone, where the
    /// program writes its output. so the output never takes the view's memory. the slot checks
    /// after the run that it's still that directory there, and takes it down.
    pub output: Option<Entry>,
    /// host directories each shown read-only at its name in the view, for this run alone, as its
    /// sorted copy: one the slot makes in the view, whose every directory lists in name order. one
    /// no copy could be made of is shown as the host has it, and [`Ran::as_found`] names it. no
    /// entry and no output has the name of one.
    pub sorted: Vec<Entry>,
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
    /// the most bytes any one file the program writes may hold, none for no limit. a write past it
    /// kills the program with SIGXFSZ.
    pub file_bytes: Option<u64>,
}

/// host paths bound read-only into the slot's [`View`], each at its name there. they're handed as
/// the difference from the entries the slot's last run had. a view at the store's directory with a
/// run's inputs as its entries gives a program a store that holds only its inputs. a slot keeps
/// every entry it was handed until a later run removes it, or hands no entries at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entries {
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

/// one entry of [`Entries`], a host path shown at `name` in the view, as a link if it's one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// one path component, a name directly in the view.
    pub name: OsString,
    pub source: PathBuf,
}

/// a line to look for in what a program writes, and where to say once it's been written whole. a
/// program can say part of its work is done before it exits.
#[derive(Debug)]
pub struct Watch {
    /// the whole line, without its newline.
    pub line: Vec<u8>,
    /// told when the line was read, as a monotonic-clock reading, which is before the run's
    /// [`Times::exit_ns`]. whoever it tells may not get to it until after the run has ended.
    pub seen: tokio::sync::oneshot::Sender<u64>,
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

/// monotonic-clock readings around one run. the slot's setup comes in two parts. before the send
/// it works out the run's binds against the last run's and empties what that run left. after the
/// send, the rest runs in the slot's process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
    /// when the run was asked for.
    pub prepare_ns: u64,
    /// when the slot's process was there for the run, started if it had none.
    pub live_ns: u64,
    /// when the run's binds were worked out against the last run's, on the blocking pool.
    pub planned_ns: u64,
    /// when the slot's process was sent the run.
    pub spawn_ns: u64,
    /// when the slot's process began the run's setup.
    pub setup_start_ns: u64,
    /// when each of [`SETUP_STEPS`] ended in the slot's process, in that order, between
    /// `setup_start_ns` and `setup_end_ns`. the last stretch to `setup_end_ns` is the first
    /// process's start.
    pub setup_steps: [u64; SETUP_STEPS.len()],
    /// what the first of [`SETUP_STEPS`], the unmounts, took down and the CPU it spent.
    pub unmounts: Unmounted,
    /// when the slot's process ended the setup and the program was about to start.
    pub setup_end_ns: u64,
    /// when the run was seen to end.
    pub exit_ns: u64,
}

/// a run's unmounts: how many of the slot's last run's entries it took down, and the slot's
/// process's CPU time across them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unmounted {
    pub entries: u64,
    pub cpu_ns: u64,
}

/// the steps of a run's setup in the slot's process, in order, whose ends [`Times::setup_steps`]
/// holds.
pub const SETUP_STEPS: [&str; 10] = [
    "unmounts",
    "stale files",
    "files",
    "binds",
    "output",
    "scratch",
    "view copy",
    "scratch binds",
    "links",
    "watch",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub exit: Exit,
    pub times: Times,
    /// the end of what the program wrote to stdout and stderr together, at most [`LOG_TAIL`]
    /// bytes, for a failure's message.
    pub log: Vec<u8>,
    /// the inotify limit the slot ran into on the way to this run, if it did.
    pub unwatched: Option<WatchLimit>,
    /// the view's bound that was reached when the run ended, if one was. a program that failed
    /// for want of room there failed for that bound, not for anything of its own.
    pub full: Option<Full>,
    /// each of [`Spec::sorted`] the program was shown as the host has it, by name, and why.
    pub as_found: Vec<(OsString, shikumi_witness::AsFound)>,
}

/// which of a [`View`]'s two bounds is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Full {
    /// its [`View::size`] in bytes.
    Bytes,
    /// its [`View::inodes`] files, directories and links.
    Inodes,
}

/// an inotify limit a slot's process ran into. the slot then looks up every bind a program could
/// reach after every run, not only those below a change it heard. that's as safe, and slower the
/// more a run binds.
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

impl SandboxError {
    /// the errno of the system call that failed, where one did.
    pub fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io { source, .. } | Self::Run(source) => source.raw_os_error(),
            Self::Setup(_) => None,
        }
    }
}

impl std::error::Error for SandboxError {}

/// a slot's view, a writable directory at `target` in the sandbox. it's a tmpfs the slot mounts in
/// its own namespace and keeps until it's dropped or starts again. it holds its entries'
/// mountpoints, the run's sorted copies, and what its programs write there beside their outputs,
/// which are bound in from their run directories. the slot empties it but for its entries before
/// every run but the first.
///
/// it holds at most `size` bytes and [`View::inodes`] files, directories and links. a program
/// past either is refused with ENOSPC, and its run's [`Ran::full`] says which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub target: PathBuf,
    pub size: std::num::NonZeroU64,
}

impl View {
    /// how many files, directories and links the view holds at most. it's one for each KiB of its
    /// size, about what one costs the kernel. so a large closure's mountpoints fit, an inode each,
    /// and what a program's empty files cost is bounded as its bytes are. a tmpfs's own default
    /// is half the machine's pages.
    pub fn inodes(&self) -> u64 {
        (self.size.get() / 1024).max(1024)
    }
}

/// the network a slot's programs run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// the slot's own, which holds a loopback that stays down and nothing else.
    Own,
    /// the caller's, for a fetch, whose declared hash is what vouches for its output. its program
    /// reaches whatever the caller can, ports on this machine and abstract sockets included.
    Callers,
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

    /// a slot for a fetch, as [`Sandbox::slot`] makes one, whose programs run in the caller's
    /// network.
    pub fn fetching_slot(&self, view: View) -> Slot {
        self.slot_in(view, Network::Callers)
    }

    /// a build slot's sandbox, which keeps its namespaces, its root and its `view` from its first
    /// run until it's dropped or starts again, and changes the root between runs by what each run
    /// binds differently. it empties the view, and puts it back as it first was, before every run
    /// but the first, so nothing a run leaves there reaches the next.
    pub fn slot(&self, view: View) -> Slot {
        self.slot_in(view, Network::Own)
    }

    fn slot_in(&self, view: View, network: Network) -> Slot {
        #[cfg(not(target_os = "linux"))]
        let _ = network;
        Slot {
            #[cfg(target_os = "linux")]
            inner: linux::Slot::new(self.root.clone(), view, network),
            #[cfg(not(target_os = "linux"))]
            _view: view,
        }
    }

    /// whether a run can set itself up here, found by setting a slot and a run up the way every
    /// one is, with no program. so a restriction that lets one step through and stops a later one,
    /// as AppArmor's on Ubuntu does, is caught as surely as one that refuses the first.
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

/// a build slot's sandbox, as [`Sandbox::slot`] makes it. dropping it ends its namespaces and
/// every process in them, which the kernel finishes after the drop. [`Slot::end_all`] waits for
/// that.
#[derive(Debug)]
pub struct Slot {
    #[cfg(target_os = "linux")]
    inner: linux::Slot,
    #[cfg(not(target_os = "linux"))]
    _view: View,
}

impl Slot {
    /// runs `spec` in the slot and waits for it, telling `watch`, if any, when the program writes
    /// its line. the spec is taken whole, since working out the run moves it off the runtime's
    /// threads. a run that fails to set up, or whose future is dropped, ends the slot, and every
    /// later run on it fails. one whose program changed a bind it could reach, or moved its
    /// output's, has the slot start again with new namespaces and a new view. one whose program
    /// only failed leaves it as it was.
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

    /// ends every slot of `slots` as dropping it does, and waits until every process their runs
    /// started is gone, so whatever they could write can then be removed. every slot is ended
    /// before any is waited for. it blocks, and frees what the slots held where it runs, so async
    /// code calls it off the runtime's workers, once for every slot it's done with.
    pub fn end_all(slots: impl IntoIterator<Item = Slot>) {
        #[cfg(target_os = "linux")]
        linux::Slot::end_all(slots.into_iter().map(|slot| slot.inner));
        #[cfg(not(target_os = "linux"))]
        drop(slots.into_iter().collect::<Vec<_>>());
    }
}
