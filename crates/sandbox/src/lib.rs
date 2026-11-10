//! the owned sandbox: Shikumi runs a unit's program itself, in unprivileged namespaces it sets up,
//! where the program sees only what it's given: its declared inputs bound read-only, its output
//! directory, a few device nodes and a private root on tmpfs. there's no network, no view of the
//! host's processes and no way to gain privileges. this crate doesn't know what a unit, an action
//! or a store path is; the engine decides what to bind.
//!
//! it runs on Linux only. macOS has no per-unit sandbox, since no Seatbelt profile provides one,
//! so there [`Sandbox::probe`] says it's unavailable and every unit runs as a derivation. what a
//! run sees and what outlives it are in docs/explanation/architecture.md, under Execution.

mod cause;
#[cfg(target_os = "linux")]
mod linux;

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;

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
    /// under an earlier bind's lands inside that one: a writable host directory bound at the
    /// store's directory, then each input bound into it, gives a program a store it can write its
    /// output into with nothing in it but its inputs.
    pub binds: Vec<Bind>,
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

/// monotonic-clock readings around one run: when the sandbox's process started, when its setup
/// ended and the program was about to start, and when the run was seen to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Times {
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

/// the owned sandbox, rooted at an empty host directory each run mounts its private root on. every
/// run mounts its own in its own mount namespace, so runs side by side share the directory.
#[derive(Debug, Clone)]
pub struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    /// `root` must be an empty directory the caller owns.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// runs `spec` and waits for it, telling `watch`, if any, when the program writes its line.
    /// dropping the future kills the run's whole process tree. the spec is taken whole, since
    /// preparing the run moves it off the runtime's threads.
    pub async fn run(&self, spec: Spec, watch: Option<Watch>) -> Result<Ran, SandboxError> {
        #[cfg(target_os = "linux")]
        {
            linux::run(&self.root, spec, linux::Mode::Run, watch).await
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (spec, watch);
            Err(SandboxError::Setup(Cause::Platform))
        }
    }

    /// whether a run can set itself up here, found by setting one up the way every run does, with
    /// no program: a restriction that lets one step through and stops a later one, as AppArmor's
    /// on Ubuntu does, is caught as surely as one that refuses the first.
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
