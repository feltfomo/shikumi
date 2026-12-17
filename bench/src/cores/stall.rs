//! each job step's stall on storage I/O, placed on where it fell: the step's own cgroup, the
//! machine's swap beside it, and the tasks outside the cgroup, with the processes that wrote most
//! inside the step.

use std::fmt::Write as _;

use super::*;
use crate::record::Stall;

/// what a reading has of one count of a step's own cgroup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnRead<T> {
    /// the step ran in no cgroup of its own, so nothing is its own.
    Uncounted,
    /// its cgroup didn't give the count, as a kernel without it doesn't. it's never read as none.
    NotRead,
    Read(T),
}

/// one process's writes inside a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Writer {
    pub pid: u32,
    pub comm: String,
    pub placement: Placement,
    pub bytes: ProcessIo,
}

/// one job step's stall on storage I/O and what was beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepStall {
    pub name: String,
    pub depth: usize,
    pub wall_ns: u64,
    /// the machine's stall over the step. none where either end's sample has no pressure.
    pub machine: Option<Stall>,
    /// the stall of the tasks in the step's own cgroup.
    pub own: OwnRead<Stall>,
    /// pages the machine swapped in and out over the step. none where vmstat gave no count.
    pub swapped: Option<Swapped>,
    /// pages the step's own cgroup swapped in and out.
    pub own_swapped: OwnRead<Swapped>,
    /// /proc/meminfo's `Dirty` at the step's start, in bytes, from the last sample at or before
    /// it. it's what the step began with still to write.
    pub start_dirty: Option<u64>,
    /// /proc/meminfo's `Writeback` at the step's start, read as `start_dirty` is.
    pub start_writeback: Option<u64>,
    /// the most /proc/meminfo's `Dirty` held over the step, in bytes.
    pub most_dirty: Option<u64>,
    /// the most /proc/meminfo's `Writeback` held over the step, in bytes.
    pub most_writeback: Option<u64>,
    /// every process that wrote inside the step, most written first.
    pub writers: Vec<Writer>,
}

impl StepStall {
    /// the time over the step some task outside its own cgroup was stalled while none of the
    /// cgroup's was. it's the machine's `some` less the cgroup's, which lies inside it. none
    /// unless both are read.
    ///
    /// `full` has no such difference. it's the time every non-idle task of its scope was stalled
    /// at once, per Documentation/accounting/psi.rst as docs.kernel.org served it on 2026-12-10.
    /// so the machine's full time lies inside the cgroup's, not beside it.
    pub fn outside_some_us(&self) -> Option<u64> {
        match (self.machine, self.own) {
            (Some(machine), OwnRead::Read(own)) => {
                Some(machine.some_us.saturating_sub(own.some_us))
            }
            _ => None,
        }
    }
}

/// the step cgroup `dir`'s last listing at or before sample `at`, by place in the record. none if
/// it wasn't listed by then. a cgroup is listed only when a count of it changed, so its value at
/// a sample is its last listing before it.
fn listed<'a>(record: &'a Record, dir: &str, at: usize) -> Option<&'a StepUsage> {
    record.samples[..=at]
        .iter()
        .rev()
        .find_map(|sample| sample.steps.iter().find(|step| step.dir.as_str() == dir))
}

/// a cgroup's count over a step: what it had at the step's last sample against what it had at
/// the step's first, or against none where it wasn't listed by then, since a cgroup made inside
/// the step starts its counts at none.
fn over<T: Copy>(
    before: Option<&StepUsage>,
    after: Option<&StepUsage>,
    count: impl Fn(&StepUsage) -> Option<T>,
    since: impl Fn(T, T) -> T,
) -> OwnRead<T> {
    let Some(after) = after.and_then(&count) else {
        return OwnRead::NotRead;
    };
    match before {
        None => OwnRead::Read(after),
        Some(before) => count(before).map_or(OwnRead::NotRead, |before| {
            OwnRead::Read(since(after, before))
        }),
    }
}

