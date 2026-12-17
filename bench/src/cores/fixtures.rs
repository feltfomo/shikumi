//! planted records and their parts, which the module's tests share.

use std::num::NonZeroU64;

use shikumi_contract::Text;

use super::*;
use crate::record::CpuTime;

pub(super) use crate::MS;
pub(super) const RATE: NonZeroU64 = NonZeroU64::new(100).unwrap();
pub(super) const ME: u32 = 1000;
pub(super) const COMMAND: u32 = 100;
pub(super) const SECOND: NonZeroU64 = NonZeroU64::new(1_000 * MS).unwrap();

pub(super) fn header() -> Header {
    Header {
        schema_version: CoresVersion,
        command: vec!["nix".into(), "flake".into(), "check".into()],
        child_pid: COMMAND,
        recorder_pid: 99,
        uid: ME,
        cpus: 2,
        ticks_per_second: RATE,
        started_at_ns: 0,
        run_time: RunTimeSource::Unavailable {
            why: Text::new("/proc/schedstat can't be read: planted").unwrap(),
        },
        job_cgroup: JobCgroupSource::Unavailable {
            why: Text::new("planted without one").unwrap(),
        },
        daemon: DaemonSource::Unavailable {
            why: Text::new("planted without one").unwrap(),
        },
        delay_accounting: Some(false),
    }
}

/// nanoseconds in one of the planted records' ticks.
pub(super) const TICK_NS: u64 = 10 * MS;

pub(super) fn process(pid: u32, ppid: u32, uid: u32, ticks: u64) -> Process {
    Process {
        pid,
        start_ticks: u64::from(pid) * 7,
        ppid,
        uid,
        comm: Comm::new(b"planted"),
        user_ticks: ticks,
        system_ticks: 0,
        reaped_ticks: Some(0),
        cgroup: Placement::Elsewhere,
        io: None,
    }
}

/// a planted run, sampled every 100 ms from 0. each process is listed with its cumulative ticks
/// at its first sample and at each sample where they changed. the machine's CPUs are given what
/// each stretch planted beyond the processes' own growth. with run time, each CPU's schedstat
/// run time counts every planted tick, while its tick-sampled busy misses what `missed` plants
/// in each stretch.
pub(super) struct Plan {
    pub(super) samples: usize,
    pub(super) processes: Vec<(Process, usize, Option<usize>, Vec<u64>)>,
    pub(super) unsampled: Vec<u64>,
    pub(super) missed: Vec<u64>,
    pub(super) run_time: bool,
    pub(super) lines: Vec<Line>,
}

impl Plan {
    pub(super) fn new(samples: usize) -> Self {
        Self {
            samples,
            processes: Vec::new(),
            unsampled: vec![0; samples],
            missed: vec![0; samples],
            run_time: false,
            lines: Vec::new(),
        }
    }

    pub(super) fn with_run_time(mut self) -> Self {
        self.run_time = true;
        self
    }

    /// a process first seen at sample `from`, with `before` ticks already spent then. the plan
    /// counts those as unsampled machine CPU in the stretch before. the process grows by `each`
    /// ticks in every later stretch it's live, and is gone at sample `gone`.
    pub(super) fn process(
        &mut self,
        process: Process,
        from: usize,
        gone: Option<usize>,
        before: u64,
        each: impl Fn(usize) -> u64,
    ) {
        let mut ticks = vec![0; self.samples];
        let mut total = before;
        if before > 0 {
            self.unsampled[from.max(1)] += before;
        }
        for (at, slot) in ticks.iter_mut().enumerate().skip(from) {
            if gone.is_some_and(|gone| at >= gone) {
                break;
            }
            if at > from {
                total += each(at);
            }
            *slot = total;
        }
        self.processes.push((process, from, gone, ticks));
    }

    pub(super) fn line(&mut self, line: Line) {
        self.lines.push(line);
    }

