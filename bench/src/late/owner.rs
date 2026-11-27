//! the Nix daemon's switches off its CPU while an ingest owner waits on it: what each daemon
//! connection blocked in during the owner's adds, by kernel stack, so a slow add is named by what
//! the daemon waited for rather than guessed at.
//!
//! the windows are the observer's `daemoncpu` lines, one per `shikumi ingest --wait`, on the
//! monotonic clock its captures use. the system-wide capture records each switch out of a CPU, not
//! the switch back in, so a switch is counted, not timed.

use std::collections::BTreeMap;
use std::path::Path;

use crate::perf_data::Symbols;

/// how many kernel frames, innermost first, name a stack: enough to tell an fsync from a lock wait
/// or a socket read, few enough that the same wait reached from two callers counts as one.
const FRAMES: usize = 6;

/// the command the daemon's connection processes run under.
const DAEMON: &str = "nix-daemon";

/// one owner wait, from an observer's `daemoncpu` line: the owner's pid, the round its worktree
/// names, and when the daemon's capture was on for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerWait {
    pub pid: i64,
    pub round: Option<u32>,
    pub from_ns: u64,
    pub to_ns: u64,
}

/// the owner waits in an observer's perf-extra.tsv, from its `daemoncpu` lines: `daemoncpu <pid>
/// <on ns> <off ns> <enable> <disable> <worktree>`. any other line is another capture's.
pub fn owner_waits(extra: &str) -> Result<Vec<OwnerWait>, String> {
    let round_of = |what: &str| {
        let at = what.find("/round-")? + "/round-".len();
        let digits: String = what[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse().ok()
    };
    extra
        .lines()
        .filter(|line| line.starts_with("daemoncpu "))
        .map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let number = |at: usize| -> Result<u64, String> {
                fields
                    .get(at)
                    .and_then(|field| field.parse().ok())
                    .ok_or_else(|| {
                        format!("a daemoncpu line without a number at field {at}: {line}")
                    })
            };
            Ok(OwnerWait {
                pid: number(1)? as i64,
                round: fields.get(6).and_then(|what| round_of(what)),
                from_ns: number(2)?,
                to_ns: number(3)?,
            })
        })
        .collect()
}

/// each round's count of the daemon's switches off its CPU within `waits`, by kernel stack, and
/// the same over every round; a round of `None` is a wait whose worktree named none.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DaemonSwitches {
    pub by_round: BTreeMap<Option<u32>, BTreeMap<String, u64>>,
    pub total: BTreeMap<String, u64>,
    pub waits: usize,
}

/// the daemon's switches in `system`, a system-wide capture of context switches with kernel
/// chains, within `waits`, its frames named from `kallsyms`, this boot's symbols. the capture is
/// read within the waits only, on every core, as `bar late` reads it.
pub fn daemon_switches(
    system: &Path,
    waits: &[OwnerWait],
    kallsyms: &Path,
) -> Result<DaemonSwitches, String> {
    let windows: Vec<(u64, u64)> = waits
        .iter()
        .map(|wait| (wait.from_ns, wait.to_ns))
        .collect();
    let (read, _) = crate::perf_data::read(system, &windows)?;
    let text = std::fs::read_to_string(kallsyms)
        .map_err(|e| format!("reading {}: {e}", kallsyms.display()))?;
    let symbols = Symbols::of(&text)?;
    symbols.check(read.kernel_text)?;
    // a process's command, by its main thread's COMM records, which are the ones a read keeps; a
    // daemon connection's other threads are named by the process they're in.
    let mut comms: BTreeMap<i64, Vec<(u64, &str)>> = BTreeMap::new();
    for comm in read.comms.iter().filter(|comm| comm.pid == comm.tid) {
        comms
            .entry(comm.pid)
            .or_default()
            .push((comm.at_ns, comm.comm.as_str()));
    }
    let named = |pid: i64, at: u64| -> &str {
        comms
            .get(&pid)
            .and_then(|names| {
                let k = names.partition_point(|(from, _)| *from <= at);
                (k > 0).then(|| names[k - 1].1)
            })
            .unwrap_or("")
    };
    let mut sorted: Vec<&OwnerWait> = waits.iter().collect();
    sorted.sort_by_key(|wait| wait.from_ns);
    let mut counted = DaemonSwitches {
        waits: waits.len(),
        ..DaemonSwitches::default()
    };
    for sample in read
        .samples
        .iter()
        .filter(|sample| named(sample.pid, sample.at_ns) == DAEMON)
    {
        let k = sorted.partition_point(|wait| wait.from_ns <= sample.at_ns);
        let Some(wait) = k.checked_sub(1).map(|k| sorted[k]) else {
            continue;
        };
        if sample.at_ns > wait.to_ns {
            continue;
        }
        let stack = sample
            .kernel
            .iter()
            .take(FRAMES)
            .map(|ip| symbols.name(*ip).unwrap_or("[unknown]"))
            .collect::<Vec<_>>()
            .join(" <- ");
        *counted
            .by_round
            .entry(wait.round)
            .or_default()
            .entry(stack.clone())
            .or_default() += 1;
        *counted.total.entry(stack).or_default() += 1;
    }
    Ok(counted)
}

