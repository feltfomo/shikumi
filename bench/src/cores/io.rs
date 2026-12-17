//! a record's storage I/O. that's what each process read from storage and dirtied between two of
//! the record's samples, and over the whole run summed by where it ran and by its name, beside the
//! machine's stall on I/O over the same run.

use std::collections::HashMap;
use std::fmt::Write as _;

use super::*;
use crate::record::Stall;

/// one name's processes in one placement, and what they did together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub placement: Placement,
    pub comm: String,
    pub processes: usize,
    pub bytes: ProcessIo,
}

/// a record's storage I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Io {
    pub wall_ns: u64,
    /// the machine's stall on I/O between the first sample and the last. none where either
    /// sample has no pressure.
    pub pressure: Option<Stall>,
    /// each placement's processes together, at the placement's index.
    pub by_placement: Vec<ProcessIo>,
    /// every name with any I/O, most written first.
    pub by_name: Vec<Named>,
    /// processes listed with no I/O, as another user's are.
    pub unread: usize,
}

/// what one process did, from its first counted listing to its last.
#[derive(Clone)]
struct Followed {
    from: ProcessIo,
    to: ProcessIo,
    placement: Placement,
    comm: Comm,
    ppid: u32,
    /// when it was last listed, on the record's clock.
    last_at: u64,
    /// when the sample that first found it gone was taken.
    gone_at: Option<u64>,
}

/// one process's own storage I/O between two samples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub key: ProcessKey,
    pub comm: Comm,
    pub placement: Placement,
    pub bytes: ProcessIo,
}

/// what each process did itself from sample `first` of `samples` to sample `last`, by their
/// places there, and how many processes listed there gave no I/O. a process that did nothing is
/// left out.
///
/// a process listed at or before `first` was already running, so only what it did after its
/// last listing there counts. one first listed after `first` started inside, so all of it
/// counts. one gone by `first` isn't in it.
///
/// what a child did that no sample listed stays in the row of the parent that reaped it, the
/// only place it shows. that's all of a child that ran between two samples, and what a listed
/// child did after its last listing. so the rows' sum is exact, and the split between a child and
/// its reaper isn't.
pub fn own_io(samples: &[Sample], first: usize, last: usize) -> (Vec<Own>, usize) {
    own_io_each(samples, &[(first, last)])
        .pop()
        .expect("one stretch gives one reading")
}

/// [`own_io`] for each of `stretches`, `(first, last)`, in their order. every sample at or before
/// a stretch's first is read the same way whichever stretch it is. so the stretches, taken in
/// order of their first, share one walk to there, and each walks only its own samples past it.
pub fn own_io_each(samples: &[Sample], stretches: &[(usize, usize)]) -> Vec<(Vec<Own>, usize)> {
    let mut order: Vec<usize> = (0..stretches.len()).collect();
    order.sort_by_key(|&at| stretches[at].0);
    let mut before = Walk::default();
    let mut walked = 0;
    let mut read: Vec<Option<(Vec<Own>, usize)>> = vec![None; stretches.len()];
    for at in order {
        let (first, last) = stretches[at];
        while walked <= first && walked < samples.len() {
            before.read(&samples[walked], true);
            walked += 1;
        }
        let mut walk = before.clone();
        for sample in samples.iter().take(last + 1).skip(first + 1) {
            walk.read(sample, false);
        }
        read[at] = Some(walk.owns());
    }
    read.into_iter()
        .map(|read| read.expect("every stretch is read once"))
        .collect()
}

/// the processes a walk over a record's samples has followed, and those listed with no I/O.
#[derive(Clone, Default)]
struct Walk {
    followed: HashMap<ProcessKey, Followed>,
    unread: std::collections::HashSet<ProcessKey>,
}

impl Walk {
    /// reads `sample`, one at or before the stretch's first where `started_before` says so.
    fn read(&mut self, sample: &Sample, started_before: bool) {
        let Self { followed, unread } = self;
        for key in &sample.gone {
            if started_before {
                followed.remove(key);
                unread.remove(key);
            } else if let Some(known) = followed.get_mut(key) {
                known.gone_at.get_or_insert(sample.at_ns);
            }
        }
        for process in &sample.processes {
            let Some(io) = process.io else {
                unread.insert(process.key());
                continue;
            };
            unread.remove(&process.key());
            followed
                .entry(process.key())
                .and_modify(|known| {
                    if started_before {
                        known.from = io;
                    }
                    known.to = io;
                    known.placement = process.cgroup;
                    known.comm = process.comm;
                    known.ppid = process.ppid;
                    known.last_at = sample.at_ns;
                })
                .or_insert(Followed {
                    from: if started_before {
                        io
                    } else {
                        ProcessIo::default()
                    },
                    to: io,
                    placement: process.cgroup,
                    comm: process.comm,
                    ppid: process.ppid,
                    last_at: sample.at_ns,
                    gone_at: None,
                });
        }
    }