fn own_swapped(step: &StepUsage) -> Option<Swapped> {
    let memory = step.memory?;
    Some(Swapped {
        pages_in: memory.pswpin?,
        pages_out: memory.pswpout?,
    })
}

/// the machine's stall on storage I/O over the stretch from `from_ns` to `to_ns`, from the samples
/// around it. none where no sample surrounds it or either lacks the reading.
pub fn machine_stall(record: &Record, (from_ns, to_ns): (u64, u64)) -> Option<Stall> {
    let samples = &record.samples;
    let (first, last) = super::around(samples, |sample| sample.at_ns, (from_ns, to_ns))?;
    samples[first]
        .io_pressure
        .zip(samples[last].io_pressure)
        .map(|(before, after)| after.since(before))
}

/// each of `steps`, as the breakdown paired them, with its stall on storage I/O. a step no
/// sample surrounds has none. every count is read over the samples from the last at or before the
/// step's start to the first at or after its end, as the memory reading reads them.
pub fn stall(record: &Record, steps: &[JobStep]) -> Vec<StepStall> {
    let samples = &record.samples;
    let surrounded: Vec<(&JobStep, (usize, usize))> = steps
        .iter()
        .filter_map(|step| {
            let around = super::around(samples, |sample| sample.at_ns, (step.from_ns, step.to_ns))?;
            Some((step, around))
        })
        .collect();
    let stretches: Vec<(usize, usize)> = surrounded.iter().map(|(_, around)| *around).collect();
    surrounded
        .into_iter()
        .zip(own_io_each(samples, &stretches))
        .map(|((step, (first, last)), (owns, _))| {
            let (before, after) = (&samples[first], &samples[last]);
            let (own, own_swapped) = match &step.cgroup {
                None => (OwnRead::Uncounted, OwnRead::Uncounted),
                Some(dir) => {
                    let (was, is) = (
                        listed(record, dir.as_str(), first),
                        listed(record, dir.as_str(), last),
                    );
                    (
                        over(was, is, |step| step.io_pressure, Stall::since),
                        over(was, is, own_swapped, Swapped::since),
                    )
                }
            };
            let around = &samples[first..=last];
            let most = |count: fn(&MachineMemory) -> Option<u64>| {
                around
                    .iter()
                    .filter_map(|sample| sample.memory.as_deref().and_then(count))
                    .max()
            };
            let mut writers: Vec<Writer> = owns
                .into_iter()
                .filter(|own| own.bytes.write_bytes > 0 || write_calls(own.bytes) > 0)
                .map(|own| Writer {
                    pid: own.key.pid,
                    comm: own.comm.as_str().to_owned(),
                    placement: own.placement,
                    bytes: own.bytes,
                })
                .collect();
            writers.sort_by(|a, b| {
                b.bytes
                    .write_bytes
                    .cmp(&a.bytes.write_bytes)
                    .then(write_calls(b.bytes).cmp(&write_calls(a.bytes)))
                    .then(a.pid.cmp(&b.pid))
            });
            StepStall {
                name: step.name.clone(),
                depth: step.depth,
                wall_ns: step.wall_ns(),
                machine: machine_stall(record, (step.from_ns, step.to_ns)),
                own,
                swapped: before.swap.zip(after.swap).map(|(a, b)| b.since(a)),
                own_swapped,
                start_dirty: before.memory.as_deref().and_then(|memory| memory.dirty),
                start_writeback: before.memory.as_deref().and_then(|memory| memory.writeback),
                most_dirty: most(|memory| memory.dirty),
                most_writeback: most(|memory| memory.writeback),
                writers,
            }
        })
        .collect()
}

/// how many of a step's writers a reading names before it sums the rest.
const WRITERS_SHOWN: usize = 3;

fn seconds(stall: Option<Stall>) -> String {
    Stall::shown(stall, crate::record::StallUnit::Seconds)
}

fn own_text<T>(read: OwnRead<T>, text: impl Fn(T) -> String) -> String {
    match read {
        OwnRead::Uncounted => "no cgroup".to_owned(),
        OwnRead::NotRead => "not read".to_owned(),
        OwnRead::Read(value) => text(value),
    }
}