/// `switches` as a table: every stack over all rounds with its count and share, most first, then
/// each round's three commonest.
pub fn render_owner(switches: &DaemonSwitches) -> String {
    let all: u64 = switches.total.values().sum();
    let mut out = format!(
        "the daemon's switches off its CPU in {} owner waits: {all}, counted, not timed, since the \
         capture records each switch out and not the switch back in\n\n| switches | share | kernel stack, innermost first |\n| --- | --- | --- |\n",
        switches.waits
    );
    for (stack, count) in ranked(&switches.total) {
        let share = 100.0 * *count as f64 / all.max(1) as f64;
        out.push_str(&format!("| {count} | {share:.1}% | {stack} |\n"));
    }
    out.push_str("\n| round | switches | commonest stacks |\n| --- | --- | --- |\n");
    for (round, counts) in &switches.by_round {
        let round = round.map_or_else(|| "-".to_owned(), |round| round.to_string());
        let sum: u64 = counts.values().sum();
        let top: Vec<String> = ranked(counts)
            .into_iter()
            .take(3)
            .map(|(stack, count)| format!("{count} {stack}"))
            .collect();
        out.push_str(&format!("| {round} | {sum} | {} |\n", top.join("; ")));
    }
    out
}

/// `counts`, most first, a tie in stack order, so the table reads the same however it was counted.
fn ranked(counts: &BTreeMap<String, u64>) -> Vec<(&String, &u64)> {
    let mut ranked: Vec<(&String, &u64)> = counts.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    // an owner wait's `daemoncpu` line gives its window and the round its worktree names; another
    // capture's line is passed over.
    #[test]
    fn an_owner_wait_is_read_from_its_daemoncpu_line() {
        let extra = "kind pid on_ns off_ns enable disable what\n\
                     daemoncpu 42 100 900 ack ack /job/work/round-3/tree\n\
                     wakes 7 1 2 ack ack /job/work/round-1/trace-0-cold.jsonl\n";
        assert_eq!(
            owner_waits(extra).unwrap(),
            [OwnerWait {
                pid: 42,
                round: Some(3),
                from_ns: 100,
                to_ns: 900
            }]
        );
    }

    // the daemon's switches inside an owner wait are counted by kernel stack and round; one outside
    // every wait, and another process's inside one, aren't.
    #[test]
    fn the_daemon_s_switches_in_owner_waits_are_counted_by_stack_and_round() {
        use crate::perf_data::tests::{file, mapped, named, round, switch};
        let directory = tempfile::tempdir().unwrap();
        let records = vec![
            mapped(0x1000),
            named(5, 0, DAEMON),
            named(7, 0, "shikumi"),
            switch(5, 0, 10 * MS, &[0x1010, 0x1020]),
            switch(5, 1, 20 * MS, &[0x1010, 0x1020]),
            switch(7, 2, 25 * MS, &[0x1030]),
            round(),
            switch(5, 0, 300 * MS, &[0x1030]),
            switch(5, 0, 410 * MS, &[0x1030]),
            round(),
        ];
        let system = directory.path().join("system.data");
        std::fs::write(&system, file(&records)).unwrap();
        let kallsyms = directory.path().join("kallsyms");
        std::fs::write(
            &kallsyms,
            "0000000000001000 T _text\n0000000000001010 t futex_wait\n\
             0000000000001020 t do_futex\n0000000000001030 t btrfs_sync_file\n",
        )
        .unwrap();
        let waits = [
            OwnerWait {
                pid: 99,
                round: Some(3),
                from_ns: 0,
                to_ns: 50 * MS,
            },
            OwnerWait {
                pid: 98,
                round: Some(4),
                from_ns: 400 * MS,
                to_ns: 450 * MS,
            },
        ];
        let counted = daemon_switches(&system, &waits, &kallsyms).unwrap();
        let futex = "futex_wait <- do_futex".to_owned();
        let sync = "btrfs_sync_file".to_owned();
        assert_eq!(
            counted.total,
            BTreeMap::from([(futex.clone(), 2), (sync.clone(), 1)]),
            "the switch at 300 ms is outside every wait and the shikumi one isn't the daemon's"
        );
        assert_eq!(
            counted.by_round,
            BTreeMap::from([
                (Some(3), BTreeMap::from([(futex, 2)])),
                (Some(4), BTreeMap::from([(sync, 1)])),
            ])
        );
        let rendered = render_owner(&counted);
        assert!(
            rendered.contains("| 2 | 66.7% | futex_wait <- do_futex |"),
            "{rendered}"
        );
    }
}
