//! the Nix daemon's samples inside windows of a system-wide capture, by kernel stack: its switches
//! off its CPU while an ingest owner waits on it, or over a build's hold.

use std::collections::BTreeMap;
use std::path::Path;

use crate::perf_data::Symbols;

/// how many kernel frames, innermost first, name a stack: enough to tell an fsync from a lock wait
/// or a socket read, few enough that the same wait reached from two callers counts as one.
const FRAMES: usize = 6;

/// the command the daemon's connection processes run under.
const DAEMON: &str = "nix-daemon";

/// what a sample with no kernel frames is counted under: a cpu-clock sample taken in the program.
pub(super) const IN_THE_PROGRAM: &str = "in the program";

/// one owner wait, from an observer's `daemoncpu` line: the owner's pid, the round its worktree
/// names, and when the daemon's capture was on for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerWait {
    pub pid: i64,
    pub round: Option<u32>,
    pub from_ns: u64,
    pub to_ns: u64,
}

/// the owner waits in an observer's perf-extra.tsv, from its `daemoncpu` lines, one per
/// `shikumi ingest --wait`, on the monotonic clock its captures use: `daemoncpu <pid> <on ns>
/// <off ns> <enable> <disable> <worktree>`. any other line is another capture's.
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

/// the daemon's samples within each window, keyed as the windows are, by kernel stack, and the
/// same over every window. an owner's windows are keyed by round, `None` for a wait whose worktree
/// named none.
#[derive(Debug, PartialEq, Eq)]
pub struct DaemonSamples<K> {
    pub by_window: BTreeMap<K, BTreeMap<String, u64>>,
    pub total: BTreeMap<String, u64>,
    pub windows: usize,
}

/// the daemon's samples in `system`, a system-wide capture with kernel chains, within `windows`,
/// each a key and its span on the capture's clock, its frames named from `kallsyms`, this boot's
/// symbols. the capture is read within the windows only, on every core, as `bar late` reads it.
/// windows that overlap are refused, since a sample in both would count twice in the total; an
/// owner's waits and a job's builds never do.
pub fn daemon_samples<K: Ord + Clone>(
    system: &Path,
    windows: &[(K, u64, u64)],
    kallsyms: &Path,
) -> Result<DaemonSamples<K>, String> {
    let spans: Vec<(u64, u64)> = windows.iter().map(|(_, from, to)| (*from, *to)).collect();
    let mut ordered = spans.clone();
    ordered.sort_unstable();
    if let Some(pair) = ordered.windows(2).find(|pair| pair[1].0 < pair[0].1) {
        return Err(format!(
            "the windows {:?} and {:?} overlap, so a sample in both would count twice",
            pair[0], pair[1]
        ));
    }
    let (read, _) = crate::perf_data::read(system, &spans)?;
    let symbols = Symbols::read(kallsyms)?;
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
    let mut sorted: Vec<&(K, u64, u64)> = windows.iter().collect();
    sorted.sort_by_key(|(_, from, _)| *from);
    let mut counted = DaemonSamples {
        by_window: BTreeMap::new(),
        total: BTreeMap::new(),
        windows: windows.len(),
    };
    for sample in read
        .samples
        .iter()
        .filter(|sample| named(sample.pid, sample.at_ns) == DAEMON)
    {
        let k = sorted.partition_point(|(_, from, _)| *from <= sample.at_ns);
        let Some((key, _, to)) = k.checked_sub(1).map(|k| sorted[k]) else {
            continue;
        };
        if sample.at_ns > *to {
            continue;
        }
        let stack = if sample.kernel.is_empty() {
            IN_THE_PROGRAM.to_owned()
        } else {
            symbols.chain(&sample.kernel, FRAMES)
        };
        *counted
            .by_window
            .entry(key.clone())
            .or_default()
            .entry(stack.clone())
            .or_default() += 1;
        *counted.total.entry(stack).or_default() += 1;
    }
    Ok(counted)
}

/// `switches` as a table: every stack over all rounds with its count and share, most first, then
/// each round's three commonest.
pub fn render_owner(switches: &DaemonSamples<Option<u32>>) -> String {
    let all: u64 = switches.total.values().sum();
    let mut out = format!(
        "the daemon's switches off its CPU in {} owner waits: {all}, counted, not timed, since the \
         capture records each switch out and not the switch back in\n\n| switches | share | kernel stack, innermost first |\n| --- | --- | --- |\n",
        switches.windows
    );
    for (stack, count) in ranked(&switches.total) {
        let share = 100.0 * *count as f64 / all.max(1) as f64;
        out.push_str(&format!("| {count} | {share:.1}% | {stack} |\n"));
    }
    out.push_str("\n| round | switches | commonest stacks |\n| --- | --- | --- |\n");
    for (round, counts) in &switches.by_window {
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
pub(super) fn ranked(counts: &BTreeMap<String, u64>) -> Vec<(&String, &u64)> {
    let mut ranked: Vec<(&String, &u64)> = counts.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    ranked
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    // two windows that overlap are refused before the capture is read, naming both, since a
    // sample in both would count twice in the total; windows that only touch are taken.
    #[test]
    fn overlapping_windows_are_refused_before_the_capture_is_read() {
        let missing = Path::new("/nonexistent/capture");
        let refused = daemon_samples(
            missing,
            &[("a", 0, 10 * MS), ("b", 5 * MS, 20 * MS)],
            missing,
        )
        .unwrap_err();
        assert!(refused.contains("overlap"), "{refused}");
        let touching = daemon_samples(
            missing,
            &[("a", 0, 10 * MS), ("b", 10 * MS, 20 * MS)],
            missing,
        )
        .unwrap_err();
        assert!(!touching.contains("overlap"), "{touching}");
    }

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
        let waits = [(Some(3), 0, 50 * MS), (Some(4), 400 * MS, 450 * MS)];
        let counted = daemon_samples(&system, &waits, &kallsyms).unwrap();
        let futex = "futex_wait <- do_futex".to_owned();
        let sync = "btrfs_sync_file".to_owned();
        assert_eq!(
            counted.total,
            BTreeMap::from([(futex.clone(), 2), (sync.clone(), 1)]),
            "the switch at 300 ms is outside every wait and the shikumi one isn't the daemon's"
        );
        assert_eq!(
            counted.by_window,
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
