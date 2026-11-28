//! the per-thread captures as `perf script` decodes them, since they need its unwinding: running
//! it on a capture and reading what it prints as samples and, where it's asked for them, the
//! switch and loss records between them.

use std::io::BufRead;
use std::path::Path;

/// one sample of a perf capture's context-switch event: the task that switched out at `at_ns`, on
/// the machine's monotonic clock, with its chain's kernel and user frames, innermost first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    pub comm: String,
    pub pid: i64,
    pub tid: i64,
    /// none from a per-thread capture, whose samples carry no CPU.
    pub cpu: Option<u32>,
    pub at_ns: u64,
    pub kernel: Vec<String>,
    pub user: Vec<String>,
}

/// which way a task went at a switch record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Way {
    In,
    /// off its CPU, having blocked.
    Out,
    /// off its CPU while it could still run: the kernel's `PERF_RECORD_MISC_SWITCH_OUT_PREEMPT`,
    /// which perf script prints as `preempt` after `OUT`.
    OutPreempted,
}

/// one thing `perf script` prints for a capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Printed {
    Sample(Switch),
    /// a `PERF_RECORD_SWITCH` record, which `--show-switch-events` prints.
    Switched {
        comm: String,
        pid: i64,
        tid: i64,
        at_ns: u64,
        way: Way,
    },
    /// a `PERF_RECORD_LOST` or `PERF_RECORD_LOST_SAMPLES` record, which `--show-lost-events`
    /// prints: records the ring buffer had no room for, any of which could have been a switch.
    Lost {
        at_ns: u64,
    },
}

/// reads `perf script` output, as `-F comm,pid,tid[,cpu],time,ip,sym --ns` prints it: a header
/// line per sample, its frames indented under it, a blank line after. each sample goes to `each`
/// as it's read, so a capture of hundreds of millions of samples is read without being held.
pub fn scan(text: impl BufRead, mut each: impl FnMut(Switch)) -> Result<(), String> {
    scan_printed(text, |printed| {
        if let Printed::Sample(sample) = printed {
            each(sample);
        }
    })
}

/// [`scan`], handing on the switch and loss records too, each in the order perf printed it. a
/// record of any other kind is refused, since it could be one a reader needs.
pub(super) fn scan_printed(
    text: impl BufRead,
    mut each: impl FnMut(Printed),
) -> Result<(), String> {
    let mut current: Option<Switch> = None;
    for (number, line) in text.lines().enumerate() {
        let line = line.map_err(|e| format!("reading perf script's output: {e}"))?;
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            let Some(switch) = current.as_mut() else {
                return Err(format!("line {}: a frame before any sample", number + 1));
            };
            let frame = line.trim();
            let (address, symbol) = frame.split_once(char::is_whitespace).unwrap_or((frame, ""));
            let symbol = symbol.trim().to_owned();
            // the kernel's text sits in the top half of the address space, so its addresses are
            // printed in full, 16 digits from ffff, and a process's are shorter.
            if address.len() == 16 && address.starts_with("ffff") {
                switch.kernel.push(symbol);
            } else {
                switch.user.push(symbol);
            }
            continue;
        }
        if let Some(done) = current.take() {
            each(Printed::Sample(done));
        }
        let (sample, rest) =
            header(&line).map_err(|e| format!("line {}: {e}: {line}", number + 1))?;
        match record(sample, rest).map_err(|e| format!("line {}: {e}: {line}", number + 1))? {
            Printed::Sample(sample) => current = Some(sample),
            printed => each(printed),
        }
    }
    if let Some(done) = current {
        each(Printed::Sample(done));
    }
    Ok(())
}

/// what a header line is, from the words after its time: none for a sample, a record's kind and
/// flags otherwise.
fn record(sample: Switch, rest: Vec<&str>) -> Result<Printed, String> {
    match rest.as_slice() {
        [] => Ok(Printed::Sample(sample)),
        ["PERF_RECORD_SWITCH", way, flags @ ..] => {
            let way = match (*way, flags) {
                ("IN", []) => Way::In,
                ("OUT", []) => Way::Out,
                ("OUT", ["preempt"]) => Way::OutPreempted,
                _ => return Err("a switch record this doesn't read".to_owned()),
            };
            Ok(Printed::Switched {
                comm: sample.comm,
                pid: sample.pid,
                tid: sample.tid,
                at_ns: sample.at_ns,
                way,
            })
        }
        [kind, ..] if kind.starts_with("PERF_RECORD_LOST") => Ok(Printed::Lost {
            at_ns: sample.at_ns,
        }),
        _ => Err("a record this doesn't read".to_owned()),
    }
}

