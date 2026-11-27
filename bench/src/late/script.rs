//! the per-thread captures as `perf script` decodes them, since they need its unwinding: running
//! it on a capture and reading what it prints as switches.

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

/// reads `perf script` output, as `-F comm,pid,tid[,cpu],time,ip,sym --ns` prints it: a header
/// line per sample, its frames indented under it, a blank line after. each sample goes to `each`
/// as it's read, so a capture of hundreds of millions of samples is read without being held.
pub fn scan(text: impl BufRead, mut each: impl FnMut(Switch)) -> Result<(), String> {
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
            each(done);
        }
        current = Some(header(&line).map_err(|e| format!("line {}: {e}: {line}", number + 1))?);
    }
    if let Some(done) = current {
        each(done);
    }
    Ok(())
}

/// a sample's header: its command, which may hold spaces, then `pid/tid`, an optional `[cpu]` and
/// the time with a colon after it.
fn header(line: &str) -> Result<Switch, String> {
    let mut words: Vec<&str> = line.split_whitespace().collect();
    let time = words
        .pop()
        .and_then(|word| word.strip_suffix(':'))
        .ok_or("no time ending the header")?;
    let at_ns = seconds_ns(time)?;
    let cpu = match words.last() {
        Some(word) if word.starts_with('[') && word.ends_with(']') => {
            let cpu = word[1..word.len() - 1]
                .parse::<u32>()
                .map_err(|e| format!("its CPU: {e}"))?;
            words.pop();
            Some(cpu)
        }
        _ => None,
    };
    let ids = words.pop().ok_or("no pid/tid")?;
    let (pid, tid) = ids.split_once('/').ok_or("no pid/tid")?;
    Ok(Switch {
        comm: words.join(" "),
        pid: pid.parse().map_err(|e| format!("its pid: {e}"))?,
        tid: tid.parse().map_err(|e| format!("its tid: {e}"))?,
        cpu,
        at_ns,
        kernel: Vec::new(),
        user: Vec::new(),
    })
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
pub(super) fn script(perf: &Path, file: &Path, each: impl FnMut(Switch)) -> Result<(), String> {
    crate::perf_data::check_clock(file)?;
    let mut child = std::process::Command::new(perf)
        .args(["script", "-i"])
        .arg(file)
        .args(["-F", "comm,pid,tid,time,ip,sym", "--ns"])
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
    let read = scan(std::io::BufReader::new(stdout), each);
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
}
