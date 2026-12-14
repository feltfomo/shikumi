//! a thread's whole window from a per-thread capture that kept its switch records: on its CPU,
//! waiting for one, and off it by the kernel chain its last context-switch sample before each
//! switch-out took, with the time no record says anything of as the remainder. it reads any
//! thread a capture followed, the bench's own included, so it isn't tied to a build's trace.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use super::breakdown::chain_to;
use super::script::{Printed, Way, script_printed};

/// what a thread spent a stretch of its window on.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Spent {
    OnCpu,
    /// switched out while it could still run, until it was switched back in.
    WaitingForCpu,
    /// switched out having blocked, by the kernel chain past the scheduler's frames of the last
    /// context-switch sample since it came on.
    Off(String),
    /// switched out having blocked, with no context-switch sample since it came on to name where.
    OffUnsampled,
}

impl std::fmt::Display for Spent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OnCpu => write!(f, "on its CPU"),
            Self::WaitingForCpu => write!(f, "waiting for a CPU"),
            Self::Off(chain) => write!(f, "off CPU in {chain}"),
            Self::OffUnsampled => write!(f, "off CPU, no sample before its switch-out names where"),
        }
    }
}

/// one thread's window: its parts, each with its time and how many stretches made it, each part's
/// longest stretch, and the remainder, the time inside the window no record covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    pub tid: i64,
    pub pid: i64,
    pub comm: String,
    pub from_ns: u64,
    pub to_ns: u64,
    pub parts: BTreeMap<Spent, PartTime>,
    pub remainder_ns: u64,
}

/// one part of a thread's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartTime {
    pub ns: u64,
    pub stretches: u32,
    /// its longest stretch, its start and end on the capture's clock, as clipped to the window;
    /// the earliest of equal ones.
    pub longest: (u64, u64),
}

impl Window {
    /// the parts' time and the remainder together, which is the window's whole length.
    pub fn accounted_ns(&self) -> u64 {
        self.parts.values().map(|part| part.ns).sum::<u64>() + self.remainder_ns
    }
}

/// which part of a capture a reading covers: the threads it names, every thread when it names
/// none, from `from_ns` to `to_ns` on the capture's clock, each thread's first and last record
/// where it names no end, and how many frames past the scheduler's name an off-CPU chain.
#[derive(Debug, Clone)]
pub struct Bounds {
    pub tids: Vec<i64>,
    pub from_ns: Option<u64>,
    pub to_ns: Option<u64>,
    pub frames: usize,
}

/// where a thread is between two of its records.
#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    /// before its first record, or since a loss: any switch could have been lost.
    Unknown,
    Known(Spent),
}

#[derive(Debug)]
struct Tracked {
    pid: i64,
    comm: String,
    first_ns: u64,
    since_ns: u64,
    state: State,
    /// the kernel chain of its last context-switch sample since it came on its CPU.
    sampled: Option<Vec<String>>,
    parts: BTreeMap<Spent, PartTime>,
    remainder_ns: u64,
}

/// the threads' windows as a capture's records are read, one at a time in the order perf printed
/// them, which is time order, so a capture is never held whole.
#[derive(Debug)]
struct Windows {
    bounds: Bounds,
    threads: BTreeMap<i64, Tracked>,
    switches: u64,
}

impl Windows {
    fn new(bounds: Bounds) -> Self {
        Self {
            bounds,
            threads: BTreeMap::new(),
            switches: 0,
        }
    }

    fn wanted(&self, tid: i64) -> bool {
        self.bounds.tids.is_empty() || self.bounds.tids.contains(&tid)
    }

    fn take(&mut self, printed: Printed) {
        let (from, to) = (
            self.bounds.from_ns.unwrap_or(0),
            self.bounds.to_ns.unwrap_or(u64::MAX),
        );
        match printed {
            Printed::Sample(sample) => {
                if let Some(thread) = self.threads.get_mut(&sample.tid) {
                    thread.sampled = Some(sample.kernel);
                }
            }
            Printed::Switched {
                comm,
                pid,
                tid,
                at_ns,
                way,
            } => {
                self.switches += 1;
                if !self.wanted(tid) {
                    return;
                }
                let thread = self.threads.entry(tid).or_insert_with(|| Tracked {
                    pid,
                    comm: comm.clone(),
                    first_ns: at_ns,
                    since_ns: at_ns,
                    state: State::Unknown,
                    sampled: None,
                    parts: BTreeMap::new(),
                    remainder_ns: 0,
                });
                thread.comm = comm;
                account(thread, at_ns, from, to);
                let state = match way {
                    Way::In => Spent::OnCpu,
                    Way::OutPreempted => Spent::WaitingForCpu,
                    Way::Out => match &thread.sampled {
                        Some(kernel) => Spent::Off(chain_to(kernel, self.bounds.frames)),
                        None => Spent::OffUnsampled,
                    },
                };
                // a chain names only the switch-out it came before.
                if way != Way::In {
                    thread.sampled = None;
                }
                thread.state = State::Known(state);
            }
            Printed::Lost { at_ns } => {
                for thread in self.threads.values_mut() {
                    account(thread, at_ns, from, to);
                    thread.state = State::Unknown;
                }
            }
        }
    }