    /// what each process followed did itself, with every process that did nothing left out, and
    /// how many were listed with no I/O.
    fn owns(self) -> (Vec<Own>, usize) {
        let Self { followed, unread } = self;
        owns_of(followed, unread.len())
    }
}

/// [`Walk::owns`], over what the walk followed.
fn owns_of(followed: HashMap<ProcessKey, Followed>, unread: usize) -> (Vec<Own>, usize) {
    // each pid's processes by when they started, so a child's parent, the latest process with
    // its ppid that started no later than it, is a search rather than a scan.
    let mut by_pid: HashMap<u32, Vec<(u64, ProcessKey)>> = HashMap::new();
    for key in followed.keys() {
        by_pid
            .entry(key.pid)
            .or_default()
            .push((key.start_ticks, *key));
    }
    for started in by_pid.values_mut() {
        started.sort_unstable_by_key(|(ticks, _)| *ticks);
    }
    // what each parent took in from the children it reaped while the record watched, by its key.
    // a process's /proc/<pid>/io counts the whole of every child it reaped too. Linux v7.3's
    // kernel/exit.c `wait_task_zombie` adds the child's counters to its parent's. so each child
    // followed to its end is taken off its parent once the parent was listed after it went.
    let mut reaped: HashMap<ProcessKey, ProcessIo> = HashMap::new();
    for (key, child) in &followed {
        let Some(gone_at) = child.gone_at else {
            continue;
        };
        let parent = by_pid.get(&child.ppid).and_then(|started| {
            let after = started.partition_point(|(ticks, _)| *ticks <= key.start_ticks);
            after.checked_sub(1).map(|at| started[at].1)
        });
        if let Some(parent) = parent
            && followed[&parent].last_at >= gone_at
        {
            reaped.entry(parent).or_default().add(child.to);
        }
    }
    let owns = followed
        .iter()
        .filter_map(|(key, process)| {
            let children = reaped.get(key).copied().unwrap_or_default();
            let bytes = process.to.since(process.from).since(children);
            (!bytes.is_nothing()).then_some(Own {
                key: *key,
                comm: process.comm,
                placement: process.placement,
                bytes,
            })
        })
        .collect();
    (owns, unread)
}

/// `record`'s storage I/O over the whole run, from its first sample to its last.
pub fn io(record: &Record) -> Io {
    let (owns, unread) = own_io(&record.samples, 0, record.samples.len().saturating_sub(1));
    let mut by_placement = vec![ProcessIo::default(); Placement::ALL.len()];
    let mut named: HashMap<(Placement, Comm), (usize, ProcessIo)> = HashMap::new();
    for own in owns {
        by_placement[own.placement.index()].add(own.bytes);
        let entry = named.entry((own.placement, own.comm)).or_default();
        entry.0 += 1;
        entry.1.add(own.bytes);
    }
    let mut by_name: Vec<Named> = named
        .into_iter()
        .map(|((placement, comm), (processes, bytes))| Named {
            placement,
            comm: comm.as_str().to_owned(),
            processes,
            bytes,
        })
        .collect();
    by_name.sort_by(|a, b| {
        b.bytes
            .write_bytes
            .cmp(&a.bytes.write_bytes)
            .then(b.bytes.read_bytes.cmp(&a.bytes.read_bytes))
            .then_with(|| a.comm.cmp(&b.comm))
            .then(a.placement.cmp(&b.placement))
    });
    let pressure = record
        .samples
        .first()
        .and_then(|sample| sample.io_pressure)
        .zip(record.samples.last().and_then(|sample| sample.io_pressure))
        .map(|(first, last)| last.since(first));
    Io {
        wall_ns: record.end.at_ns.saturating_sub(record.header.started_at_ns),
        pressure,
        by_placement,
        by_name,
        unread,
    }
}

/// how many names a reading lists before it sums the rest.
const NAMES_SHOWN: usize = 25;

use crate::mib;

