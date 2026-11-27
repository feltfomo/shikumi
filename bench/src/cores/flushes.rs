//! each flush step beside what the kernel had yet to write as it started, and the flushes summed
//! by the step enclosing them and over the record, so a flush's wall can be set against the bytes
//! it waited on.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::*;

/// one flush step: a step whose start mark carries a writeback reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flush {
    pub name: String,
    /// the step directly enclosing it; none for a flush outside every step.
    pub within: Option<String>,
    pub wall_ns: u64,
    pub ended: bool,
    pub writeback: Writeback,
}

/// `steps`' flushes, in the order the breakdown keeps them, each with the step directly
/// enclosing it.
pub fn flushes(steps: &[JobStep]) -> Vec<Flush> {
    // the breakdown orders steps by start with an enclosing step first, so the steps enclosing
    // one are the latest seen at each depth above it.
    let mut enclosing: Vec<&str> = Vec::new();
    let mut flushes = Vec::new();
    for step in steps {
        enclosing.truncate(step.depth);
        if let Some(writeback) = &step.writeback {
            flushes.push(Flush {
                name: step.name.clone(),
                within: enclosing.last().map(|&name| name.to_owned()),
                wall_ns: step.wall_ns(),
                ended: step.ended,
                writeback: writeback.clone(),
            });
        }
        enclosing.push(&step.name);
    }
    flushes
}

/// the flushes of one enclosing step, or of the whole record, summed.
#[derive(Debug, Default)]
struct Sum {
    flushes: usize,
    unread: usize,
    wall_ns: u64,
    dirty_bytes: u64,
    writeback_bytes: u64,
}

impl Sum {
    fn add(&mut self, flush: &Flush) {
        self.flushes += 1;
        self.wall_ns += flush.wall_ns;
        match flush.writeback {
            Writeback::Read {
                dirty_bytes,
                writeback_bytes,
            } => {
                self.dirty_bytes += dirty_bytes;
                self.writeback_bytes += writeback_bytes;
            }
            Writeback::Unread { .. } => self.unread += 1,
        }
    }

    fn line(&self, out: &mut String, label: &str) {
        writeln!(
            out,
            "{:>8} {:>8} {:>9.3} {:>11.2} {:>14.2}  {label}",
            self.flushes,
            self.unread,
            self.wall_ns as f64 / 1e9,
            mib(self.dirty_bytes),
            mib(self.writeback_bytes),
        )
        .unwrap();
    }
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// `flushes` as a table, one row each, then their sums by the step enclosing them, in the order
/// those first enclose one, and over all.
pub fn render_flushes(flushes: &[Flush]) -> String {
    let mut out = String::from(
        "\nthe flushes, each with what the kernel had yet to write as it started, from \
         /proc/meminfo's Dirty and Writeback read just before its sync:\n",
    );
    if flushes.is_empty() {
        out.push_str("no flush step carries a writeback reading\n");
        return out;
    }
    writeln!(
        out,
        "{:>9} {:>11} {:>14}  step",
        "wall s", "dirty MiB", "writeback MiB"
    )
    .unwrap();
    let mut by: Vec<(Option<&str>, Sum)> = Vec::new();
    let mut at: HashMap<Option<&str>, usize> = HashMap::new();
    let mut overall = Sum::default();
    for flush in flushes {
        let ended = if flush.ended { "" } else { " (never ended)" };
        let wall = flush.wall_ns as f64 / 1e9;
        match &flush.writeback {
            Writeback::Read {
                dirty_bytes,
                writeback_bytes,
            } => writeln!(
                out,
                "{wall:>9.3} {:>11.2} {:>14.2}  {}{ended}",
                mib(*dirty_bytes),
                mib(*writeback_bytes),
                flush.name
            ),
            Writeback::Unread { why } => writeln!(
                out,
                "{wall:>9.3} {:>11} {:>14}  {}{ended}: unread, {why}",
                "-", "-", flush.name
            ),
        }
        .unwrap();
        let within = flush.within.as_deref();
        let index = *at.entry(within).or_insert_with(|| {
            by.push((within, Sum::default()));
            by.len() - 1
        });
        by[index].1.add(flush);
        overall.add(flush);
    }
    out.push_str("\nby the step enclosing them, then over every flush:\n");
    writeln!(
        out,
        "{:>8} {:>8} {:>9} {:>11} {:>14}  within",
        "flushes", "unread", "wall s", "dirty MiB", "writeback MiB"
    )
    .unwrap();
    for (within, sum) in &by {
        sum.line(&mut out, within.unwrap_or("outside every step"));
    }
    overall.line(&mut out, "every flush");
    out
}

#[cfg(test)]
mod tests {
    use shikumi_contract::Text;