/// a header line's sample: its command, which may hold spaces, then `pid/tid`, an optional `[cpu]`
/// and the time with a colon after it; and the words after the time, which a record has.
fn header(line: &str) -> Result<(Switch, Vec<&str>), String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    // the time is the first word past the command that ends in a colon and reads as one; a
    // command can hold a colon, as `kworker/0:1` does, but none ends in a time.
    let at = (1..words.len())
        .find(|&k| {
            words[k]
                .strip_suffix(':')
                .is_some_and(|time| seconds_ns(time).is_ok())
        })
        .ok_or("no time ending the header")?;
    let at_ns = seconds_ns(&words[at][..words[at].len() - 1])?;
    let mut before = words[..at].to_vec();
    let cpu = match before.last() {
        Some(word) if word.starts_with('[') && word.ends_with(']') => {
            let cpu = word[1..word.len() - 1]
                .parse::<u32>()
                .map_err(|e| format!("its CPU: {e}"))?;
            before.pop();
            Some(cpu)
        }
        _ => None,
    };
    let ids = before.pop().ok_or("no pid/tid")?;
    let (pid, tid) = ids.split_once('/').ok_or("no pid/tid")?;
    Ok((
        Switch {
            comm: before.join(" "),
            pid: pid.parse().map_err(|e| format!("its pid: {e}"))?,
            tid: tid.parse().map_err(|e| format!("its tid: {e}"))?,
            cpu,
            at_ns,
            kernel: Vec::new(),
            user: Vec::new(),
        },
        words[at + 1..].to_vec(),
    ))
}

/// `seconds.fraction` as perf prints `--ns` times, in nanoseconds.
fn seconds_ns(text: &str) -> Result<u64, String> {
    let (seconds, fraction) = text.split_once('.').unwrap_or((text, "0"));
    let seconds: u64 = seconds.parse().map_err(|e| format!("its time: {e}"))?;
    let digits = fraction.len().min(9);
    let fraction: u64 = fraction[..digits]
        .parse()
        .map_err(|e| format!("its time: {e}"))?;
    Ok(seconds * 1_000_000_000 + fraction * 10u64.pow(9 - digits as u32))
}

/// `file`'s samples as `perf` decodes them, each handed to `each`. a capture off the monotonic
/// clock is refused before it's decoded, since its samples are matched against the system-wide
/// capture's switches and the trace's times, which are on that clock.
pub(super) fn script(perf: &Path, file: &Path, mut each: impl FnMut(Switch)) -> Result<(), String> {
    script_printed(perf, file, &[], |printed| {
        if let Printed::Sample(sample) = printed {
            each(sample);
        }
    })
}

