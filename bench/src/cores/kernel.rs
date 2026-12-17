//! what the machine's kernel spent beside each job step, between the samples around the step.
//! that's its tasks' wait for a CPU, from /proc/pressure/cpu, and the CPU its kworker threads
//! used. kworkers run the kernel's deferred work, such as writing dirty pages back.

use std::fmt::Write as _;

use super::*;
use crate::record::Stall;

/// the kernel's work beside one job step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepKernel {
    pub name: String,
    pub depth: usize,
    pub wall_ns: u64,
    /// the machine's stall on CPU over the step. none where either sample has no pressure, as
    /// one from a record before 2.10 has none.
    pub cpu: Option<Stall>,
    /// the CPU every kworker thread used over the step, in nanoseconds.
    pub kworker_ns: u64,
}

/// the CPU every thread whose name starts with `prefix` had used by each sample, in clock ticks.
/// a sample lists a process only when it changed, so a thread's ticks carry forward from its
/// last listing. a thread first listed partway counts from that listing.
pub(super) fn threads_ticks(record: &Record, prefix: &str) -> Vec<u64> {
    let mut ticks: std::collections::HashMap<ProcessKey, u64> = std::collections::HashMap::new();
    let mut total = 0u64;
    record
        .samples
        .iter()
        .map(|sample| {
            for process in &sample.processes {
                if process.comm.as_str().starts_with(prefix) {
                    let now = process.user_ticks + process.system_ticks;
                    let was = ticks.insert(process.key(), now).unwrap_or(now);
                    total += now.saturating_sub(was);
                }
            }
            total
        })
        .collect()
}

/// each of `steps`, as the breakdown paired them, with the kernel's work between the last sample
/// at or before its start and the first at or after its end. a step outside the samples has none.
pub fn kernel(record: &Record, steps: &[JobStep]) -> Vec<StepKernel> {
    let kworker = threads_ticks(record, "kworker");
    let tick_ns = NS_PER_SECOND / record.header.ticks_per_second.get();
    let samples = &record.samples;
    steps
        .iter()
        .filter_map(|step| {
            let (first, last) =
                super::around(samples, |sample| sample.at_ns, (step.from_ns, step.to_ns))?;
            let (before, after) = (&samples[first], &samples[last]);
            Some(StepKernel {
                name: step.name.clone(),
                depth: step.depth,
                wall_ns: step.wall_ns(),
                cpu: before
                    .cpu_pressure
                    .zip(after.cpu_pressure)
                    .map(|(a, b)| b.since(a)),
                kworker_ns: (kworker[last] - kworker[first]) * tick_ns,
            })
        })
        .collect()
}

/// `steps` as a table: each step's wall, the machine's CPU stall some and full in seconds, and its
/// kworkers' CPU in milliseconds, indented by how many steps enclose it.
pub fn render_kernel(steps: &[StepKernel]) -> String {
    let mut out = String::from(
        "\nthe kernel beside each job step, between the samples around it: the machine's tasks' \
         wait for a CPU, some and full in seconds, and the CPU its kworker threads used:\n",
    );
    writeln!(
        out,
        "{:>9} {:>13} {:>12}  step",
        "wall s", "cpu stall s", "kworker ms"
    )
    .unwrap();
    for step in steps {
        let stall = crate::record::Stall::shown(step.cpu, crate::record::StallUnit::Seconds);
        writeln!(
            out,
            "{:>9.2} {:>13} {:>12.3}  {}{}",
            step.wall_ns as f64 / 1e9,
            stall,
            crate::ms(step.kworker_ns),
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

    // a step's kworker CPU is the growth of every kworker thread's ticks between the samples
    // around it, a thread listed only when it changed carried forward, and other threads left
    // out. its CPU stall is the pressure's growth over the same samples.
    #[test]
    fn a_step_s_kernel_work_is_what_grew_between_its_samples() {
        let stall = |some_us| Stall {
            some_us,
            full_us: 0,
        };
        let thread = |pid: u32, name: &str, ticks: u64| Process {
            comm: Comm::new(name.as_bytes()),
            ..process(pid, 2, 0, ticks)
        };
        let at = |at_ms: u64, some_us: u64, processes: Vec<Process>| {
            Line::Sample(Sample {
                processes,
                cpu_pressure: Some(stall(some_us)),
                cgroup_usec: None,
                ..job_sample(at_ms, 0)
            })
        };
        let lines = vec![
            Line::Header(header()),
            at(
                0,
                100,
                vec![thread(10, "kworker/3:1", 5), thread(11, "rustc", 7)],
            ),
            mark(50, Edge::Start, "round 0 build cold c"),
            at(
                100,
                400,
                vec![thread(10, "kworker/3:1", 9), thread(12, "kworker/u32:0", 2)],
            ),
            at(200, 400, vec![thread(11, "rustc", 90)]),
            mark(250, Edge::End, "round 0 build cold c"),
            at(300, 1000, vec![thread(12, "kworker/u32:0", 6)]),
            end_at(300),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, std::num::NonZeroU64::new(MS).unwrap()).job_steps;
        let [step] = &kernel(&record, &steps)[..] else {
            panic!("one step: {steps:?}");
        };
        // from the sample at 0 to the one at 300: kworker/3:1 grew 4, kworker/u32:0 grew 4 from
        // its first listing. rustc's 83 aren't a kworker's.
        assert_eq!(step.kworker_ns, 8 * TICK_NS);
        assert_eq!(step.cpu, Some(stall(900)));
        let table = render_kernel(std::slice::from_ref(step));
        assert!(table.contains("0.00/0.00"), "{table}");
        assert!(table.contains("round 0 build cold c"), "{table}");
    }
}