fn pages(swapped: Swapped) -> String {
    format!("{}/{}", swapped.pages_in, swapped.pages_out)
}

/// what the reading says of delay accounting, which alone would split a step's own stall
/// between the processes in its cgroup.
fn delay_accounting(on: Option<bool>) -> &'static str {
    match on {
        Some(false) => {
            "delay accounting was off (kernel.task_delayacct 0), so a step's own stall isn't split \
             between the processes in its cgroup, such as a build and its owner: the writers below \
             say what each wrote, not how long each waited"
        }
        Some(true) => {
            "delay accounting was on, but the record doesn't read it, so a step's own stall isn't \
             split between the processes in its cgroup, such as a build and its owner: the writers \
             below say what each wrote, not how long each waited"
        }
        None => {
            "whether delay accounting was on wasn't read, and the record doesn't read it, so a \
             step's own stall isn't split between the processes in its cgroup"
        }
    }
}

/// the bytes a process passed through write calls, none where they weren't read.
fn write_calls(bytes: ProcessIo) -> u64 {
    bytes.write_call_bytes.unwrap_or(0)
}

/// `steps` as a table: each step's stall, some and full in seconds, on the machine and on its own
/// cgroup, the some only tasks outside it stalled, the pages swapped in and out, the most dirty
/// and writeback, and its writers, indented by how many steps enclose it.
pub fn render_stall(record: &Record, steps: &[StepStall]) -> String {
    let mib = crate::mib;
    let mut out = String::from(
        "\nthe stall on storage I/O by job step, some/full in seconds: the machine's, the step's \
         own cgroup's, and outside, the some seconds only tasks outside the step's cgroup were \
         stalled, with no full beside it, since full counts every task of its scope at once; \
         pages swapped in/out by the machine and by the step's cgroup; dirty and writeback at \
         the step's start, then the most of each over it, in MiB; then each writer by pid, with \
         the MiB it dirtied for writeback and the MiB it passed through write calls, to files, \
         pipes, sockets and the terminal alike, an upper bound that says nothing of where they \
         went. bytes a child wrote that no sample listed are on the process that reaped it, so \
         the writers add up to what was written, but the split between a child and its reaper \
         isn't exact:\n",
    );
    writeln!(out, "{}", delay_accounting(record.header.delay_accounting)).unwrap();
    writeln!(
        out,
        "{:>9} {:>13} {:>13} {:>13} {:>15} {:>15} {:>11} {:>11} {:>9} {:>9}  step, then its \
         writers",
        "wall s",
        "machine",
        "own",
        "outside some",
        "swapped",
        "own swapped",
        "start dirty",
        "start wb",
        "dirty",
        "writeback"
    )
    .unwrap();
    if steps.is_empty() {
        out.push_str("no step has samples around it\n");
    }
    let most =
        |bytes: Option<u64>| bytes.map_or_else(|| "-".to_owned(), |b| format!("{:.1}", mib(b)));
    for step in steps {
        let calls = |bytes: Option<u64>| {
            bytes.map_or_else(|| "not read".to_owned(), |b| format!("{:.1} MiB", mib(b)))
        };
        let mut writers = String::new();
        let mut rest = (0, ProcessIo::default());
        for (at, writer) in step.writers.iter().enumerate() {
            if at >= WRITERS_SHOWN {
                rest.0 += 1;
                rest.1.add(writer.bytes);
                continue;
            }
            write!(
                writers,
                "; {} {} ({}) {:.1} MiB block, {} through write calls",
                writer.pid,
                writer.comm,
                writer.placement,
                mib(writer.bytes.write_bytes),
                calls(writer.bytes.write_call_bytes)
            )
            .unwrap();
        }
        if rest.0 > 0 {
            write!(
                writers,
                "; {} more {:.1} MiB block, {} through write calls",
                rest.0,
                mib(rest.1.write_bytes),
                calls(rest.1.write_call_bytes)
            )
            .unwrap();
        }
        writeln!(
            out,
            "{:>9.2} {:>13} {:>13} {:>13} {:>15} {:>15} {:>11} {:>11} {:>9} {:>9}  {}{}{writers}",
            step.wall_ns as f64 / 1e9,
            seconds(step.machine),
            own_text(step.own, |stall| seconds(Some(stall))),
            step.outside_some_us().map_or_else(
                || "not read".to_owned(),
                |us| format!("{:.2}", us as f64 / 1e6)
            ),
            step.swapped.map_or_else(|| "not read".to_owned(), pages),
            own_text(step.own_swapped, pages),
            most(step.start_dirty),
            most(step.start_writeback),
            most(step.most_dirty),
            most(step.most_writeback),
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

    const DIR: &str = "shikumi-step-1-1-build";

    fn stall(some_s: u64, full_s: u64) -> Option<Stall> {
        Some(Stall {
            some_us: some_s * 1_000_000,
            full_us: full_s * 1_000_000,
        })
    }

    fn step_read(io_pressure: Option<Stall>, pswpout: Option<u64>) -> StepUsage {
        StepUsage {
            io_pressure,
            memory: Some(CgroupMemory {
                pswpin: Some(0),
                pswpout,
                file_dirty: Some(0),
                file_writeback: Some(0),
                workingset_refault_anon: Some(0),
            }),
            ..read_at(DIR, 0)
        }
    }

    fn machine(at_ms: u64, io: Option<Stall>, pages_out: u64, steps: Vec<StepUsage>) -> Line {
        Line::Sample(Sample {
            io_pressure: io,
            swap: Some(Swapped {
                pages_in: 0,
                pages_out,
            }),
            steps,
            ..job_sample(at_ms, 0)
        })
    }

    // a step's own cgroup stalled some 5 s of the machine's 7 and full 4 s of its 6. the reading
    // places the 2 s of some only tasks outside the cgroup stalled beside it. it draws no full
    // difference, since the machine's full time lies inside the cgroup's.
    #[test]
    fn a_step_s_stall_is_placed_on_its_cgroup_with_only_the_outside_some_beside_it() {
        let lines = vec![
            Line::Header(with_job(header())),
            machine(0, stall(0, 0), 0, vec![]),
            counted(10, Edge::Start, "round 0 build", made(DIR)),
            machine(100, stall(1, 1), 0, vec![step_read(stall(0, 0), Some(0))]),
            machine(
                900,
                stall(7, 6),
                1_000,
                vec![step_read(stall(5, 4), Some(1_000))],
            ),
            counted(950, Edge::End, "round 0 build", final_read(DIR, 0)),
            machine(1_000, stall(7, 6), 1_000, vec![]),
            end_at(1_000),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, SECOND).job_steps;
        let read = super::stall(&record, &steps);
        let build = &read[0];
        assert_eq!(build.own, OwnRead::Read(stall(5, 4).unwrap()));
        assert_eq!(build.machine, stall(7, 6));
        assert_eq!(build.outside_some_us(), Some(2_000_000));
        assert_eq!(
            build.own_swapped,
            OwnRead::Read(Swapped {
                pages_in: 0,
                pages_out: 1_000
            })
        );
        assert_eq!(
            build.swapped,
            Some(Swapped {
                pages_in: 0,
                pages_out: 1_000
            })
        );
        let table = render_stall(&record, &read);
        assert!(table.contains("5.00/4.00"), "{table}");
        assert!(!table.contains("2.00/2.00"), "{table}");
        assert!(table.contains("outside some"), "{table}");
        assert!(table.contains("delay accounting was off"), "{table}");
    }

    // a step's dirty and writeback at its start are the last sample's at or before it, apart
    // from the most of each over the step. a build that starts with 250 MiB still to write is
    // read so, whatever the step later grows or flushes to.
    #[test]
    fn a_step_s_dirty_at_its_start_is_the_sample_before_it() {
        const MIB: u64 = 1 << 20;
        let with = |at_ms: u64, dirty: u64, writeback: u64| {
            Line::Sample(Sample {
                memory: Some(Box::new(MachineMemory {
                    dirty: Some(dirty * MIB),
                    writeback: Some(writeback * MIB),
                    ..MachineMemory::default()
                })),
                cgroup_usec: None,
                ..job_sample(at_ms, 0)
            })
        };
        let lines = vec![
            Line::Header(header()),
            with(0, 250, 180),
            mark(
                10,
                Edge::Start,
                "round 0 build edit-after-cold c: timed build",
            ),
            with(100, 300, 40),
            with(200, 20, 0),
            mark(
                250,
                Edge::End,
                "round 0 build edit-after-cold c: timed build",
            ),
            with(300, 0, 0),
            end_at(300),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, SECOND).job_steps;
        let [build] = &super::stall(&record, &steps)[..] else {
            panic!("one step");
        };
        assert_eq!(
            (build.start_dirty, build.start_writeback),
            (Some(250 * MIB), Some(180 * MIB))
        );
        assert_eq!(build.most_dirty, Some(300 * MIB));
        let table = render_stall(&record, std::slice::from_ref(build));
        assert!(table.contains("start dirty"), "{table}");
        assert!(table.contains("250.0"), "{table}");
    }

    // a cgroup that gives no io.pressure, or a memory.stat without pswpout, reads as not read for
    // that count, never as a stall or a swap of none.
    #[test]
    fn a_count_the_cgroup_doesn_t_give_is_not_read_never_none() {
        let lines = vec![
            Line::Header(with_job(header())),
            machine(0, stall(0, 0), 0, vec![]),
            counted(10, Edge::Start, "round 0 build", made(DIR)),
            machine(100, stall(1, 1), 0, vec![step_read(None, None)]),
            machine(900, stall(3, 2), 10, vec![step_read(None, None)]),
            counted(950, Edge::End, "round 0 build", final_read(DIR, 0)),
            machine(1_000, stall(3, 2), 10, vec![]),
            end_at(1_000),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, SECOND).job_steps;
        let read = super::stall(&record, &steps);
        assert_eq!(read[0].own, OwnRead::NotRead);
        assert_eq!(read[0].own_swapped, OwnRead::NotRead);
        assert_eq!(read[0].outside_some_us(), None);
        let table = render_stall(&record, &read);
        assert!(table.contains("not read"), "{table}");
    }

    // inside a step, each process's own writes are named by its pid, a build's apart from its
    // owner's under the same name, and what the owner wrote after the step's last sample isn't
    // the step's.
    #[test]
    fn a_step_s_writers_are_named_by_pid_within_a_name() {
        let with_io = |process: Process, written: u64| Process {
            comm: Comm::new(b"shikumi"),
            io: Some(ProcessIo {
                write_bytes: written,
                write_call_bytes: Some(written),
                ..ProcessIo::default()
            }),
            ..process
        };
        let build = placed(Placement::JobStep, 40, COMMAND, 0);
        let owner = placed(Placement::JobStep, 41, 1, 0);
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![with_io(build, 100)],
                ..job_sample(0, 0)
            }),
            counted(10, Edge::Start, "round 0 build", made(DIR)),
            Line::Sample(Sample {
                processes: vec![with_io(build, 700), with_io(owner, 50)],
                ..job_sample(500, 1)
            }),
            counted(950, Edge::End, "round 0 build", final_read(DIR, 0)),
            Line::Sample(Sample {
                processes: vec![with_io(owner, 250)],
                ..job_sample(1_000, 2)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(owner, 900)],
                ..job_sample(2_000, 3)
            }),
            end_at(2_000),
        ];
        let record = Record::from_lines(lines).unwrap();
        let steps = breakdown(&record, SECOND).job_steps;
        let writers: Vec<(u32, u64)> = super::stall(&record, &steps)[0]
            .writers
            .iter()
            .map(|writer| (writer.pid, writer.bytes.write_bytes))
            .collect();
        assert_eq!(writers, [(40, 600), (41, 250)]);
    }
}
