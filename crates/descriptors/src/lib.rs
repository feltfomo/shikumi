//! a process's room for open descriptors: its soft limit on them, raised to the hard limit and
//! given back to every program the process starts, and its descriptor table, grown once while the
//! process has one thread.
//!
//! why a build does each, and in which order it starts, is in docs/explanation/architecture.md,
//! under Execution.

use std::fmt;
use std::num::NonZeroUsize;
use std::sync::OnceLock;

use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

/// the limit the session gave this process, kept by the first [`raise_limit`].
static STARTED: OnceLock<Limit> = OnceLock::new();

/// where [`setting_its_own_limit`] hands a program the session's soft limit, since that program
/// starts at its starter's raised limit and would otherwise take that for the session's.
const SESSION_SOFT: &str = "SHIKUMI_SESSION_NOFILE";

/// the table's size: a bound several times what the largest workspace Shikumi is designed for holds
/// open, which costs the process about half a MiB of kernel memory. the counts it rests on are in
/// docs/records/descriptor-table.md.
const TABLE: usize = 1 << 16;

/// a limit on how many descriptors a process may hold open, its soft and hard values; none is no
/// limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub soft: Option<u64>,
    pub hard: Option<u64>,
}

impl Limit {
    /// this process's limit now.
    pub fn now() -> Self {
        let Rlimit { current, maximum } = getrlimit(Resource::Nofile);
        Self {
            soft: current,
            hard: maximum,
        }
    }

    /// the limit as `setrlimit` takes it, soft then hard, no limit being `RLIM_INFINITY`, which is
    /// all ones on Linux.
    pub fn raw(self) -> (u64, u64) {
        let raw = |value: Option<u64>| value.unwrap_or(u64::MAX);
        (raw(self.soft), raw(self.hard))
    }

    fn rlimit(self) -> Rlimit {
        Rlimit {
            current: self.soft,
            maximum: self.hard,
        }
    }
}

/// how a limit's value reads in a message.
pub fn shown(value: Option<u64>) -> String {
    value.map_or_else(|| "none".to_owned(), |value| value.to_string())
}

/// what raising the limit did.
#[derive(Debug)]
pub struct Raised {
    /// the limit the session gave the process, as [`raise_limit`] keeps it.
    pub started: Limit,
    /// why the soft limit couldn't be raised, such as a container that refuses it; the process
    /// goes on at the limit it started with.
    pub refused: Option<std::io::Error>,
}

/// raises this process's soft limit to its hard one, and keeps the limit the session gave it for
/// the programs it starts, which [`give_back`] gives them: the limit it started with, or, started
/// by [`setting_its_own_limit`], the soft limit its starter's session gave. a later call keeps the
/// first's.
pub fn raise_limit() -> Raised {
    let now = Limit::now();
    let started = *STARTED.get_or_init(|| session(now));
    let refused = if now.soft == now.hard {
        None
    } else {
        setrlimit(
            Resource::Nofile,
            Limit {
                soft: now.hard,
                ..now
            }
            .rlimit(),
        )
        .err()
        .map(std::io::Error::from)
    };
    Raised { started, refused }
}

/// the limit the session gave a process whose limit is `now`: the soft limit its starter handed
/// down, under its hard limit, or `now` where none was handed down or it doesn't read as one.
fn session(now: Limit) -> Limit {
    let handed = std::env::var(SESSION_SOFT)
        .ok()
        .and_then(|soft| match soft.as_str() {
            "none" => Some(None),
            soft => soft.parse::<u64>().ok().map(Some),
        });
    let Some(soft) = handed else {
        return now;
    };
    let soft = match (soft, now.hard) {
        (Some(soft), Some(hard)) => Some(soft.min(hard)),
        (soft, None) => soft,
        (None, hard) => hard,
    };
    Limit { soft, ..now }
}

/// the limit a program this process starts gets: the soft limit the session gave it, under the
/// hard limit it has now. none while the process's soft limit is the session's, or before
/// [`raise_limit`], so its programs inherit it as it is.
pub fn given_back() -> Option<Limit> {
    let started = *STARTED.get()?;
    let now = Limit::now();
    (now.soft != started.soft).then_some(Limit {
        soft: started.soft,
        hard: now.hard,
    })
}

