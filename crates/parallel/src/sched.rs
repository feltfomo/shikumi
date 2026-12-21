//! the kernel scheduler's account of a thread, its time on a CPU and its time waiting on a run
//! queue as its schedstat gives them, a process's or thread's `stat` line, and where a process's
//! start falls on the monotonic clock.

use std::num::NonZeroU64;

use shikumi_contract::Schedstat;

/// this thread's id, read once per thread.
#[cfg(target_os = "linux")]
pub fn thread_id() -> Option<u32> {
    thread_local! {
        static TID: std::cell::OnceCell<Option<u32>> = const { std::cell::OnceCell::new() };
    }
    TID.try_with(|tid| {
        // SAFETY: gettid takes nothing and can't fail.
        *tid.get_or_init(|| u32::try_from(unsafe { libc::gettid() }).ok())
    })
    .ok()
    .flatten()
}

#[cfg(not(target_os = "linux"))]
pub fn thread_id() -> Option<u32> {
    None
}

/// this thread's counters, or none where the kernel gives none.
#[cfg(target_os = "linux")]
pub fn thread_counters() -> Option<Schedstat> {
    use std::os::unix::fs::FileExt;

    // opened once per thread, on that thread, since /proc/thread-self names the thread that opens
    // it. a thread whose open failed doesn't try again.
    struct Reader {
        file: std::fs::File,
        thread: u32,
    }
    thread_local! {
        static READER: std::cell::OnceCell<Option<Reader>> = const { std::cell::OnceCell::new() };
    }
    READER
        .try_with(|reader| {
            let reader = reader
                .get_or_init(|| {
                    let file = std::fs::File::open("/proc/thread-self/schedstat").ok()?;
                    Some(Reader {
                        file,
                        thread: thread_id()?,
                    })
                })
                .as_ref()?;
            // three counters of at most 20 digits each, their spaces and the newline.
            let mut text = [0u8; 64];
            let length = reader.file.read_at(&mut text, 0).ok()?;
            parse(text.get(..length)?, reader.thread)
        })
        .ok()
        .flatten()
}

#[cfg(not(target_os = "linux"))]
pub fn thread_counters() -> Option<Schedstat> {
    None
}

fn parse(text: &[u8], thread: u32) -> Option<Schedstat> {
    let (on_cpu_ns, run_delay_ns) = schedstat(text)?;
    Some(Schedstat {
        on_cpu_ns,
        run_delay_ns,
        thread: Some(thread),
    })
}

/// a process's or thread's `stat` line split into its name and the fields after it, proc(5)'s
/// third, the state, first (Linux v7.3.1, Documentation/filesystems/proc.rst, table 1-4). the name
/// is in parentheses and may hold spaces and parentheses itself, so it ends at the last `)`.
pub fn stat_fields(stat: &[u8]) -> Option<(&[u8], impl Iterator<Item = &[u8]>)> {
    let open = stat.iter().position(|&byte| byte == b'(')?;
    let close = stat.iter().rposition(|&byte| byte == b')')?;
    let name = stat.get(open + 1..close)?;
    let fields = stat
        .get(close + 1..)?
        .split(u8::is_ascii_whitespace)
        .filter(|field| !field.is_empty());
    Some((name, fields))
}

/// the first two fields of a thread's schedstat line, time on a CPU then time waiting on a run
/// queue, in nanoseconds (Linux v7.3.1, Documentation/scheduler/sched-stats.rst,
/// "/proc/<pid>/schedstat").
pub fn schedstat(text: &[u8]) -> Option<(u64, u64)> {
    let mut fields = text
        .split(|byte| byte.is_ascii_whitespace())
        .filter(|field| !field.is_empty());
    let mut number = || -> Option<u64> {
        let field = fields.next()?;
        field.iter().try_fold(0u64, |sum, byte| {
            let digit = byte.checked_sub(b'0').filter(|digit| *digit < 10)?;
            sum.checked_mul(10)?.checked_add(u64::from(digit))
        })
    };
    Some((number()?, number()?))
}

/// how a process's start, which procfs gives in clock ticks since boot, reads on the monotonic
/// clock. it holds the ticks in a second, and how far the boot clock, which also counts time
/// suspended, ran ahead of the monotonic clock as this was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartClock {
    pub ticks_per_second: u64,
    pub boot_ahead_ns: u64,
}

