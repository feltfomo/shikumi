//! the machine's memory over the whole run and over each job step, read from the samples inside
//! each and the ones around it, so a step's own pages can be told from what else held the machine.

use std::fmt::Write as _;

use super::*;

/// the row read over the whole run, from its first sample with memory to its last.
pub const WHOLE_RUN: &str = "the whole run";

/// the machine's memory over one job step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepMemory {
    pub name: String,
    pub depth: usize,
    pub wall_ns: u64,
    /// the samples from the last at or before the step's start to the first at or after its end
    /// that carry the machine's memory.
    pub samples: usize,
    pub least_available: u64,
    pub most_shmem: u64,
    pub most_anon: u64,
    /// none where no sample could read the memory filesystem.
    pub most_filesystem_used: Option<u64>,
    /// the stall on memory between the samples around the step, in microseconds; none where
    /// either carries none.
    pub stall: Option<crate::record::Stall>,
}

/// the machine's memory over the whole run, then over each of `steps` as the breakdown paired
/// them, so a command that marks no step still has its run's; a step no sample with the
/// machine's memory surrounds, as in a record before 2.7, has none, and nor has the run then.
pub fn memory(record: &Record, steps: &[JobStep]) -> Vec<StepMemory> {
    let points: Vec<(u64, MachineMemory)> = record
        .samples
        .iter()
        .filter_map(|sample| Some((sample.at_ns, *sample.memory.as_deref()?)))
        .collect();
    let whole = points
        .first()
        .zip(points.last())
        .and_then(|(first, last)| over(&points, WHOLE_RUN, 0, first.0, last.0, last.0 - first.0));
    whole
        .into_iter()
        .chain(steps.iter().filter_map(|step| {
            over(
                &points,
                &step.name,
                step.depth,
                step.from_ns,
                step.to_ns,
                step.wall_ns(),
            )
        }))
        .collect()
}

/// the row several runs' whole-run memory reads as together.
pub const TOGETHER: &str = "the runs together";

/// several runs' memory as one row: walls and samples added, the least available of any, the
/// most of each use, and the stalls added, unread if any run's is.
pub fn together(runs: &[StepMemory]) -> Option<StepMemory> {
    Some(StepMemory {
        name: TOGETHER.to_owned(),
        depth: 0,
        wall_ns: runs.iter().map(|run| run.wall_ns).sum(),
        samples: runs.iter().map(|run| run.samples).sum(),
        least_available: runs.iter().map(|run| run.least_available).min()?,
        most_shmem: runs.iter().map(|run| run.most_shmem).max()?,
        most_anon: runs.iter().map(|run| run.most_anon).max()?,
        most_filesystem_used: runs.iter().filter_map(|run| run.most_filesystem_used).max(),
        stall: runs
            .iter()
            .map(|run| run.stall)
            .collect::<Option<Vec<_>>>()
            .map(|stalls| crate::record::Stall {
                some_us: stalls.iter().map(|stall| stall.some_us).sum(),
                full_us: stalls.iter().map(|stall| stall.full_us).sum(),
            }),
    })
}

/// the memory over the samples from the last at or before `from_ns` to the first at or after
/// `to_ns`.
fn over(
    points: &[(u64, MachineMemory)],
    name: &str,
    depth: usize,
    from_ns: u64,
    to_ns: u64,
    wall_ns: u64,
) -> Option<StepMemory> {
    let (first, last) = super::around(points, |&(at, _)| at, (from_ns, to_ns))?;
    let over = &points[first..=last];
    let (_, before) = over.first()?;
    let (_, after) = over.last()?;
    Some(StepMemory {
        name: name.to_owned(),
        depth,
        wall_ns,
        samples: over.len(),
        least_available: over.iter().map(|(_, m)| m.available).min()?,
        most_shmem: over.iter().map(|(_, m)| m.shmem).max()?,
        most_anon: over.iter().map(|(_, m)| m.anon).max()?,
        most_filesystem_used: over.iter().filter_map(|(_, m)| m.filesystem_used).max(),
        stall: before.pressure.zip(after.pressure).map(|(a, b)| b.since(a)),
    })
}

