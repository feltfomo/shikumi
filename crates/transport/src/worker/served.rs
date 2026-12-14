//! when each of a store's connections was opened, the process's connections still open to daemons
//! here, and which daemon process served each of a store's, found once, from procfs, as a process
//! that keeps a trace ends, never on the path of the operations they served.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use shikumi_contract::{ProcRead, SchedClass};
use shikumi_parallel::sched::{StartClock, StartClockError};

/// when a connection was opened, on the monotonic clock: as its open began, once its socket or ssh
/// process was connected, and once the daemon answered its greeting; and whether it's still open.
#[derive(Debug)]
pub(crate) struct Opening {
    /// unique in the process, so [`Local`] can name it.
    id: u64,
    pub(crate) began_ns: u64,
    pub(crate) connected_ns: u64,
    pub(crate) greeted_ns: u64,
    pub(crate) open: AtomicBool,
}

impl Opening {
    pub(crate) fn new(began_ns: u64, connected_ns: u64, greeted_ns: u64) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            began_ns,
            connected_ns,
            greeted_ns,
            open: AtomicBool::new(true),
        }
    }
}

/// a connection's [`Opening`], in `local` while it's open when the connection is to a daemon here,
/// and marked closed, and taken out of `local`, as the connection is dropped.
#[derive(Debug)]
pub(crate) struct Opened {
    pub(crate) opening: Arc<Opening>,
    local: Option<Arc<Local>>,
}

impl Opened {
    pub(crate) fn new(opening: Opening, local: Option<Arc<Local>>) -> Self {
        let opening = Arc::new(opening);
        if let Some(local) = &local {
            local.lock().insert(opening.id, opening.clone());
        }
        Self { opening, local }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        self.opening.open.store(false, Ordering::Release);
        if let Some(local) = &self.local {
            local.lock().remove(&self.opening.id);
        }
    }
}

/// every connection this process has open to a daemon on this machine, whichever of its stores
/// holds it. a daemon serves the process with a process of its own for each such connection, so
/// it's against all of these that a store's read pairs the processes it finds: a process may hold
/// more than one store, as the conformance harness's memory child holds its own beside each
/// build's.
#[derive(Debug, Default)]
pub(crate) struct Local(Mutex<HashMap<u64, Arc<Opening>>>);

impl Local {
    /// this process's, which every store opening connections to a daemon here keeps them in.
    pub(crate) fn process() -> Arc<Self> {
        static PROCESS: OnceLock<Arc<Local>> = OnceLock::new();
        PROCESS.get_or_init(Arc::default).clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Opening>>> {
        self.0
            .lock()
            .expect("no panic holds the local connections' lock")
    }

    /// each open connection's id, in the order the connections were connected, which is the order
    /// the daemon accepted them.
    fn connected(&self) -> Vec<u64> {
        let mut open: Vec<(u64, u64)> = self
            .lock()
            .values()
            .map(|opening| (opening.connected_ns, opening.id))
            .collect();
        open.sort_unstable();
        open.into_iter().map(|(_, id)| id).collect()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

/// past this many openings kept, a store that nothing reads, such as one living across many
/// builds, keeps only the openings of connections still open.
const KEPT: usize = 4096;

/// the openings of a store's connections that greeted their daemon, until they're read.
#[derive(Debug, Default)]
pub(crate) struct Openings(Mutex<Kept>);

#[derive(Debug, Default)]
struct Kept {
    openings: Vec<Arc<Opening>>,
    /// how many openings the next sweep for closed ones waits for: [`KEPT`], or twice what the
    /// last sweep left, so a sweep runs only once as many openings have come since the one
    /// before as it found still open, and each keep's share of the sweeps stays constant.
    sweep_at: usize,
    /// how many sweeps have run, for a test to count.
    #[cfg(test)]
    sweeps: usize,
}

impl Openings {
    pub(crate) fn keep(&self, opening: Arc<Opening>) {
        let mut kept = self.0.lock().expect("no panic holds the openings' lock");
        if kept.openings.len() >= kept.sweep_at.max(KEPT) {
            kept.openings
                .retain(|kept| kept.open.load(Ordering::Acquire));
            kept.sweep_at = kept.openings.len().saturating_mul(2);
            #[cfg(test)]
            {
                kept.sweeps += 1;
            }
        }
        kept.openings.push(opening);
    }

    fn take(&self) -> Vec<Arc<Opening>> {
        std::mem::take(
            &mut self
                .0
                .lock()
                .expect("no panic holds the openings' lock")
                .openings,
        )
    }
}

/// a connection a store opened, its times on the monotonic clock, and the daemon process that
/// served it where one could be told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedConnection {
    pub began_ns: u64,
    pub connected_ns: u64,
    pub greeted_ns: u64,
    pub served: Option<Served>,
}

/// a daemon process as it was read: its id, the clock tick it started in as a stretch of the
/// monotonic clock, its threads' time on a CPU and waiting for one over its life so far, and its
/// scheduling class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Served {
    pub pid: u32,
    pub started_ns: (u64, u64),
    pub on_cpu_ns: u64,
    pub run_delay_ns: u64,
    pub class: SchedClass,
}

/// a store's connections since they were last read, with this process's own class beside them,
/// and what the match of open connections to processes had to go on: how many connections the
/// process had open to daemons here, any of its stores', or over `ssh-ng` the store's own still
/// open, and how many processes serving this one were found, read whole or not, so a match that
/// didn't happen says which side differed. the processes are none over `ssh-ng`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connections {
    pub class: Option<SchedClass>,
    pub opened: Vec<OpenedConnection>,
    pub open: u32,
    pub found: u32,
    pub unread: Vec<UnreadProcess>,
    /// the daemon processes in none of the forms a pinned implementation gives a connection's
    /// process, any client's.
    pub other_form: u32,
}