/// one row of the reading's tables: written, read and cancelled block MiB, the MiB through
/// write and read calls, then what's beside them.
fn row(out: &mut String, bytes: ProcessIo, beside: &str) {
    let calls = |bytes: Option<u64>| {
        bytes.map_or_else(|| "not read".to_owned(), |b| format!("{:.1}", mib(b)))
    };
    writeln!(
        out,
        "{:>12.1} {:>12.1} {:>12.1} {:>12} {:>12}  {beside}",
        mib(bytes.write_bytes),
        mib(bytes.read_bytes),
        mib(bytes.cancelled_write_bytes),
        calls(bytes.write_call_bytes),
        calls(bytes.read_call_bytes),
    )
    .expect("writing to a String can't fail");
}

/// `io` as text: the stall, each placement, then the names that wrote or read most.
pub fn render_io(io: &Io) -> String {
    let mut out = String::from("\nstorage I/O by process, from each one's /proc/<pid>/io:\n");
    match io.pressure {
        Some(pressure) => writeln!(
            out,
            "the machine's I/O stall over the run's {:.1} s: some {:.1} s, full {:.1} s",
            io.wall_ns as f64 / 1e9,
            pressure.some_us as f64 / 1e6,
            pressure.full_us as f64 / 1e6
        ),
        None => writeln!(out, "no I/O pressure in the record"),
    }
    .expect("writing to a String can't fail");
    writeln!(
        out,
        "block MiB each dirtied for writeback and read from storage, and the MiB each passed through write \
         and read calls, to files, pipes, sockets and the terminal alike, an upper bound beside \
         the block bytes that says nothing of where they went:"
    )
    .expect("writing to a String can't fail");
    let heading = format!(
        "{:>12} {:>12} {:>12} {:>12} {:>12}",
        "written MiB", "read MiB", "cancelled", "write calls", "read calls"
    );
    writeln!(out, "{heading}  where").expect("writing to a String can't fail");
    for placement in Placement::ALL {
        row(
            &mut out,
            io.by_placement[placement.index()],
            placement.as_str(),
        );
    }
    writeln!(out, "{heading}  processes, name, where").expect("writing to a String can't fail");
    let mut rest = (0, ProcessIo::default());
    for (at, named) in io.by_name.iter().enumerate() {
        if at >= NAMES_SHOWN {
            rest.0 += named.processes;
            rest.1.add(named.bytes);
            continue;
        }
        row(
            &mut out,
            named.bytes,
            &format!("{}, {}, {}", named.processes, named.comm, named.placement),
        );
    }
    if rest.0 > 0 {
        row(&mut out, rest.1, &format!("{}, the other names", rest.0));
    }
    if io.unread > 0 {
        writeln!(
            out,
            "{} processes gave no /proc/<pid>/io, as another user's don't",
            io.unread
        )
        .expect("writing to a String can't fail");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    fn with_io(process: Process, read: u64, written: u64) -> Process {
        Process {
            io: Some(ProcessIo {
                read_bytes: read,
                write_bytes: written,
                cancelled_write_bytes: 0,
                read_call_bytes: Some(read),
                write_call_bytes: Some(written),
            }),
            ..process
        }
    }

    // a process running as the record starts counts only what it does after the first sample.
    // one that starts inside the run counts all it did. each is summed by its placement and its
    // name, and the stall is the pressure's growth from the first sample to the last.
    #[test]
    fn a_process_counts_from_the_first_sample_or_from_its_start() {
        let named = |process: Process, comm: &[u8]| Process {
            comm: Comm::new(comm),
            ..process
        };
        let early = named(placed(Placement::Elsewhere, 7, 1, 0), b"desktop");
        let rustc = named(placed(Placement::Job, 40, COMMAND, 0), b"rustc");
        let pressure = |some_us, full_us| Some(Stall { some_us, full_us });
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![with_io(early, 100, 1000)],
                io_pressure: pressure(10, 4),
                ..job_sample(0, 0)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(early, 150, 1600), with_io(rustc, 0, 300)],
                io_pressure: pressure(25, 9),
                ..job_sample(100, 1)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(rustc, 5, 900)],
                io_pressure: pressure(40, 12),
                ..job_sample(200, 2)
            }),
            end_at(300),
        ];
        let io = io(&Record::from_lines(lines).unwrap());
        assert_eq!(
            io.pressure,
            Some(Stall {
                some_us: 30,
                full_us: 8
            })
        );
        assert_eq!(
            io.by_placement[Placement::Elsewhere.index()],
            ProcessIo {
                read_bytes: 50,
                write_bytes: 600,
                cancelled_write_bytes: 0,
                read_call_bytes: Some(50),
                write_call_bytes: Some(600),
            }
        );
        assert_eq!(
            io.by_name[0],
            Named {
                placement: Placement::Job,
                comm: "rustc".to_owned(),
                processes: 1,
                bytes: ProcessIo {
                    read_bytes: 5,
                    write_bytes: 900,
                    cancelled_write_bytes: 0,
                    read_call_bytes: Some(5),
                    write_call_bytes: Some(900),
                },
            }
        );
        assert_eq!(io.by_name[1].comm, "desktop");
    }

    // a parent's counter takes in a child's whole I/O as it reaps it, so a child the record
    // followed to its end comes off its parent's row, and what's left is the parent's own.
    #[test]
    fn a_reaped_child_s_io_comes_off_its_parent() {
        let named = |process: Process, comm: &[u8]| Process {
            comm: Comm::new(comm),
            ..process
        };
        let cargo = named(placed(Placement::Job, 40, COMMAND, 0), b"cargo");
        let rustc = named(placed(Placement::Job, 41, 40, 0), b"rustc");
        let gone = rustc.key();
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(job_sample(0, 0)),
            Line::Sample(Sample {
                processes: vec![with_io(cargo, 0, 10), with_io(rustc, 0, 500)],
                ..job_sample(100, 1)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(cargo, 0, 530)],
                gone: vec![gone],
                ..job_sample(200, 2)
            }),
            end_at(300),
        ];
        let io = io(&Record::from_lines(lines).unwrap());
        let written = |comm: &str| {
            io.by_name
                .iter()
                .find(|named| named.comm == comm)
                .map(|named| named.bytes.write_bytes)
        };
        assert_eq!(written("rustc"), Some(500));
        assert_eq!(written("cargo"), Some(30));
        assert_eq!(io.by_placement[Placement::Job.index()].write_bytes, 530);
    }

    // stretches read together, out of order and overlapping, each a child's going and a process
    // started inside among them, give each what reading it alone gives, in their own order.
    #[test]
    fn stretches_read_together_each_read_as_alone() {
        let cargo = placed(Placement::Job, 40, COMMAND, 0);
        let rustc = placed(Placement::Job, 41, 40, 0);
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![with_io(cargo, 0, 5)],
                ..job_sample(0, 0)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(cargo, 0, 10), with_io(rustc, 0, 500)],
                ..job_sample(100, 1)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(cargo, 0, 530)],
                gone: vec![rustc.key()],
                ..job_sample(200, 2)
            }),
            Line::Sample(Sample {
                processes: vec![with_io(cargo, 7, 600)],
                ..job_sample(300, 3)
            }),
            end_at(400),
        ];
        let samples = Record::from_lines(lines).unwrap().samples;
        let sorted = |(mut owns, unread): (Vec<Own>, usize)| {
            owns.sort_by_key(|own| (own.key.pid, own.key.start_ticks));
            (owns, unread)
        };
        let stretches = [(1, 3), (0, 2), (2, 3), (0, 1), (1, 2)];
        let together: Vec<_> = own_io_each(&samples, &stretches)
            .into_iter()
            .map(sorted)
            .collect();
        let alone: Vec<_> = stretches
            .iter()
            .map(|&(first, last)| sorted(own_io(&samples, first, last)))
            .collect();
        assert_eq!(together, alone);
        assert!(
            together.iter().any(|(owns, _)| !owns.is_empty()),
            "the stretches read nothing, so they can't differ"
        );
    }

    // the first sample is the first by its place in the record: a second sample at the same
    // moment doesn't count its processes from where they were, so what one started with in it
    // counts whole.
    #[test]
    fn only_the_first_sample_by_place_counts_from_where_its_processes_were() {
        let rustc = placed(Placement::Job, 40, COMMAND, 0);
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(job_sample(0, 0)),
            Line::Sample(Sample {
                processes: vec![with_io(rustc, 0, 300)],
                ..job_sample(0, 0)
            }),
            end_at(100),
        ];
        let io = io(&Record::from_lines(lines).unwrap());
        assert_eq!(io.by_placement[Placement::Job.index()].write_bytes, 300);
    }

    // a process the sampler couldn't read the I/O of is counted as unread, never as one that
    // did none, and a reading says so.
    #[test]
    fn a_process_without_its_io_is_said_as_unread() {
        let lines = vec![
            Line::Header(with_job(header())),
            Line::Sample(Sample {
                processes: vec![placed(Placement::Elsewhere, 9, 1, 0)],
                ..job_sample(0, 0)
            }),
            end_at(100),
        ];
        let io = io(&Record::from_lines(lines).unwrap());
        assert_eq!(io.unread, 1);
        assert!(render_io(&io).contains("1 processes gave no /proc/<pid>/io"));
    }
}