    pub(super) fn record(self) -> Record {
        let mut cpu = [0u64, 0u64];
        let mut missed = 0;
        let mut header = header();
        if self.run_time {
            header.run_time = RunTimeSource::Schedstat {
                version: SCHEDSTAT_VERSION,
            };
        }
        let mut lines = vec![Line::Header(header)];
        let mut last: Vec<u64> = vec![0; self.processes.len()];
        for at in 0..self.samples {
            let mut processes = Vec::new();
            let mut gone = Vec::new();
            for (index, (process, from, until, ticks)) in self.processes.iter().enumerate() {
                if until.is_some_and(|until| at == until) {
                    gone.push(process.key());
                }
                let live = at >= *from && until.is_none_or(|until| at < until);
                if !live {
                    continue;
                }
                if at > *from {
                    cpu[0] += ticks[at] - last[index];
                }
                if at == *from || ticks[at] != last[index] {
                    processes.push(Process {
                        user_ticks: ticks[at],
                        ..*process
                    });
                }
                last[index] = ticks[at];
            }
            cpu[1] += self.unsampled[at];
            missed += self.missed[at];
            let run = |ticks: u64| self.run_time.then_some(ticks * TICK_NS);
            lines.push(Line::Sample(Sample {
                at_ns: at as u64 * 100 * MS,
                cpus: vec![
                    CpuBusy {
                        cpu: 0,
                        busy_ticks: cpu[0] - missed,
                        run_ns: run(cpu[0]),
                        interrupt_ticks: None,
                    },
                    CpuBusy {
                        cpu: 1,
                        busy_ticks: cpu[1],
                        run_ns: run(cpu[1]),
                        interrupt_ticks: None,
                    },
                ],
                processes,
                gone,
                ..Sample::default()
            }));
        }
        lines.extend(self.lines);
        lines.push(Line::End(End {
            at_ns: self.samples as u64 * 100 * MS,
            exit: Exit {
                code: Some(0),
                signal: None,
            },
            recorder_cpu: CpuTime {
                user_ns: 5 * MS,
                system_ns: 5 * MS,
            },
        }));
        Record::from_lines(lines).unwrap()
    }
}

pub(super) fn start(at_ms: u64, id: u64, name: &str) -> Line {
    Line::BuildStart(BuildStart {
        at_ns: at_ms * MS,
        id,
        derivation: Text::new(format!("/nix/store/{name}.drv")).unwrap(),
    })
}

pub(super) fn stop(at_ms: u64, id: u64) -> Line {
    Line::BuildStop(BuildStop {
        at_ns: at_ms * MS,
        id,
    })
}

pub(super) fn mark(at_ms: u64, edge: Edge, name: &str) -> Line {
    Line::Step(StepLine {
        at_ns: at_ms * MS,
        mark: StepMark {
            edge,
            name: Text::new(name).unwrap(),
            cgroup: None,
            writeback: None,
        },
    })
}

/// a flush step's start mark, carrying what it had to write.
pub(super) fn flushed(at_ms: u64, name: &str, writeback: Writeback) -> Line {
    Line::Step(StepLine {
        at_ns: at_ms * MS,
        mark: StepMark {
            edge: Edge::Start,
            name: Text::new(name).unwrap(),
            cgroup: None,
            writeback: Some(writeback),
        },
    })
}

/// what the breakdown's machine-level lines add up to, having checked that each exact
/// total's rows add up to it.
pub(super) fn total(breakdown: &Breakdown) -> i128 {
    let command = i128::from(
        breakdown.steps[0].usage.ns
            + breakdown.recorder.ns
            + breakdown.cgroup_other.ns
            + breakdown
                .cgroup_steps
                .iter()
                .map(|step| step.usage.ns)
                .sum::<u64>(),
    );
    let builds = i128::from(
        breakdown.steps[1..]
            .iter()
            .map(|step| step.usage.ns)
            .sum::<u64>()
            + breakdown.unattributed.ns,
    );
    let job = match &breakdown.job {
        Exact::Read(total) => {
            assert_eq!(i128::from(total.ns), command + total.remainder);
            i128::from(total.ns)
        }
        Exact::NotRecorded(_) => command,
    };
    let daemon = match &breakdown.daemon {
        Exact::Read(total) => {
            let placed = total
                .during_steps
                .iter()
                .map(|during| during.ns)
                .sum::<i128>()
                + total.outside_steps;
            assert_eq!(i128::from(total.job_ns), builds + placed + total.remainder);
            i128::from(total.job_ns + total.other_ns)
        }
        Exact::NotRecorded(_) => builds,
    };
    job + daemon
        + i128::from(breakdown.moved_out.ns + breakdown.other.ns)
        + i128::from(breakdown.interrupts.unwrap_or(0))
        + breakdown.remainder
}