    /// each thread's window, in the order of their tids, and how many switch records were read.
    /// a thread's window ends at its last record where the bounds name no end: past it, nothing
    /// said where it was.
    fn finish(self) -> (Vec<Window>, u64) {
        let (from, to) = (self.bounds.from_ns, self.bounds.to_ns);
        let windows = self
            .threads
            .into_iter()
            .map(|(tid, mut thread)| {
                let last = thread.since_ns;
                let from_ns = from.unwrap_or(thread.first_ns);
                let to_ns = to.unwrap_or(last).max(from_ns);
                // before its first record and past its last, nothing said where it was.
                let before = thread.first_ns.clamp(from_ns, to_ns) - from_ns;
                let after = to_ns - last.clamp(from_ns, to_ns);
                thread.remainder_ns += before + after;
                Window {
                    tid,
                    pid: thread.pid,
                    comm: thread.comm,
                    from_ns,
                    to_ns,
                    parts: thread.parts,
                    remainder_ns: thread.remainder_ns,
                }
            })
            .collect();
        (windows, self.switches)
    }
}

/// gives `thread`'s stretch from its last record to `at_ns`, clipped to the window from `from` to
/// `to`, to the part its state names, or to the remainder when it's unknown.
fn account(thread: &mut Tracked, at_ns: u64, from: u64, to: u64) {
    let start = thread.since_ns.clamp(from, to);
    let end = at_ns.max(thread.since_ns).clamp(from, to);
    let ns = end - start;
    match &thread.state {
        State::Unknown => thread.remainder_ns += ns,
        State::Known(spent) if ns > 0 => {
            let part = thread.parts.entry(spent.clone()).or_insert(PartTime {
                ns: 0,
                stretches: 0,
                longest: (start, end),
            });
            part.ns += ns;
            part.stretches += 1;
            if ns > part.longest.1 - part.longest.0 {
                part.longest = (start, end);
            }
        }
        State::Known(_) => {}
    }
    thread.since_ns = at_ns.max(thread.since_ns);
}

/// the windows of `file`, a per-thread perf capture recorded with `--switch-events` and kernel
/// chains on its context-switch samples, as `perf` decodes it. every switch record perf printed
/// is checked against the file's own count of them, so a record perf skipped can't leave a
/// stretch drawn across it.
pub fn read_windows(perf: &Path, file: &Path, bounds: Bounds) -> Result<Vec<Window>, String> {
    let mut windows = Windows::new(bounds);
    let (printed, counted) = shikumi_parallel::rayon::join(
        || {
            script_printed(
                perf,
                file,
                &["--show-switch-events", "--show-lost-events"],
                |printed| windows.take(printed),
            )
        },
        || crate::perf_data::record_counts(file),
    );
    printed?;
    let written = crate::perf_data::switch_records(&counted?);
    let (windows, read) = windows.finish();
    if read != written {
        return Err(format!(
            "{} holds {written} switch records and perf script printed {read}",
            file.display()
        ));
    }
    if written == 0 {
        return Err(format!(
            "{} holds no switch records: record it with --switch-events",
            file.display()
        ));
    }
    Ok(windows)
}