/// `steps` as a table in GiB and milliseconds, indented by how many steps enclose each.
pub fn render_memory(steps: &[StepMemory]) -> String {
    let gib = |bytes: u64| bytes as f64 / f64::from(1u32 << 30);
    let mut out = String::from(
        "\nthe machine's memory over the whole run and by job step, over the samples inside each and \
         the ones around it (GiB; the stall on memory in ms, some and full):\n",
    );
    writeln!(
        out,
        "{:>9} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}  step",
        "wall s", "samples", "least av", "most shm", "most anon", "most fs", "stall s", "stall f"
    )
    .unwrap();
    if steps.is_empty() {
        out.push_str("no sample carries the machine's memory\n");
    }
    for step in steps {
        let fs = step
            .most_filesystem_used
            .map_or_else(|| "-".to_owned(), |used| format!("{:.2}", gib(used)));
        let (some, full) = step.stall.map_or_else(
            || ("-".to_owned(), "-".to_owned()),
            |stall| {
                (
                    format!("{:.1}", stall.some_us as f64 / 1e3),
                    format!("{:.1}", stall.full_us as f64 / 1e3),
                )
            },
        );
        writeln!(
            out,
            "{:>9.2} {:>7} {:>9.2} {:>9.2} {:>9.2} {fs:>9} {some:>9} {full:>9}  {}{}",
            step.wall_ns as f64 / 1e9,
            step.samples,
            gib(step.least_available),
            gib(step.most_shmem),
            gib(step.most_anon),
            "  ".repeat(step.depth),
            step.name
        )
        .unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    const GIB: u64 = 1 << 30;

    // a step's memory is read over the samples from the last at or before its start to the first
    // at or after its end: the least available and the most of each use among them, and the stall's
    // growth between the two ends. a step no sample with memory surrounds has none.
    #[test]
    fn a_step_s_memory_is_read_over_the_samples_around_it() {
        let sample = |ms: u64, available: u64, shmem: u64, stall: u64| {
            Line::Sample(Sample {
                at_ns: ms * MS,
                cpus: busy(ms),
                memory: Some(Box::new(MachineMemory {
                    available: available * GIB,
                    shmem: shmem * GIB,
                    anon: GIB,
                    filesystem_used: Some(shmem * GIB / 2),
                    pressure: Some(crate::record::Stall {
                        some_us: stall,
                        full_us: stall / 2,
                    }),
                    dirty: None,
                    writeback: None,
                    cached: None,
                })),
                ..Sample::default()
            })
        };
        let lines = vec![
            Line::Header(header()),
            sample(0, 20, 1, 0),
            mark(50, Edge::Start, "round 0 build cold c"),
            sample(100, 12, 9, 4_000),
            sample(200, 15, 6, 10_000),
            mark(250, Edge::End, "round 0 build cold c"),
            sample(300, 19, 2, 12_000),
            mark(400, Edge::Start, "round 0 build no-op c"),
            mark(450, Edge::End, "round 0 build no-op c"),
            end_at(450),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, std::num::NonZeroU64::new(MS).unwrap()).job_steps;
        let read = memory(&record, &steps);
        assert_eq!(
            read.len(),
            2,
            "the whole run, then the cold step; the no-op step has no sample after it: {read:?}"
        );
        assert_eq!(read[0].name, WHOLE_RUN);
        let cold = &read[1];
        assert_eq!(cold.samples, 4);
        assert_eq!(cold.least_available, 12 * GIB);
        assert_eq!(cold.most_shmem, 9 * GIB);
        assert_eq!(cold.most_filesystem_used, Some(9 * GIB / 2));
        assert_eq!(
            cold.stall,
            Some(crate::record::Stall {
                some_us: 12_000,
                full_us: 6_000
            })
        );
        let table = render_memory(&read);
        assert!(table.contains("round 0 build cold c"), "{table}");
        assert!(table.contains("12.00"), "{table}");
    }

    // a record whose command marks no job step, as a registry run's doesn't, still has the
    // machine's memory over the whole run, from its first sample with memory to its last.
    #[test]
    fn a_record_without_job_steps_has_its_memory_over_the_whole_run() {
        let sample = |ms: u64, available: u64, stall: u64| {
            Line::Sample(Sample {
                at_ns: ms * MS,
                cpus: busy(ms),
                memory: Some(Box::new(MachineMemory {
                    available: available * GIB,
                    shmem: GIB,
                    anon: 2 * GIB,
                    filesystem_used: None,
                    pressure: Some(crate::record::Stall {
                        some_us: stall,
                        full_us: stall / 4,
                    }),
                    dirty: None,
                    writeback: None,
                    cached: None,
                })),
                ..Sample::default()
            })
        };
        let lines = vec![
            Line::Header(header()),
            sample(0, 20, 1_000),
            sample(100, 14, 3_000),
            sample(200, 18, 9_000),
            end_at(200),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, std::num::NonZeroU64::new(MS).unwrap()).job_steps;
        assert!(steps.is_empty(), "{steps:?}");
        let read = memory(&record, &steps);
        assert_eq!(
            read,
            [StepMemory {
                name: WHOLE_RUN.to_owned(),
                depth: 0,
                wall_ns: 200 * MS,
                samples: 3,
                least_available: 14 * GIB,
                most_shmem: GIB,
                most_anon: 2 * GIB,
                most_filesystem_used: None,
                stall: Some(crate::record::Stall {
                    some_us: 8_000,
                    full_us: 2_000
                }),
            }]
        );
        assert!(render_memory(&read).contains(WHOLE_RUN));
    }

    // several runs' whole-run memory read together: their walls and samples added, the least
    // available of any, the most of each use, and their stalls added; a run without a stall
    // leaves the sum unread rather than short.
    #[test]
    fn runs_memory_together_takes_the_least_and_most_and_adds_the_stalls() {
        let run = |available: u64, anon: u64, stall: Option<u64>| StepMemory {
            name: WHOLE_RUN.to_owned(),
            depth: 0,
            wall_ns: 100 * MS,
            samples: 2,
            least_available: available * GIB,
            most_shmem: GIB,
            most_anon: anon * GIB,
            most_filesystem_used: None,
            stall: stall.map(|us| crate::record::Stall {
                some_us: us,
                full_us: us / 2,
            }),
        };
        let both = together(&[run(20, 2, Some(4_000)), run(16, 3, Some(6_000))]).unwrap();
        assert_eq!(both.name, TOGETHER);
        assert_eq!((both.wall_ns, both.samples), (200 * MS, 4));
        assert_eq!(both.least_available, 16 * GIB);
        assert_eq!(both.most_anon, 3 * GIB);
        assert_eq!(
            both.stall,
            Some(crate::record::Stall {
                some_us: 10_000,
                full_us: 5_000
            })
        );
        let unread = together(&[run(20, 2, Some(4_000)), run(16, 3, None)]).unwrap();
        assert_eq!(unread.stall, None);
        assert_eq!(together(&[]), None);
    }
}