/// a process found serving this one that couldn't be read whole: the read that failed, and what
/// failed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadProcess {
    pub pid: u32,
    pub read: ProcRead,
    pub error: String,
}

/// where processes are read, and how their starts read on the monotonic clock.
#[derive(Debug, Clone)]
pub(crate) struct Procfs {
    pub(crate) root: PathBuf,
    pub(crate) clock: Result<StartClock, StartClockError>,
}

impl Procfs {
    /// this machine's.
    pub(crate) fn here() -> Self {
        Self {
            root: PathBuf::from("/proc"),
            clock: shikumi_parallel::sched::start_clock(),
        }
    }
}

/// `openings`, read once, each still open given the process here that served it when the
/// connections are to a daemon here, kept in `local`. the processes serving `client` are told
/// apart from each other only by the order they started in, which is the order their connections
/// were accepted, whichever store opened them; when as many are found as `local` holds, and every
/// one was read whole, the two orders are matched, and otherwise none is, rather than any guessed.
/// over `ssh-ng` no process here serves them, and what's open is the store's own.
pub(crate) fn read(
    procfs: &Procfs,
    client: u32,
    openings: &Openings,
    local: Option<&Local>,
) -> Connections {
    let openings = openings.take();
    let (
        open,
        Serving {
            mut processes,
            unread,
            other_form,
        },
    ) = match local {
        Some(local) => (local.connected(), serving(procfs, client)),
        None => (
            openings
                .iter()
                .filter(|opening| opening.open.load(Ordering::Acquire))
                .map(|opening| opening.id)
                .collect(),
            Serving::default(),
        ),
    };
    processes.sort_by_key(|(ticks, served)| (*ticks, served.pid));
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let (open_count, found) = (count(open.len()), count(processes.len()));
    let mut served = vec![None; openings.len()];
    if open.len() == processes.len() && unread.is_empty() {
        let mine: HashMap<u64, usize> = openings
            .iter()
            .enumerate()
            .map(|(at, opening)| (opening.id, at))
            .collect();
        for (id, (_, process)) in open.into_iter().zip(processes) {
            if let Some(at) = mine.get(&id) {
                served[*at] = Some(process);
            }
        }
    }
    Connections {
        open: open_count,
        found,
        unread,
        other_form,
        class: stat(&procfs.root.join(client.to_string()))
            .ok()
            .map(|stat| stat.class),
        opened: openings
            .iter()
            .zip(served)
            .map(|(opening, served)| OpenedConnection {
                began_ns: opening.began_ns,
                connected_ns: opening.connected_ns,
                greeted_ns: opening.greeted_ns,
                served,
            })
            .collect(),
    }
}