    use super::*;
    use crate::cores::fixtures::*;

    const MIB: u64 = 1024 * 1024;

    fn read(dirty_mib: u64, writeback_mib: u64) -> Writeback {
        Writeback::Read {
            dirty_bytes: dirty_mib * MIB,
            writeback_bytes: writeback_mib * MIB,
        }
    }

    // a flush mark's planted bytes come back with its wall and the step enclosing it, a step
    // without a reading isn't a flush, and the table prints each flush's bytes, their sum per
    // enclosing step and over all, with an unread flush counted and its bytes left out.
    #[test]
    fn a_flush_mark_s_bytes_read_back_beside_its_wall_by_round_and_overall() {
        let mut plan = Plan::new(31);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 1);
        let unread = Writeback::Unread {
            why: Text::new("reading /proc/meminfo: gone").unwrap(),
        };
        for line in [
            mark(0, Edge::Start, "bar"),
            mark(0, Edge::Start, "round 0"),
            flushed(100, "round 0 flush", read(64, 2)),
            mark(1100, Edge::End, "round 0 flush"),
            mark(1100, Edge::Start, "round 0 build"),
            mark(1200, Edge::End, "round 0 build"),
            flushed(1200, "round 0 flush", read(32, 0)),
            mark(1700, Edge::End, "round 0 flush"),
            mark(1700, Edge::End, "round 0"),
            mark(1700, Edge::Start, "round 1"),
            flushed(1800, "round 1 flush", read(0, 16)),
            mark(2000, Edge::End, "round 1 flush"),
            flushed(2000, "round 1 flush", unread.clone()),
            mark(2500, Edge::End, "round 1 flush"),
            mark(2500, Edge::End, "round 1"),
            mark(2600, Edge::End, "bar"),
            flushed(2700, "loose flush", read(1, 1)),
            mark(2800, Edge::End, "loose flush"),
        ] {
            plan.line(line);
        }
        let steps = breakdown(&plan.record(), SECOND).job_steps;
        let got = flushes(&steps);
        let shown: Vec<(&str, Option<&str>, u64, &Writeback)> = got
            .iter()
            .map(|flush| {
                (
                    flush.name.as_str(),
                    flush.within.as_deref(),
                    flush.wall_ns / MS,
                    &flush.writeback,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                ("round 0 flush", Some("round 0"), 1000, &read(64, 2)),
                ("round 0 flush", Some("round 0"), 500, &read(32, 0)),
                ("round 1 flush", Some("round 1"), 200, &read(0, 16)),
                ("round 1 flush", Some("round 1"), 500, &unread),
                ("loose flush", None, 100, &read(1, 1)),
            ]
        );
        let table = render_flushes(&got);
        // each flush's own row: wall, dirty MiB, writeback MiB.
        assert!(
            table.contains("1.000       64.00           2.00  round 0 flush"),
            "{table}"
        );
        assert!(
            table.contains("0.500           -              -  round 1 flush: unread"),
            "{table}"
        );
        assert!(table.contains("reading /proc/meminfo: gone"), "{table}");
        // by enclosing step: count, unread, wall, dirty, writeback.
        assert!(
            table.contains("2        0     1.500       96.00           2.00  round 0"),
            "{table}"
        );
        assert!(
            table.contains("2        1     0.700        0.00          16.00  round 1"),
            "{table}"
        );
        assert!(
            table.contains("1        0     0.100        1.00           1.00  outside every step"),
            "{table}"
        );
        assert!(
            table.contains("5        1     2.300       97.00          19.00  every flush"),
            "{table}"
        );
        assert!(!table.contains("round 0 build"), "{table}");
    }

    // a record with no flush marks, as one before 2.3 is, says so rather than printing a table.
    #[test]
    fn a_record_without_flush_readings_says_so() {
        let table = render_flushes(&[]);
        assert!(table.contains("no flush step"), "{table}");
    }
}