impl StartClock {
    /// the tick `ticks` since boot names, as the stretch of the monotonic clock it covers, since a
    /// start is known only to the tick it fell in.
    pub fn monotonic(self, ticks: u64) -> Option<(u64, u64)> {
        let tick_ns = 1_000_000_000u64.checked_div(self.ticks_per_second)?;
        let start = ticks
            .checked_mul(tick_ns)?
            .checked_sub(self.boot_ahead_ns)?;
        Some((start, start.checked_add(tick_ns)?))
    }
}

/// a clock [`start_clock`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clock {
    Monotonic,
    Boot,
}

impl Clock {
    fn as_str(self) -> &'static str {
        match self {
            Self::Monotonic => "monotonic",
            Self::Boot => "boot",
        }
    }
}

/// why [`start_clock`] gave no [`StartClock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartClockError {
    /// `sysconf(_SC_CLK_TCK)` gave this, not a positive count.
    Ticks(libc::c_long),
    /// reading this clock failed, as the error says.
    Read { clock: Clock, error: String },
    /// the boot clock read behind the monotonic clock read before it, which the kernel's boot
    /// offset rules out.
    BootBehind { boot_ns: u64, monotonic_ns: u64 },
    /// the platform has no boot clock to read.
    Unsupported,
}

impl std::fmt::Display for StartClockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ticks(ticks) => write!(f, "the clock ticks in a second read as {ticks}"),
            Self::Read { clock, error } => {
                write!(f, "reading the {} clock failed: {error}", clock.as_str())
            }
            Self::BootBehind {
                boot_ns,
                monotonic_ns,
            } => write!(
                f,
                "the boot clock read {boot_ns} ns, behind the monotonic clock's {monotonic_ns} ns \
                 read before it"
            ),
            Self::Unsupported => write!(f, "this platform has no boot clock to read"),
        }
    }
}

/// the kernel's clock ticks in a second, which procfs counts a process's start and CPU times in.
#[cfg(target_os = "linux")]
pub fn ticks_per_second() -> Result<NonZeroU64, StartClockError> {
    // SAFETY: sysconf reads the named setting and nothing else.
    checked_ticks(unsafe { libc::sysconf(libc::_SC_CLK_TCK) })
}

/// a `/proc/stat` cpu line's busy ticks from its fields after the name, as user and system time:
/// user and nice are user time, system, irq and softirq system time, and idle, iowait and steal
/// are left out. every reader of /proc/stat charges busy time this way.
pub fn busy_ticks(fields: impl Iterator<Item = u64>) -> (u64, u64) {
    let mut busy = (0, 0);
    for (index, ticks) in fields.take(7).enumerate() {
        match index {
            0 | 1 => busy.0 += ticks,
            2 | 5 | 6 => busy.1 += ticks,
            _ => {}
        }
    }
    busy
}

#[cfg(not(target_os = "linux"))]
pub fn ticks_per_second() -> Result<NonZeroU64, StartClockError> {
    Err(StartClockError::Unsupported)
}

fn checked_ticks(ticks: libc::c_long) -> Result<NonZeroU64, StartClockError> {
    u64::try_from(ticks)
        .ok()
        .and_then(NonZeroU64::new)
        .ok_or(StartClockError::Ticks(ticks))
}

/// the machine's [`StartClock`] now, or what kept it from being read.
#[cfg(target_os = "linux")]
pub fn start_clock() -> Result<StartClock, StartClockError> {
    start_clock_from(ticks_per_second()?, clock_ns)
}

#[cfg(not(target_os = "linux"))]
pub fn start_clock() -> Result<StartClock, StartClockError> {
    Err(StartClockError::Unsupported)
}

/// where processes are read, and how their starts read on the monotonic clock. it's this
/// machine's, which a binary makes once for every reader, or one a test plants.
#[derive(Debug, Clone)]
pub struct Procfs {
    pub root: std::path::PathBuf,
    pub clock: Result<StartClock, StartClockError>,
}

impl Procfs {
    /// this machine's `/proc` and start clock.
    pub fn here() -> Self {
        Self {
            root: std::path::PathBuf::from("/proc"),
            clock: start_clock(),
        }
    }

    /// one with no process in it and no clock, which reads nothing of any machine, for a reader
    /// no binary gave its host's.
    pub fn nowhere() -> Self {
        Self {
            root: std::path::PathBuf::new(),
            clock: Err(StartClockError::Unsupported),
        }
    }
}

