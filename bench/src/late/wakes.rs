//! a capture of scheduler wakeups as a breakdown reads it: each wakeup of a task, by the task it
//! woke, named by the task that woke it and the kernel path it woke it through.

use std::collections::BTreeMap;
use std::path::Path;

use crate::perf_data::{Read, Symbols};

/// a wakeup capture's wakeups inside the windows read, by the task each woke.
#[derive(Debug, Clone, Default)]
pub struct Wakes {
    /// each woken task's wakeups, by when, with what woke it as a part names it.
    by_wakee: BTreeMap<i64, Vec<(u64, String)>>,
    /// every wakeup's time, sorted: a build the capture was on for has wakeups inside it.
    times: Vec<u64>,
}

/// a wakeup of a thread, in its build's trace time, named by what woke it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Woken {
    pub(super) at: u64,
    pub(super) by: String,
}

/// `file`'s wakeups within `windows`, their wakers named by their COMM records and their kernel
/// frames by `kallsyms`, this boot's symbols.
pub(super) fn read_wakes(
    file: &Path,
    windows: &[(u64, u64)],
    kallsyms: &Path,
) -> Result<Wakes, String> {
    let (read, _) = crate::perf_data::read(file, windows)?;
    let text = std::fs::read_to_string(kallsyms)
        .map_err(|e| format!("reading {}: {e}", kallsyms.display()))?;
    let symbols = Symbols::of(&text)?;
    if !read.wakes.is_empty() {
        symbols.check(read.kernel_text)?;
    }
    Ok(Wakes::of(&read, &symbols))
}

impl Wakes {
    pub(super) fn of(read: &Read, symbols: &Symbols) -> Self {
        let mut comms: BTreeMap<i64, Vec<(u64, &str)>> = BTreeMap::new();
        for comm in &read.comms {
            comms
                .entry(comm.tid)
                .or_default()
                .push((comm.at_ns, comm.comm.as_str()));
        }
        let process: BTreeMap<i64, i64> = read.comms.iter().map(|c| (c.tid, c.pid)).collect();
        let named = |tid: i64, at: u64| -> &str {
            comms
                .get(&tid)
                .and_then(|names| {
                    let k = names.partition_point(|(from, _)| *from <= at);
                    (k > 0).then(|| names[k - 1].1)
                })
                .unwrap_or("an unnamed task")
        };
        let mut wakes = Self::default();
        for wake in &read.wakes {
            let frames: Vec<&str> = wake
                .kernel
                .iter()
                .map(|ip| symbols.name(*ip).unwrap_or("[unknown]"))
                .collect();
            // a woken thread's own process is told apart from every other, so a part shows
            // whether the wait was on its own threads.
            let wakee_pid = process.get(&wake.wakee).copied().unwrap_or(wake.wakee);
            let whose = match wakee_pid == wake.pid {
                true => "of its process",
                false => "of another process",
            };
            wakes.by_wakee.entry(wake.wakee).or_default().push((
                wake.at_ns,
                format!(
                    "{} {whose} in {}",
                    named(wake.tid, wake.at_ns),
                    waker_chain(&frames)
                ),
            ));
            wakes.times.push(wake.at_ns);
        }
        wakes.times.sort_unstable();
        for woken in wakes.by_wakee.values_mut() {
            woken.sort();
        }
        wakes
    }

    /// how many wakeups were read.
    pub fn count(&self) -> usize {
        self.times.len()
    }

    /// the wakeups of `tid` inside the capture's clock's `from` to `to`, its build's, in trace
    /// time from `start_ns`, and the stretch of that time the capture was on for, or none when it
    /// has no wakeup there. a capture is switched on as its build is seen and off once it's gone,
    /// so it was on from its first wakeup of any task inside the build to the build's end.
    pub(super) fn of_thread(
        &self,
        tid: i64,
        start_ns: u64,
        from: u64,
        to: u64,
    ) -> (Vec<Woken>, Option<(u64, u64)>) {
        let first = self.times.partition_point(|at| *at < from);
        let covered = self
            .times
            .get(first)
            .filter(|at| **at <= to)
            .map(|at| (at.saturating_sub(start_ns), to.saturating_sub(start_ns)));
        let woken = self
            .by_wakee
            .get(&tid)
            .into_iter()
            .flatten()
            .filter(|(at, _)| (from..=to).contains(at))
            .map(|(at, by)| Woken {
                at: at.saturating_sub(start_ns),
                by: by.clone(),
            })
            .collect();
        (woken, covered)
    }
}

/// a waker's kernel chain as a part names it: past the tracepoint's and the wakeup's own frames,
/// the next three, which say what the waker was doing when it woke the thread, such as a futex
/// wake or a pipe write.
fn waker_chain(frames: &[&str]) -> String {
    let past = frames
        .iter()
        .rposition(|frame| *frame == "try_to_wake_up")
        .map_or(0, |at| at + 1);
    let named: Vec<&str> = frames[past..]
        .iter()
        .copied()
        .skip_while(|frame| {
            past == 0 && (frame.starts_with("perf_") || frame.contains("trace"))
                || frame.starts_with("wake_up")
                || frame.starts_with("__wake_up")
                || frame.starts_with("ttwu")
        })
        .take(3)
        .collect();
    if named.is_empty() {
        "an unnamed kernel path".to_owned()
    } else {
        named.join(" <- ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // a waker's chain is named past the tracepoint's frames and the wakeup's own, so it says what
    // the waker was doing; one with nothing past them is unnamed.
    #[test]
    fn a_waker_s_chain_is_named_past_the_wakeup_itself() {
        assert_eq!(
            waker_chain(&[
                "perf_trace_sched_wakeup_template",
                "try_to_wake_up",
                "wake_up_q",
                "futex_wake",
                "do_futex",
                "__x64_sys_futex",
                "do_syscall_64",
            ]),
            "futex_wake <- do_futex <- __x64_sys_futex"
        );
        assert_eq!(
            waker_chain(&[
                "perf_tp_event",
                "trace_event_raw",
                "pipe_write",
                "vfs_write"
            ]),
            "pipe_write <- vfs_write"
        );
        assert_eq!(waker_chain(&["try_to_wake_up"]), "an unnamed kernel path");
    }
}