/// what procfs listed of the daemon's processes.
#[derive(Default)]
struct Serving {
    /// each process serving the client that could be read whole, with the tick it started in.
    processes: Vec<(u64, Served)>,
    /// each more that serves it and couldn't be.
    unread: Vec<UnreadProcess>,
    other_form: u32,
}

/// the daemon's processes procfs lists for `client`.
fn serving(procfs: &Procfs, client: u32) -> Serving {
    let Ok(entries) = std::fs::read_dir(&procfs.root) else {
        return Serving::default();
    };
    let mut unread = Vec::new();
    let mut other_form = 0u32;
    let processes = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
            let dir = entry.path();
            let cmdline = std::fs::read(dir.join("cmdline")).ok()?;
            if !serves(&cmdline, client) {
                other_form += u32::from(in_other_form(&cmdline));
                return None;
            }
            let whole = (|| {
                let stat = stat(&dir)?;
                let (on_cpu_ns, run_delay_ns) = counters(&dir)?;
                let started_ns = started(&procfs.clock, stat.started_ticks)?;
                Ok((
                    stat.started_ticks,
                    Served {
                        pid,
                        started_ns,
                        on_cpu_ns,
                        run_delay_ns,
                        class: stat.class,
                    },
                ))
            })();
            whole
                .map_err(|(read, error)| unread.push(UnreadProcess { pid, read, error }))
                .ok()
        })
        .collect();
    Serving {
        processes,
        unread,
        other_form,
    }
}

/// whether `cmdline` is a daemon's process in none of the forms the pinned implementations give a
/// connection's process or their listening daemon: a program named for the daemon, such as a
/// later CppNix's `nix-daemon.worker-<pid> --stdio`, whose arguments aren't `--for` and a pid, a
/// bare pid, `--daemon`, `--for-socket-activation` or none.
fn in_other_form(cmdline: &[u8]) -> bool {
    let mut arguments = cmdline.split(|byte| *byte == 0);
    let program = arguments.next().unwrap_or_default();
    let name = program
        .rsplit(|byte| *byte == b'/')
        .next()
        .unwrap_or_default();
    if !name.starts_with(b"nix-daemon") {
        return false;
    }
    let first = arguments.next().unwrap_or_default();
    let pinned = first.is_empty()
        || matches!(first, b"--for" | b"--daemon" | b"--for-socket-activation")
        || std::str::from_utf8(first).is_ok_and(|pid| pid.trim().parse::<u32>().is_ok());
    name != b"nix-daemon" || !pinned
}

/// a procfs read that failed, and what failed it.
type Failed = (ProcRead, String);

/// a start tick as the stretch of the monotonic clock it covers, or why it can't be put there.
fn started(clock: &Result<StartClock, StartClockError>, ticks: u64) -> Result<(u64, u64), Failed> {
    let clock = *clock
        .as_ref()
        .map_err(|error| (ProcRead::Clock, error.to_string()))?;
    clock.monotonic(ticks).ok_or_else(|| {
        (
            ProcRead::Clock,
            format!(
                "start tick {ticks} at {} a second, less the boot clock's {} ns lead, isn't on the \
                 monotonic clock",
                clock.ticks_per_second, clock.boot_ahead_ns
            ),
        )
    })
}

/// whether `cmdline` is a daemon process serving `client`'s connection, in each form the pinned
/// implementations give one:
/// - Lix's forking daemon starts it as `nix-daemon --for <pid> --log-level ...`, and a
///   socket-activated instance started as `--for-socket-activation` rewrites that argument in
///   place to `--for`, a NUL, and the pid padded with spaces (Lix 2.95.4 and 2.96.0,
///   lix/nix/daemon.cc, `daemonLoopForSocket` and `daemonInstance`);
/// - CppNix's forked child writes the pid over its first argument, `--daemon` under its systemd
///   unit, padding it with NULs, so it reads `nix-daemon <pid>` (CppNix 2.35.3,
///   src/nix/unix/daemon.cc, the child `startProcess` runs; Determinate 3.24.2, the same file and
///   code).
fn serves(cmdline: &[u8], client: u32) -> bool {
    let mut arguments = cmdline.split(|byte| *byte == 0);
    let program = arguments.next().unwrap_or_default();
    let pid = |argument: Option<&[u8]>| {
        argument
            .and_then(|pid| std::str::from_utf8(pid).ok())
            .and_then(|pid| pid.trim().parse::<u32>().ok())
    };
    program.rsplit(|byte| *byte == b'/').next() == Some(b"nix-daemon".as_slice())
        && match arguments.next() {
            Some(b"--for") => pid(arguments.next()),
            first => pid(first),
        } == Some(client)
}