/// [`script`], with `shown` added to perf's options, such as `--show-switch-events`, and every
/// thing it prints handed to `each`.
pub(super) fn script_printed(
    perf: &Path,
    file: &Path,
    shown: &[&str],
    each: impl FnMut(Printed),
) -> Result<(), String> {
    crate::perf_data::check_clock(file)?;
    let mut child = std::process::Command::new(perf)
        .args(["script", "-i"])
        .arg(file)
        .args(["-F", "comm,pid,tid,time,ip,sym", "--ns"])
        .args(shown)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            format!(
                "running {} script on {}: {e}",
                perf.display(),
                file.display()
            )
        })?;
    let stdout = child.stdout.take().expect("the child's stdout is piped");
    let read = scan_printed(std::io::BufReader::new(stdout), each);
    let status = child
        .wait()
        .map_err(|e| format!("waiting for perf script on {}: {e}", file.display()))?;
    read?;
    match status.success() {
        true => Ok(()),
        false => Err(format!("perf script on {} exited {status}", file.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// every sample [`scan`] reads from `text`.
    fn parse_script(text: impl BufRead) -> Result<Vec<Switch>, String> {
        let mut out = Vec::new();
        scan(text, |switch| out.push(switch))?;
        Ok(out)
    }

    // perf script's own output, as a per-thread capture of a stand-in printed it: the header's
    // command, ids and time, then kernel frames, then the process's.
    #[test]
    fn perf_script_s_output_reads_as_its_samples() {
        let text = "shikumi 3065122/3065122 16053.937600627: \n\
                    \tffffffffa35d539f schedule\n\
                    \tffffffffa35dcb4b do_nanosleep\n\
                    \t    7ffff7cfa276 __nanosleep\n\
                    \t    5555555552f6 main\n\
                    \n\
                    Isolated Web Co 12/14 [003] 1.5: \n\
                    \tffffffffa35d539f schedule\n";
        let read = parse_script(text.as_bytes()).unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(
            (
                read[0].comm.as_str(),
                read[0].pid,
                read[0].tid,
                read[0].cpu,
                read[0].at_ns
            ),
            ("shikumi", 3065122, 3065122, None, 16_053_937_600_627)
        );
        assert_eq!(read[0].kernel, ["schedule", "do_nanosleep"]);
        assert_eq!(read[0].user, ["__nanosleep", "main"]);
        assert_eq!(
            (
                read[1].comm.as_str(),
                read[1].tid,
                read[1].cpu,
                read[1].at_ns
            ),
            ("Isolated Web Co", 14, Some(3), 1_500_000_000)
        );
    }

    // `--show-switch-events` and `--show-lost-events` output, as perf linux-7.3.1 printed a
    // per-thread capture of the bench's removing thread: each record comes back in its place
    // between the samples, a preempted switch-out told from a blocking one, and a command with a
    // colon in it read whole.
    #[test]
    fn switch_and_loss_records_read_in_their_place() {
        let text = "tokio-rt-worker   95842/514889  34991.924523638: PERF_RECORD_SWITCH IN         \n\
                    tokio-rt-worker   95842/514889  34991.924540670: \n\
                    \tffffffff8f1d539f schedule\n\
                    \tffffffff8f1dcb4b do_nanosleep\n\
                    \n\
                    tokio-rt-worker   95842/514889  34991.924550298: PERF_RECORD_SWITCH OUT        \n\
                    kworker/0:1 7/9 34991.93: PERF_RECORD_SWITCH OUT preempt\n\
                    kworker/0:1 7/9 34991.94: PERF_RECORD_LOST lost 3\n";
        let mut printed = Vec::new();
        scan_printed(text.as_bytes(), |p| printed.push(p)).unwrap();
        let switched = |comm: &str, pid, tid, at_ns, way| Printed::Switched {
            comm: comm.to_owned(),
            pid,
            tid,
            at_ns,
            way,
        };
        assert_eq!(
            printed,
            [
                switched(
                    "tokio-rt-worker",
                    95842,
                    514889,
                    34_991_924_523_638,
                    Way::In
                ),
                Printed::Sample(Switch {
                    comm: "tokio-rt-worker".to_owned(),
                    pid: 95842,
                    tid: 514889,
                    cpu: None,
                    at_ns: 34_991_924_540_670,
                    kernel: vec!["schedule".to_owned(), "do_nanosleep".to_owned()],
                    user: Vec::new(),
                }),
                switched(
                    "tokio-rt-worker",
                    95842,
                    514889,
                    34_991_924_550_298,
                    Way::Out
                ),
                switched("kworker/0:1", 7, 9, 34_991_930_000_000, Way::OutPreempted),
                Printed::Lost {
                    at_ns: 34_991_940_000_000
                },
            ]
        );
    }

    // a record kind this doesn't know is refused rather than passed over, since it could be one
    // a window needs, such as a switch record printed in a shape perf changed.
    #[test]
    fn an_unknown_record_is_refused() {
        let text = "a 1/1 1.0: PERF_RECORD_SWITCH OUT sideways\n";
        let refused = scan_printed(text.as_bytes(), |_| {}).unwrap_err();
        assert!(
            refused.contains("a switch record this doesn't read"),
            "{refused}"
        );
        let text = "a 1/1 1.0: PERF_RECORD_MMAP2 1/1: [0x1(0x2) @ 0]\n";
        let refused = scan_printed(text.as_bytes(), |_| {}).unwrap_err();
        assert!(refused.contains("a record this doesn't read"), "{refused}");
    }
}
