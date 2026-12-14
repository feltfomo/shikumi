//! the machine's memory over each job step, from the samples inside it and the ones around it:
//! the least `MemAvailable`, the most `Shmem`, `AnonPages` and memory-filesystem use, and the
//! growth of the stall on memory, so a step's own pages can be told from what else held the
//! machine.

use std::fmt::Write as _;

use super::*;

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

/// each of `steps`, as the breakdown paired them, with the machine's memory over it; a step no
/// sample with the machine's memory surrounds, as in a record before 2.7, has none.
pub fn memory(record: &Record, steps: &[JobStep]) -> Vec<StepMemory> {
    let points: Vec<(u64, MachineMemory)> = record
        .samples
        .iter()
        .filter_map(|sample| Some((sample.at_ns, *sample.memory.as_deref()?)))
        .collect();
    steps
        .iter()
        .filter_map(|step| {
            let first = points
                .partition_point(|(at, _)| *at <= step.from_ns)
                .checked_sub(1)?;
            let last = points.partition_point(|(at, _)| *at < step.to_ns);
            let over = points.get(first..=last)?;
            let (_, before) = over.first()?;
            let (_, after) = over.last()?;
            Some(StepMemory {
                name: step.name.clone(),
                depth: step.depth,
                wall_ns: step.wall_ns(),
                samples: over.len(),
                least_available: over.iter().map(|(_, m)| m.available).min()?,
                most_shmem: over.iter().map(|(_, m)| m.shmem).max()?,
                most_anon: over.iter().map(|(_, m)| m.anon).max()?,
                most_filesystem_used: over.iter().filter_map(|(_, m)| m.filesystem_used).max(),
                stall: before.pressure.zip(after.pressure).map(|(a, b)| b.since(a)),
            })
        })
        .collect()
}

/// `steps` as a table in GiB and milliseconds, indented by how many steps enclose each.
pub fn render_memory(steps: &[StepMemory]) -> String {
    let gib = |bytes: u64| bytes as f64 / f64::from(1u32 << 30);
    let mut out = String::from(
        "\nthe machine's memory by job step, over the samples inside it and the ones around it \
         (GiB; the stall on memory in ms, some and full):\n",
    );
    writeln!(
        out,
        "{:>9} {:>7} {:>9} {:>9} {:>9} {:>9} {:>9} {:>9}  step",
        "wall s", "samples", "least av", "most shm", "most anon", "most fs", "stall s", "stall f"
    )
    .unwrap();
    if steps.is_empty() {
        out.push_str("no step has samples with the machine's memory around it\n");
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
            1,
            "the no-op step has no sample after it: {read:?}"
        );
        let cold = &read[0];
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
}