struct Stat {
    started_ticks: u64,
    class: SchedClass,
}

/// a process's start and class from its `stat` (Linux v7.3.1, Documentation/filesystems/proc.rst,
/// table 1-4: nice the 19th field, start time the 22nd, policy the 41st).
fn stat(dir: &Path) -> Result<Stat, Failed> {
    let path = dir.join("stat");
    let failed = |why: String| (ProcRead::Stat, format!("{}: {why}", path.display()));
    let text = std::fs::read(&path).map_err(|error| failed(error.to_string()))?;
    let parsed = || -> Option<Stat> {
        let (_, fields) = shikumi_parallel::sched::stat_fields(&text)?;
        // the fields after the name start at the third.
        let fields: Vec<&[u8]> = fields.collect();
        let field = |number: usize| -> Option<&str> {
            std::str::from_utf8(fields.get(number.checked_sub(3)?)?).ok()
        };
        Some(Stat {
            started_ticks: field(22)?.parse().ok()?,
            class: SchedClass {
                policy: field(41)?.parse().ok()?,
                nice: field(19)?.parse().ok()?,
            },
        })
    };
    parsed().ok_or_else(|| failed(format!("unparsed: {}", String::from_utf8_lossy(&text))))
}

/// a process's threads' time on a CPU and waiting for one, summed over the threads it has now: a
/// thread that already ended took its counts with it.
fn counters(dir: &Path) -> Result<(u64, u64), Failed> {
    let tasks = dir.join("task");
    let listed = std::fs::read_dir(&tasks)
        .map_err(|error| (ProcRead::Task, format!("{}: {error}", tasks.display())))?;
    let mut summed = (0u64, 0u64);
    for task in listed {
        let task =
            task.map_err(|error| (ProcRead::Task, format!("{}: {error}", tasks.display())))?;
        let path = task.path().join("schedstat");
        let failed = |why: String| (ProcRead::Schedstat, format!("{}: {why}", path.display()));
        let text = std::fs::read(&path).map_err(|error| failed(error.to_string()))?;
        let (on, delay) = shikumi_parallel::sched::schedstat(&text)
            .ok_or_else(|| failed(format!("unparsed: {}", String::from_utf8_lossy(&text))))?;
        summed = (summed.0.saturating_add(on), summed.1.saturating_add(delay));
    }
    Ok(summed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: u32 = 4242;

    // a store nothing reads keeps every opening still open: twice the bound of openings that stay
    // open sweep for closed ones once or twice, not on every keep past the bound, so each keep's
    // share of the sweeps stays constant; and a sweep past the bound drops the closed ones.
    #[test]
    fn openings_that_stay_open_sweep_in_proportion_to_what_they_can_free() {
        let opening = |open: bool| {
            let opening = Opening::new(1, 2, 3);
            opening.open.store(open, Ordering::Release);
            Arc::new(opening)
        };
        let openings = Openings::default();
        for _ in 0..2 * KEPT {
            openings.keep(opening(true));
        }
        let sweeps = openings.0.lock().unwrap().sweeps;
        assert!(sweeps <= 2, "{sweeps} sweeps over {} keeps", 2 * KEPT);
        let closing = Openings::default();
        for _ in 0..KEPT {
            closing.keep(opening(false));
        }
        closing.keep(opening(true));
        assert_eq!(closing.0.lock().unwrap().openings.len(), 1);
    }

    fn clock() -> StartClock {
        StartClock {
            ticks_per_second: 100,
            boot_ahead_ns: 1_000_000_000,
        }
    }

    /// a planted process: pid, command line, start tick, and each thread's counters.
    type Planted<'a> = (u32, &'a [&'a str], u64, &'a [(u64, u64)]);

    /// a procfs with `processes` in it.
    fn procfs(processes: &[Planted<'_>]) -> (tempfile::TempDir, Procfs) {
        let root = tempfile::tempdir().unwrap();
        for process in processes {
            plant(root.path(), process);
        }
        let procfs = Procfs {
            root: root.path().to_owned(),
            clock: Ok(clock()),
        };
        (root, procfs)
    }

    fn plant(root: &Path, (pid, arguments, ticks, threads): &Planted<'_>) {
        let dir = root.join(pid.to_string());
        std::fs::create_dir_all(dir.join("task")).unwrap();
        let mut cmdline = arguments.join("\0").into_bytes();
        cmdline.push(0);
        std::fs::write(dir.join("cmdline"), cmdline).unwrap();
        let mut fields: Vec<String> = (3..=52).map(|_| "0".to_owned()).collect();
        fields[22 - 3] = ticks.to_string();
        fields[19 - 3] = "16".to_owned();
        fields[41 - 3] = "5".to_owned();
        std::fs::write(
            dir.join("stat"),
            format!("{pid} (nix (daemon)) {}\n", fields.join(" ")),
        )
        .unwrap();
        for (at, (on, delay)) in threads.iter().enumerate() {
            let task = dir.join("task").join((pid + 1000 * at as u32).to_string());
            std::fs::create_dir_all(&task).unwrap();
            std::fs::write(task.join("schedstat"), format!("{on} {delay} 3\n")).unwrap();
        }
    }

    /// a connection a store kept in `openings` opened, connected at `connected_ns`, to a daemon
    /// here when `local` is given; open until it's dropped.
    fn connect(openings: &Openings, local: Option<&Arc<Local>>, connected_ns: u64) -> Opened {
        let opened = Opened::new(
            Opening::new(connected_ns - 1, connected_ns, connected_ns + 1),
            local.cloned(),
        );
        openings.keep(opened.opening.clone());
        opened
    }

    // each pinned implementation's process for a connection, in the forms `serves` lists, is
    // found by the client's pid; the listening daemon and another client's process aren't.
    #[test]
    fn each_pinned_daemon_s_process_for_this_client_is_found() {
        const CLIENT: u32 = 41;
        let client = CLIENT.to_string();
        let padded = format!(" {client}                ");
        let (_root, procfs) = procfs(&[
            (
                900,
                &["nix-daemon", "--for", &client, "--log-level", "3"],
                250,
                &[(1, 1)],
            ),
            (901, &["nix-daemon", "--for", &padded], 251, &[(1, 1)]),
            (
                902,
                &["/nix/store/x-nix/bin/nix-daemon", &client, "", "", ""],
                252,
                &[(1, 1)],
            ),
            (903, &["nix-daemon", "--daemon"], 100, &[(1, 1)]),
            (904, &["nix-daemon", "17", "", ""], 253, &[(1, 1)]),
            (905, &["sleep", &client], 254, &[(1, 1)]),
        ]);
        let read = read(
            &procfs,
            CLIENT,
            &Openings::default(),
            Some(&Local::default()),
        );
        assert_eq!(read.found, 3, "{read:?}");
    }

    // a daemon process in none of the pinned forms, such as a later CppNix's
    // `nix-daemon.worker-<pid> --stdio`, is counted apart, so a reading that found none says the
    // daemon's form wasn't one it reads rather than that none served; the pinned forms, the
    // listening daemon and other programs aren't counted.
    #[test]
    fn a_daemon_process_of_a_form_not_read_is_counted_apart() {
        const CLIENT: u32 = 41;
        let client = CLIENT.to_string();
        let (_root, procfs) = procfs(&[
            (900, &["nix-daemon.worker-41", "--stdio"], 250, &[(1, 1)]),
            (901, &["nix-daemon", "--for", &client], 251, &[(1, 1)]),
            (902, &["nix-daemon", "17", "", ""], 252, &[(1, 1)]),
            (903, &["nix-daemon", "--daemon"], 100, &[(1, 1)]),
            (904, &["sleep", &client], 253, &[(1, 1)]),
        ]);
        let read = read(
            &procfs,
            CLIENT,
            &Openings::default(),
            Some(&Local::default()),
        );
        assert_eq!((read.found, read.other_form), (1, 1), "{read:?}");
    }

    #[test]
    fn each_open_connection_is_given_the_daemon_process_that_started_in_its_order() {
        let client = CLIENT.to_string();
        let padded = format!("{client}          ");
        let (_root, procfs) = procfs(&[
            (CLIENT, &["shikumi", "build"], 100, &[(1, 1)]),
            // started second by tick, served the connection connected second.
            (
                900,
                &["/nix/store/x-nix/bin/nix-daemon", "--for", &padded],
                251,
                &[(7_000, 70), (3_000, 30)],
            ),
            (901, &["nix-daemon", "--for", &client], 250, &[(5_000, 50)]),
            // another client's, and a program that isn't the daemon.
            (902, &["nix-daemon", "--for", "17"], 250, &[(1, 1)]),
            (903, &["sleep", "--for", &client], 250, &[(1, 1)]),
        ]);
        let (openings, local) = (Openings::default(), Arc::new(Local::default()));
        let _open = [
            connect(&openings, Some(&local), 2_000_000_000),
            connect(&openings, Some(&local), 1_000_000_000),
        ];
        drop(connect(&openings, Some(&local), 500_000_000));
        let read = read(&procfs, CLIENT, &openings, Some(&local));
        assert_eq!(
            read.class,
            Some(SchedClass {
                policy: 5,
                nice: 16
            })
        );
        let pids: Vec<Option<u32>> = read
            .opened
            .iter()
            .map(|opened| opened.served.map(|served| served.pid))
            .collect();
        assert_eq!(pids, [Some(900), Some(901), None]);
        assert_eq!((read.open, read.found, read.unread.len()), (2, 2, 0));
        let first = read.opened[1].served.unwrap();
        assert_eq!(first.started_ns, (1_500_000_000, 1_510_000_000));
        assert_eq!((first.on_cpu_ns, first.run_delay_ns), (5_000, 50));
        let second = read.opened[0].served.unwrap();
        assert_eq!((second.on_cpu_ns, second.run_delay_ns), (10_000, 100));
        // what's read is read once.
        assert!(
            super::read(&procfs, CLIENT, &openings, Some(&local))
                .opened
                .is_empty()
        );
        // connections over ssh-ng were served by no process here, whatever this machine runs.
        let remote = Openings::default();
        let _remote = [
            connect(&remote, None, 2_000_000_000),
            connect(&remote, None, 1_000_000_000),
        ];
        let remote = super::read(&procfs, CLIENT, &remote, None);
        assert!(remote.opened.iter().all(|opened| opened.served.is_none()));
        assert_eq!(remote.opened.len(), 2);
        assert_eq!((remote.open, remote.found, remote.unread.len()), (2, 0, 0));
    }

    // a process holding two stores to one daemon, as the conformance memory child holds its own
    // beside each build's: the daemon serves the client with a process for every connection of
    // both, and one store's read still gives each of its own connections the process that started
    // in its place among all of them.
    #[test]
    fn a_store_s_connections_are_paired_whatever_else_in_the_process_holds_the_daemon() {
        let client = CLIENT.to_string();
        let command: &[&str] = &["nix-daemon", "--for", &client];
        let planted: Vec<Planted<'_>> = (0..12u32)
            .map(|at| (900 + at, command, 250 + u64::from(at), &[(1, 1)][..]))
            .collect();
        let (_root, procfs) = procfs(&planted);
        let (mine, other) = (Openings::default(), Openings::default());
        let local = Arc::new(Local::default());
        let _open: Vec<Opened> = (0..12u64)
            .map(|at| {
                let store = if at % 2 == 0 { &mine } else { &other };
                connect(store, Some(&local), 1_000_000_000 + at * 100_000_000)
            })
            .collect();
        let read = read(&procfs, CLIENT, &mine, Some(&local));
        let pids: Vec<Option<u32>> = read
            .opened
            .iter()
            .map(|opened| opened.served.map(|served| served.pid))
            .collect();
        assert_eq!(
            pids,
            [900, 902, 904, 906, 908, 910].map(Some),
            "{} open, {} found, {} unread",
            read.open,
            read.found,
            read.unread.len()
        );
    }

    // what another store in the process opens or closes between two reads of this one is met by
    // the second read as it then stands: a connection closed with its process gone and another
    // opened leave this store's new connection its own process, and one closed whose process
    // hasn't yet ended gives it none, with both counts, rather than a neighbour's.
    #[test]
    fn another_store_s_connections_changing_between_reads_give_none_a_wrong_process() {
        let client = CLIENT.to_string();
        let command: &[&str] = &["nix-daemon", "--for", &client];
        let process = |pid: u32| (pid, command, u64::from(pid) - 650, &[(1, 1)][..]);
        let (root, procfs) = procfs(&[process(900), process(901), process(902)]);
        let (mine, other) = (Openings::default(), Openings::default());
        let local = Arc::new(Local::default());
        let pids = |read: &Connections| -> Vec<Option<u32>> {
            read.opened
                .iter()
                .map(|opened| opened.served.map(|served| served.pid))
                .collect()
        };
        let _a0 = connect(&mine, Some(&local), 1_000_000_000);
        let b0 = connect(&other, Some(&local), 1_100_000_000);
        let _a1 = connect(&mine, Some(&local), 1_200_000_000);
        let first = read(&procfs, CLIENT, &mine, Some(&local));
        assert_eq!(pids(&first), [Some(900), Some(902)]);

        drop(b0);
        std::fs::rename(root.path().join("901"), root.path().join("ended-901")).unwrap();
        let b1 = connect(&other, Some(&local), 1_300_000_000);
        plant(root.path(), &process(903));
        let _a2 = connect(&mine, Some(&local), 1_400_000_000);
        plant(root.path(), &process(904));
        let second = read(&procfs, CLIENT, &mine, Some(&local));
        assert_eq!(pids(&second), [Some(904)]);
        assert_eq!((second.open, second.found), (4, 4));

        drop(b1);
        let _a3 = connect(&mine, Some(&local), 1_500_000_000);
        plant(root.path(), &process(905));
        let third = read(&procfs, CLIENT, &mine, Some(&local));
        assert_eq!(pids(&third), [None]);
        assert_eq!((third.open, third.found), (4, 5));
    }

    #[test]
    fn processes_that_dont_match_the_open_connections_one_for_one_are_given_to_none() {
        let client = CLIENT.to_string();
        let (_root, procfs) = procfs(&[
            (900, &["nix-daemon", "--for", &client], 250, &[(1, 1)]),
            (901, &["nix-daemon", "--for", &client], 251, &[(1, 1)]),
        ]);
        let (openings, local) = (Openings::default(), Arc::new(Local::default()));
        let _open = connect(&openings, Some(&local), 1_000_000_000);
        let read = read(&procfs, CLIENT, &openings, Some(&local));
        assert_eq!(read.opened.len(), 1);
        assert_eq!(read.opened[0].served, None);
        assert_eq!(read.class, None);
        assert_eq!((read.open, read.found, read.unread.len()), (1, 2, 0));
    }

    // a process serving this one that can't be read whole is unread, saying which read failed and
    // what failed it: here one with no stat, one whose thread has no schedstat, and one whose start
    // tick, 0, is before the clock's boot offset. with any unread no connection is matched, even
    // where the counts read whole and open would agree.
    #[test]
    fn a_serving_process_that_cant_be_read_whole_says_which_read_failed_and_matches_none() {
        let client = CLIENT.to_string();
        let command: &[&str] = &["nix-daemon", "--for", &client];
        let (root, procfs) = procfs(&[
            (900, command, 250, &[(1, 1)]),
            (902, command, 260, &[(1, 1)]),
            (903, command, 0, &[(1, 1)]),
        ]);
        let unreadable = root.path().join("901");
        std::fs::create_dir_all(&unreadable).unwrap();
        std::fs::write(
            unreadable.join("cmdline"),
            format!("nix-daemon\0--for\0{client}\0"),
        )
        .unwrap();
        std::fs::remove_file(root.path().join("902/task/902/schedstat")).unwrap();
        let (openings, local) = (Openings::default(), Arc::new(Local::default()));
        let _open = connect(&openings, Some(&local), 1_000_000_000);
        let read = read(&procfs, CLIENT, &openings, Some(&local));
        let mut unread = read.unread.clone();
        unread.sort_by_key(|process| process.pid);
        let said: Vec<(u32, ProcRead)> = unread
            .iter()
            .map(|process| (process.pid, process.read))
            .collect();
        assert_eq!(
            said,
            [
                (901, ProcRead::Stat),
                (902, ProcRead::Schedstat),
                (903, ProcRead::Clock)
            ]
        );
        assert!(
            unread[0].error.contains("No such file") && unread[1].error.contains("No such file"),
            "{unread:?}"
        );
        assert!(unread[2].error.contains("tick 0"), "{unread:?}");
        assert_eq!((read.open, read.found), (1, 1));
        assert_eq!(read.opened[0].served, None);
    }
}