/// a command for `program`, which starts with [`given_back`]'s limit, so it sees the limit the
/// session gave this process. every program this process starts is made here or by
/// [`setting_its_own_limit`]; async code converts it with tokio's `From`. with a limit to give
/// back, the command carries a hook between fork and exec, so std starts it by forking this
/// process rather than spawning it, which copies the process's page tables on the calling thread
/// (`library/std/src/sys/process/unix/unix.rs` in rust-lib-src of rustc 1.99.0); with none, it
/// carries no hook.
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    // the hook gives the limit back itself, so the program reads none handed down.
    command.env_remove(SESSION_SOFT);
    give_back(&mut command);
    command
}

/// the programs a Shikumi process starts that make their own room for descriptors as they start,
/// so none is given back a limit: whatever it got, it raises.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetsItsOwnLimit {
    /// `shikumi ingest`, a worktree's owner or its remover, which raises its limit before
    /// anything else.
    Ingest,
}

/// a command for `program`, one of [`SetsItsOwnLimit`]'s, with no limit given back, so it carries
/// no hook of this crate's and std can spawn it. the soft limit [`given_back`] would give goes in
/// its environment instead, which its own [`raise_limit`] keeps for the programs it starts.
pub fn setting_its_own_limit(
    program: impl AsRef<std::ffi::OsStr>,
    _sets: SetsItsOwnLimit,
) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    match given_back() {
        Some(limit) => command.env(SESSION_SOFT, shown(limit.soft)),
        None => command.env_remove(SESSION_SOFT),
    };
    command
}

fn give_back(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    let Some(limit) = given_back() else {
        return;
    };
    let rlimit = limit.rlimit();
    let set = move || setrlimit(Resource::Nofile, rlimit).map_err(std::io::Error::from);
    // SAFETY: the hook runs in the child between fork and exec, and makes one system call through
    // rustix's raw syscalls, on a value made before the fork; it allocates nothing and touches no
    // lock.
    unsafe { command.pre_exec(set) };
}

/// whether an error the system gave, as its errno, says the process ran out of descriptors.
pub fn ran_out(errno: i32) -> bool {
    errno == rustix::io::Errno::MFILE.raw_os_error()
}

/// how many descriptors this process can hold open without its table growing: its soft limit, or
/// the table [`grow_table`] grows, whichever is less. work that holds many open at once, such as
/// an adder's locks, sizes itself from this.
pub fn room() -> usize {
    let soft = Limit::now().soft.map_or(usize::MAX, |soft| {
        usize::try_from(soft).unwrap_or(usize::MAX)
    });
    TABLE.min(soft)
}

/// what a build that ran out of descriptors says: the limit it ran at, the most it may be raised
/// to, and how to raise that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RanOut(pub Limit);

impl fmt::Display for RanOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the build ran out of open descriptors at its soft limit of {}, and its hard limit of {} \
             is as far as the build may raise that. raise the hard limit on open files where the \
             session starts, such as with `LimitNOFILE=` in its systemd unit or `nofile` in \
             /etc/security/limits.conf, and build again",
            shown(self.0.soft),
            shown(self.0.hard)
        )
    }
}

/// what growing the table did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grown {
    /// how many descriptors the table holds.
    pub size: usize,
    /// how many threads the process had as the table grew: one, for a growth that waited no grace
    /// period.
    pub threads: Option<NonZeroUsize>,
}

/// grows this process's descriptor table to [`TABLE`], or as far as the soft limit on open
/// descriptors allows. Linux grows a table that threads share only after an RCU grace period
/// (`expand_fdtable` in fs/file.c, v7.3), so this has to run before the process starts a second
/// thread; [`Grown::threads`] says whether it did.
pub fn grow_table() -> std::io::Result<Grown> {
    let threads = threads();
    let size = room();
    let Some(last) = size.checked_sub(1) else {
        return Ok(Grown { size, threads });
    };
    let last = i32::try_from(last).unwrap_or(i32::MAX);
    let null = std::fs::File::open("/dev/null")?;
    // a descriptor numbered at the table's last place makes the kernel grow the table to hold it,
    // and closing it leaves the table as large.
    drop(rustix::io::fcntl_dupfd_cloexec(&null, last)?);
    Ok(Grown { size, threads })
}

/// how many threads this process has, where the system says.
fn threads() -> Option<NonZeroUsize> {
    let tasks = std::fs::read_dir("/proc/self/task").ok()?;
    NonZeroUsize::new(tasks.count())
}