/// a [`StartClock`] from the clock ticks in a second and `read`, which reads one clock.
fn start_clock_from(
    ticks: NonZeroU64,
    mut read: impl FnMut(Clock) -> Result<u64, StartClockError>,
) -> Result<StartClock, StartClockError> {
    let ticks_per_second = ticks.get();
    // the boot clock is the monotonic clock plus an offset that only grows, by each suspend's
    // length (Linux v7.3, kernel/time/timekeeping.c, `tk_update_sleep_time` and
    // `__timekeeping_inject_sleeptime`), so a boot reading taken after a monotonic one is never
    // behind it. read the other way round on a machine that never suspended, the two are equal and
    // the later monotonic read is ahead.
    let monotonic_ns = read(Clock::Monotonic)?;
    let boot_ns = read(Clock::Boot)?;
    Ok(StartClock {
        ticks_per_second,
        boot_ahead_ns: boot_ns
            .checked_sub(monotonic_ns)
            .ok_or(StartClockError::BootBehind {
                boot_ns,
                monotonic_ns,
            })?,
    })
}

#[cfg(target_os = "linux")]
fn clock_ns(clock: Clock) -> Result<u64, StartClockError> {
    let id = match clock {
        Clock::Monotonic => libc::CLOCK_MONOTONIC,
        Clock::Boot => libc::CLOCK_BOOTTIME,
    };
    crate::read_clock(id).map_err(|error| StartClockError::Read { clock, error })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schedstat_line_gives_its_first_two_counters() {
        assert_eq!(
            parse(b"1398053 128210 1\n", 7),
            Some(Schedstat {
                on_cpu_ns: 1_398_053,
                run_delay_ns: 128_210,
                thread: Some(7),
            })
        );
        assert_eq!(parse(b"12 x 1\n", 7), None);
        assert_eq!(parse(b"12\n", 7), None);
        assert_eq!(parse(b"99999999999999999999 1 1\n", 7), None);
    }

    // a name may hold spaces and parentheses, so the fields start after its last `)`, the state
    // first. a line with no name is no line.
    #[test]
    fn a_stat_line_s_fields_start_after_its_name_s_last_parenthesis() {
        let (name, fields) = stat_fields(b"42 (a (b) c) S 1  7\n").unwrap();
        assert_eq!(name, b"a (b) c");
        assert_eq!(fields.collect::<Vec<_>>(), [&b"S"[..], b"1", b"7"]);
        assert!(stat_fields(b"42 S 1\n").is_none());
    }

    // on a machine that never suspended the boot clock equals the monotonic clock, and both move
    // on between two reads, here 100 ns apart. the clock still comes back, the boot clock no
    // further ahead than the time between the reads.
    #[test]
    fn two_equal_clocks_read_one_after_the_other_give_a_start_clock() {
        let mut now = 0u64;
        let clock = start_clock_from(NonZeroU64::new(100).unwrap(), |_| {
            now += 100;
            Ok(now)
        });
        assert_eq!(
            clock,
            Ok(StartClock {
                ticks_per_second: 100,
                boot_ahead_ns: 100,
            })
        );
    }

    // each refusal says what failed, the tick count or which clock's read. it never names the
    // kernel's boot clock as missing when it was read.
    #[test]
    fn a_start_clock_that_cant_be_read_says_what_failed() {
        let refused = |ticks, read: &dyn Fn(Clock) -> Result<u64, StartClockError>| {
            checked_ticks(ticks)
                .and_then(|ticks| start_clock_from(ticks, read))
                .unwrap_err()
                .to_string()
        };
        assert_eq!(
            refused(0, &|_| Ok(1)),
            "the clock ticks in a second read as 0"
        );
        assert_eq!(
            refused(100, &|clock| match clock {
                Clock::Boot => Err(StartClockError::Read {
                    clock,
                    error: "Invalid argument (os error 22)".to_owned(),
                }),
                Clock::Monotonic => Ok(1),
            }),
            "reading the boot clock failed: Invalid argument (os error 22)"
        );
    }

    #[test]
    fn a_start_in_ticks_is_the_monotonic_stretch_of_its_tick() {
        let clock = StartClock {
            ticks_per_second: 100,
            boot_ahead_ns: 2_000_000_000,
        };
        assert_eq!(clock.monotonic(250), Some((500_000_000, 510_000_000)));
        // a tick before the monotonic clock began reads as no time on it.
        assert_eq!(clock.monotonic(150), None);
        assert_eq!(
            StartClock {
                ticks_per_second: 0,
                boot_ahead_ns: 0
            }
            .monotonic(1),
            None
        );
    }
}