/// `windows` as the reading prints them: each thread's window, then its parts, on its CPU and
/// waiting for a CPU first, then off it by time, then the remainder.
pub fn render_windows(windows: &[Window]) -> String {
    let seconds = |ns: u64| ns as f64 / 1e9;
    let mut out = String::new();
    for window in windows {
        let length = window.to_ns - window.from_ns;
        writeln!(
            out,
            "thread {} {} of process {}, {:.9} to {:.9}: {:.3} s",
            window.tid,
            window.comm,
            window.pid,
            seconds(window.from_ns),
            seconds(window.to_ns),
            seconds(length)
        )
        .unwrap();
        let mut parts: Vec<(&Spent, &PartTime)> = window.parts.iter().collect();
        parts.sort_by_key(|(spent, part)| {
            let rank = match spent {
                Spent::OnCpu => 0,
                Spent::WaitingForCpu => 1,
                Spent::Off(_) => 2,
                Spent::OffUnsampled => 3,
            };
            (rank, std::cmp::Reverse(part.ns))
        });
        for (spent, part) in parts {
            let (ns, stretches, (from, to)) = (&part.ns, part.stretches, part.longest);
            let longest = format!(
                "; longest {:.6} s, {:.9} to {:.9}",
                seconds(to - from),
                seconds(from),
                seconds(to)
            );
            writeln!(
                out,
                "  {:>10.3} s  {stretches:>7} stretches  {spent}{longest}",
                seconds(*ns)
            )
            .unwrap();
        }
        writeln!(
            out,
            "  {:>10.3} s  remainder: no record says where it was",
            seconds(window.remainder_ns)
        )
        .unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::script::scan_printed;

    /// each part's time and stretches.
    fn sums(window: &Window) -> BTreeMap<Spent, (u64, u32)> {
        window
            .parts
            .iter()
            .map(|(spent, part)| (spent.clone(), (part.ns, part.stretches)))
            .collect()
    }

    /// each part's longest stretch.
    fn longests(window: &Window) -> BTreeMap<Spent, (u64, u64)> {
        window
            .parts
            .iter()
            .map(|(spent, part)| (spent.clone(), part.longest))
            .collect()
    }

    fn read(text: &str, bounds: Bounds) -> Vec<Window> {
        let mut windows = Windows::new(bounds);
        scan_printed(text.as_bytes(), |printed| windows.take(printed)).unwrap();
        windows.finish().0
    }

    const ALL: Bounds = Bounds {
        tids: Vec::new(),
        from_ns: None,
        to_ns: None,
        frames: 3,
    };

    fn on(tid: u32, s: &str) -> String {
        format!("t 1/{tid} {s}: PERF_RECORD_SWITCH IN\n")
    }

    fn out(tid: u32, s: &str, preempt: bool) -> String {
        let flag = if preempt { " preempt" } else { "" };
        format!("t 1/{tid} {s}: PERF_RECORD_SWITCH OUT{flag}\n")
    }

    fn sample(tid: u32, s: &str, chain: &[&str]) -> String {
        let mut text = format!("t 1/{tid} {s}: \n");
        for frame in chain {
            text.push_str(&format!("\tffffffff8f1d539f {frame}\n"));
        }
        text + "\n"
    }

    const READ: &[&str] = &[
        "schedule",
        "io_schedule",
        "bit_wait_io",
        "read_extent_buffer_pages",
        "btrfs_lookup_inode",
    ];
    const LOCK: &[&str] = &[
        "schedule",
        "schedule_preempt_disabled",
        "rwsem_down_read_slowpath",
        "down_read",
    ];

    // a planted window: 2.25 s on its CPU over seven stretches, 4 s off in a metadata read over
    // two, 2 s in a lock wait, 0.25 s waiting for a CPU after a preemption, 0.5 s off with no
    // sample, and 0.75 s after a loss, which is the remainder. another thread's records, between
    // them, change nothing of it.
    #[test]
    fn a_planted_window_comes_back_as_its_parts_and_its_remainder() {
        let text = [
            on(7, "10.0"),
            sample(7, "10.5", READ),
            out(7, "10.5", false),
            on(8, "10.6"),
            sample(8, "10.7", LOCK),
            out(8, "10.7", false),
            on(7, "12.5"),
            sample(7, "13.0", READ),
            out(7, "13.0", false),
            on(7, "15.0"),
            sample(7, "15.25", LOCK),
            out(7, "15.25", false),
            on(7, "17.25"),
            out(7, "17.5", true),
            on(7, "17.75"),
            out(7, "18.0", false),
            on(7, "18.5"),
            "t 1/7 18.75: PERF_RECORD_LOST lost 2\n".to_owned(),
            on(7, "19.5"),
            sample(7, "19.75", READ),
            out(7, "19.75", false),
        ]
        .concat();
        let windows = read(
            &text,
            Bounds {
                tids: vec![7],
                ..ALL
            },
        );
        assert_eq!(windows.len(), 1, "only the thread asked for is read");
        let window = &windows[0];
        let read_chain = "bit_wait_io <- read_extent_buffer_pages <- btrfs_lookup_inode";
        let lock_chain = "rwsem_down_read_slowpath <- down_read";
        assert_eq!(
            sums(window),
            BTreeMap::from([
                (Spent::OnCpu, (2_250_000_000, 7)),
                (Spent::Off(read_chain.to_owned()), (4_000_000_000, 2)),
                (Spent::Off(lock_chain.to_owned()), (2_000_000_000, 1)),
                (Spent::WaitingForCpu, (250_000_000, 1)),
                (Spent::OffUnsampled, (500_000_000, 1)),
            ])
        );
        assert_eq!(window.remainder_ns, 750_000_000);
        assert_eq!(
            (window.from_ns, window.to_ns),
            (10_000_000_000, 19_750_000_000)
        );
        assert_eq!(window.accounted_ns(), window.to_ns - window.from_ns);
    }

    // the same planted window names each part's longest stretch with its ends: on its CPU, the
    // first of its two half seconds; in the metadata read, the first of its two two-second waits;
    // the lock wait, the CPU wait and the unsampled stretch, their only one. the sums and counts
    // stay as they were, and the printed line for a part only gains its longest at its end.
    #[test]
    fn a_planted_window_names_each_part_s_longest_stretch() {
        let text = [
            on(7, "10.0"),
            sample(7, "10.5", READ),
            out(7, "10.5", false),
            on(7, "12.5"),
            sample(7, "13.0", READ),
            out(7, "13.0", false),
            on(7, "15.0"),
            sample(7, "15.25", LOCK),
            out(7, "15.25", false),
            on(7, "17.25"),
            out(7, "17.5", true),
            on(7, "17.75"),
            out(7, "18.0", false),
            on(7, "18.5"),
            "t 1/7 18.75: PERF_RECORD_LOST lost 2\n".to_owned(),
            on(7, "19.5"),
            sample(7, "19.75", READ),
            out(7, "19.75", false),
        ]
        .concat();
        let windows = read(&text, ALL);
        let window = &windows[0];
        let read_chain = "bit_wait_io <- read_extent_buffer_pages <- btrfs_lookup_inode";
        let lock_chain = "rwsem_down_read_slowpath <- down_read";
        assert_eq!(
            longests(window),
            BTreeMap::from([
                (Spent::OnCpu, (10_000_000_000, 10_500_000_000)),
                (
                    Spent::Off(read_chain.to_owned()),
                    (10_500_000_000, 12_500_000_000)
                ),
                (
                    Spent::Off(lock_chain.to_owned()),
                    (15_250_000_000, 17_250_000_000)
                ),
                (Spent::WaitingForCpu, (17_500_000_000, 17_750_000_000)),
                (Spent::OffUnsampled, (18_000_000_000, 18_500_000_000)),
            ])
        );
        assert_eq!(
            sums(window).get(&Spent::OnCpu),
            Some(&(2_250_000_000, 7)),
            "the sums and counts are as before"
        );
        let rendered = render_windows(&windows);
        assert!(
            rendered.contains(&format!(
                "       4.000 s        2 stretches  off CPU in {read_chain}; longest 2.000000 s, \
                 10.500000000 to 12.500000000\n"
            )),
            "{rendered}"
        );
    }

    // a window bounded inside the records clips its stretches at its ends, and a window that
    // reaches past the thread's records gives that time to the remainder, never to a part.
    #[test]
    fn a_bounded_window_clips_its_stretches_and_leaves_the_rest_unobserved() {
        let text = [
            on(7, "1.0"),
            sample(7, "2.0", READ),
            out(7, "2.0", false),
            on(7, "4.0"),
            out(7, "5.0", false),
        ]
        .concat();
        let window = &read(
            &text,
            Bounds {
                from_ns: Some(1_500_000_000),
                to_ns: Some(3_000_000_000),
                ..ALL
            },
        )[0];
        let chain = "bit_wait_io <- read_extent_buffer_pages <- btrfs_lookup_inode";
        assert_eq!(
            sums(window),
            BTreeMap::from([
                (Spent::OnCpu, (500_000_000, 1)),
                (Spent::Off(chain.to_owned()), (1_000_000_000, 1)),
            ])
        );
        assert_eq!(window.remainder_ns, 0);
        let window = &read(
            &text,
            Bounds {
                from_ns: Some(0),
                to_ns: Some(6_000_000_000),
                frames: 1,
                ..ALL
            },
        )[0];
        assert_eq!(window.remainder_ns, 2_000_000_000, "a second each side");
        assert_eq!(
            sums(window).get(&Spent::Off("bit_wait_io".to_owned())),
            Some(&(2_000_000_000, 1)),
            "a chain cut to one frame past the scheduler's"
        );
        assert_eq!(window.accounted_ns(), 6_000_000_000);
    }
}