pub(super) fn end_at(at_ms: u64) -> Line {
    Line::End(End {
        at_ns: at_ms * MS,
        exit: Exit {
            code: Some(0),
            signal: None,
        },
        recorder_cpu: CpuTime::default(),
    })
}

/// one CPU busy for `ticks` since boot, and an idle second one.
pub(super) fn busy(ticks: u64) -> Vec<CpuBusy> {
    vec![
        CpuBusy {
            cpu: 0,
            busy_ticks: ticks,
            run_ns: None,
            interrupt_ticks: None,
        },
        CpuBusy {
            cpu: 1,
            busy_ticks: 0,
            run_ns: None,
            interrupt_ticks: None,
        },
    ]
}

pub(super) fn with_daemon(mut header: Header) -> Header {
    header.daemon = DaemonSource::Units {
        slice: Text::new(DAEMON_SLICE).unwrap(),
    };
    header
}

pub(super) fn unit(name: &str, usage_usec: u64) -> UnitUsage {
    UnitUsage {
        unit: Text::new(name).unwrap(),
        usage_usec,
    }
}

pub(super) const JOB: &str = "/app.slice/job.scope";
pub(super) const TICK_USEC: u64 = TICK_NS / 1000;

pub(super) fn with_job(mut header: Header) -> Header {
    header.job_cgroup = JobCgroupSource::CpuStat {
        path: Text::new(JOB).unwrap(),
    };
    header
}

pub(super) fn placed(cgroup: Placement, pid: u32, ppid: u32, ticks: u64) -> Process {
    Process {
        cgroup,
        ..process(pid, ppid, ME, ticks)
    }
}

pub(super) fn counted(at_ms: u64, edge: Edge, name: &str, cgroup: StepCgroup) -> Line {
    Line::Step(StepLine {
        at_ns: at_ms * MS,
        mark: StepMark {
            edge,
            name: Text::new(name).unwrap(),
            cgroup: Some(cgroup),
            writeback: None,
        },
    })
}

pub(super) fn made(dir: &str) -> StepCgroup {
    StepCgroup::Made {
        dir: Text::new(dir).unwrap(),
    }
}

pub(super) fn final_read(dir: &str, ticks: u64) -> StepCgroup {
    StepCgroup::Read {
        dir: Text::new(dir).unwrap(),
        usage_usec: ticks * TICK_USEC,
    }
}

pub(super) fn read_at(dir: &str, ticks: u64) -> StepUsage {
    StepUsage {
        dir: Text::new(dir).unwrap(),
        usage_usec: ticks * TICK_USEC,
        io_pressure: None,
        memory: None,
    }
}

/// a sample of a record with a job cgroup: the machine and the job's cgroup at `ticks`.
pub(super) fn job_sample(at_ms: u64, ticks: u64) -> Sample {
    Sample {
        at_ns: at_ms * MS,
        cpus: busy(ticks),
        cgroup_usec: Some(ticks * TICK_USEC),
        ..Sample::default()
    }
}

/// what the buckets hold for row `row`.
pub(super) fn bucketed(breakdown: &Breakdown, row: usize) -> u64 {
    breakdown
        .buckets
        .iter()
        .flat_map(|bucket| &bucket.steps)
        .filter(|(at, _)| *at == row)
        .map(|(_, ns)| ns)
        .sum()
}
