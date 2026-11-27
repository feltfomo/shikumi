//! the kernel's memory compaction over each job step: the growth of /proc/vmstat's compaction
//! counters and kcompactd's CPU between the samples around the step, so a late step can be set
//! beside the compaction in its round and row.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use super::*;

/// what the kernel compacted over one job step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepCompaction {
    pub name: String,
    pub depth: usize,
    pub wall_ns: u64,
    /// the growth of each counter between the samples around the step; none where either sample
    /// predates the record carrying them.
    pub counters: Option<BTreeMap<Compaction, u64>>,
    /// the CPU every kcompactd thread used between the same samples, in nanoseconds.
    pub kcompactd_ns: u64,
}

/// one sample's compaction state: when, kcompactd's ticks so far, and the counters.
struct Point<'a> {
    at_ns: u64,
    kcompactd_ticks: u64,
    counters: Option<&'a BTreeMap<Compaction, u64>>,
}

/// each of `steps`, as the breakdown paired them, with the compaction between the last sample at
/// or before its start and the first at or after its end; a step outside the samples has none.
pub fn compaction(record: &Record, steps: &[JobStep]) -> Vec<StepCompaction> {
    // a sample lists a process only when it changed, so each kcompactd's ticks are carried
    // forward from its last listing.
    let mut ticks: HashMap<ProcessKey, u64> = HashMap::new();
    let mut total = 0u64;
    let points: Vec<Point> = record
        .samples
        .iter()
        .map(|sample| {
            for process in &sample.processes {
                if process.comm.as_str().starts_with("kcompactd") {
                    let now = process.user_ticks + process.system_ticks;
                    let was = ticks.insert(process.key(), now).unwrap_or(now);
                    total += now.saturating_sub(was);
                }
            }
            Point {
                at_ns: sample.at_ns,
                kcompactd_ticks: total,
                counters: sample.compaction.as_ref(),
            }
        })
        .collect();
    let tick_ns = NS_PER_SECOND / record.header.ticks_per_second.get();
    steps
        .iter()
        .filter_map(|step| {
            let before = points[..points.partition_point(|p| p.at_ns <= step.from_ns)].last()?;
            let after = points.get(points.partition_point(|p| p.at_ns < step.to_ns))?;
            let counters = before.counters.zip(after.counters).map(|(a, b)| {
                Compaction::ALL
                    .iter()
                    .filter_map(|counter| {
                        let grew = b.get(counter)?.saturating_sub(*a.get(counter)?);
                        Some((*counter, grew))
                    })
                    .collect()
            });
            Some(StepCompaction {
                name: step.name.clone(),
                depth: step.depth,
                wall_ns: step.wall_ns(),
                counters,
                kcompactd_ns: (after.kcompactd_ticks - before.kcompactd_ticks) * tick_ns,
            })
        })
        .collect()
}

/// `steps` as a table: each step with any compaction, its counters' growth and kcompactd's CPU,
/// indented by how many steps enclose it.
pub fn render_compaction(steps: &[StepCompaction]) -> String {
    let mut out = String::from(
        "\nthe kernel's memory compaction by job step, between the samples around each; a step \
         with none is left out:\n",
    );
    let mut header = format!("{:>9} {:>14}", "wall s", "kcompactd ms");
    for counter in Compaction::ALL {
        write!(
            header,
            " {:>w$}",
            counter.as_str(),
            w = counter.as_str().len()
        )
        .unwrap();
    }
    writeln!(out, "{header}  step").unwrap();
    let mut shown = 0;
    for step in steps {
        let grew = step
            .counters
            .as_ref()
            .is_some_and(|counters| counters.values().any(|n| *n > 0));
        if !grew && step.kcompactd_ns == 0 {
            continue;
        }
        shown += 1;
        let mut line = format!(
            "{:>9.2} {:>14.3}",
            step.wall_ns as f64 / 1e9,
            step.kcompactd_ns as f64 / 1e6
        );
        for counter in Compaction::ALL {
            let value = step
                .counters
                .as_ref()
                .and_then(|counters| counters.get(counter))
                .map_or_else(|| "-".to_owned(), u64::to_string);
            write!(line, " {value:>w$}", w = counter.as_str().len()).unwrap();
        }
        writeln!(line, "  {}{}", "  ".repeat(step.depth), step.name).unwrap();
        out.push_str(&line);
    }
    if shown == 0 {
        out.push_str("no step saw any compaction, or the record carries no counters\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    // a step's compaction is the counters' growth and kcompactd's CPU between the samples around
    // it, kcompactd's ticks carried from its last listing; a step with none is left out of the
    // table, and a record without counters says so per counter.
    #[test]
    fn a_step_s_compaction_is_what_grew_between_the_samples_around_it() {
        let counters = |stall: u64, wake: u64| {
            Some(BTreeMap::from([
                (Compaction::CompactStall, stall),
                (Compaction::CompactDaemonWake, wake),
            ]))
        };
        let at = |ms: u64, ticks: u64| Sample {
            at_ns: ms * MS,
            cpus: busy(ticks),
            ..Sample::default()
        };
        let kcompactd = |ticks: u64| Process {
            comm: Comm::new(b"kcompactd0"),
            ..process(1, 99, 0, ticks)
        };
        let lines = vec![
            Line::Header(header()),
            Line::Sample(Sample {
                processes: vec![kcompactd(10)],
                compaction: counters(1, 5),
                ..at(0, 0)
            }),
            mark(50, Edge::Start, "round 0 build cold c"),
            Line::Sample(Sample {
                compaction: counters(1, 5),
                ..at(100, 1)
            }),
            Line::Sample(Sample {
                processes: vec![kcompactd(13)],
                compaction: counters(4, 6),
                ..at(200, 2)
            }),
            mark(250, Edge::End, "round 0 build cold c"),
            mark(260, Edge::Start, "round 0 build no-op c"),
            mark(270, Edge::End, "round 0 build no-op c"),
            Line::Sample(Sample {
                compaction: counters(4, 6),
                ..at(300, 3)
            }),
            end_at(300),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, std::num::NonZeroU64::new(MS).unwrap()).job_steps;
        let compacted = compaction(&record, &steps);
        assert_eq!(compacted.len(), 2);
        assert_eq!(
            compacted[0].counters.as_ref().unwrap()[&Compaction::CompactStall],
            3
        );
        assert_eq!(
            compacted[0].counters.as_ref().unwrap()[&Compaction::CompactDaemonWake],
            1
        );
        assert_eq!(compacted[0].kcompactd_ns, 3 * TICK_NS);
        assert_eq!(compacted[1].kcompactd_ns, 0);
        let table = render_compaction(&compacted);
        assert!(table.contains("round 0 build cold c"), "{table}");
        assert!(!table.contains("no-op"), "{table}");
    }
}
