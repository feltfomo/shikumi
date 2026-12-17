//! the late-step readers. this file reads each build's trace and finds each late step's worker by
//! the trace crate's own rule, [`shikumi_trace::late`]. it hands what's known of the worker to the
//! breakdowns its submodules make. docs/architecture/bench.md, under "A build's timeline" and
//! "Breaking a late step down", says how each reads a step.

mod admission;
mod breakdown;
mod capture;
mod cpu;
#[cfg(test)]
mod fixtures;
mod hold;
mod holders;
mod oncpu;
mod owner;
mod parks;
mod render;
mod script;
mod starts;
mod system;
mod thread;
mod timeline;
mod wakes;
mod waking;
mod window;

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{HeldStretch, Late, Line};

pub use self::admission::{
    Admission, AdmissionWait, Behind, Granted, Holder, LineAt, Parts, Place, ShorterGrant,
    Turnover, admission, behind, set_up_again,
};
pub use self::breakdown::{Broken, Observed, Part, Stretch, Unobserved, break_down};
pub use self::capture::{Capture, CaptureFiles, Timing};
pub use self::cpu::{Cpu, Split, Unsplit};
pub use self::hold::{Hold, holds, holds_in, render_holds};
pub use self::oncpu::{Ran, render_on_cpu};
pub use self::owner::{DaemonSamples, OwnerWait, daemon_samples, owner_waits, render_owner};
pub use self::parks::Parks;
pub use self::render::{breakdown, render};
pub use self::script::{Switch, scan};
pub use self::starts::{Asks, Starts};
pub use self::thread::Thread;
pub use self::timeline::{Named, Timeline, render as render_timeline};
pub use self::wakes::Wakes;
pub use self::window::{Bounds, Spent, Window, read_windows, render_windows};
use crate::record::Record;

/// one build's late steps broken down, with the record it belongs to.
#[derive(Debug, Clone)]
pub struct Build {
    pub row: String,
    pub candidate: String,
    pub round: u32,
    pub steps: Vec<Broken>,
    /// its critical path's waits for admission, and the build slots over each.
    pub admission: Admission,
    /// its steps by stage, and each late stretch placed on the waits its trace recorded.
    pub timeline: Timeline,
    /// what each late step's worker ran over it, from a cpu-clock capture, or why it couldn't be
    /// read for this build. none when the job gave no capture.
    pub on_cpu: Option<Result<Vec<Ran>, String>>,
    /// each poll that held its worker past the late bound, broken down over that worker as a late
    /// step is.
    pub held: Vec<Broken<HeldStretch>>,
    /// what each held worker ran over its hold, as `on_cpu` says it of a late step.
    pub held_on_cpu: Option<Result<Vec<Ran>, String>>,
    /// how its run started its units, and its late asks split by their units' starts.
    pub starts: Starts,
}

impl Build {
    /// the build as the timeline report names it.
    pub fn named(&self) -> Named<'_> {
        Named {
            row: &self.row,
            candidate: &self.candidate,
            round: self.round,
            timeline: &self.timeline,
        }
    }
}

/// one build's trace as the breakdown reads it.
#[derive(Debug)]
struct Traced {
    row: String,
    candidate: String,
    round: u32,
    lines: Vec<Line>,
    start_ns: u64,
    end_ns: u64,
    late: Vec<Late>,
    /// each poll that held its worker past the late bound and names that worker.
    held: Vec<HeldStretch>,
    timeline: Timeline,
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, with its late steps
/// broken down. each is read over its trace and, when `files` names one, the capture. what each
/// step's worker ran over it comes from the cpu-clock capture `cpu`, when there's one. the
/// captures' kernel frames are named from `kallsyms`.
///
/// the traces are read first, since their late steps say which windows of the captures the
/// breakdown needs. every trace, every file and every build is read on the pool, and the builds
/// come back in `records`' order.
pub fn read_job(
    records: &[Record],
    traces: &Path,
    files: Option<&CaptureFiles>,
    cpu: Option<&Path>,
    kallsyms: &Path,
) -> Result<(Vec<Build>, Option<Capture>), String> {
    let traced: Vec<Traced> = records
        .par_iter()
        .map(|record| trace_of(record, traces))
        .collect::<Result<Vec<_>, String>>()?
        .into_iter()
        .flatten()
        .collect();
    let capture = files
        .map(|files| system::observe(&traced, files, kallsyms))
        .transpose()?;
    let sampled = cpu.map(|file| oncpu::sampled(file, &traced, kallsyms));
    // Cargo's wall in each row and round, which a Shikumi build's gap is taken against.
    let cargo: BTreeMap<(String, u32), u64> = records
        .iter()
        .filter(|record| record.candidate().mechanism == crate::record::Mechanism::Cargo)
        .map(|record| {
            (
                (record.scenario().name().to_owned(), record.iteration()),
                record.wall_time_ns(),
            )
        })
        .collect();
    let builds = traced
        .into_par_iter()
        .map(|mut build| {
            let steps = broken_by_worker(&build, &build.late, capture.as_ref());
            let held = broken_by_worker(&build, &build.held, capture.as_ref());
            build.timeline.cargo_ns = cargo.get(&(build.row.clone(), build.round)).copied();
            let (on_cpu, held_on_cpu) = (
                ran_of(&build, &build.late, sampled.as_ref()),
                ran_of(&build, &build.held, sampled.as_ref()),
            );
            Build {
                on_cpu,
                held,
                held_on_cpu,
                steps,
                starts: starts::of(&build.lines, &build.late),
                admission: admission(&build.lines),
                timeline: build.timeline,
                row: build.row,
                candidate: build.candidate,
                round: build.round,
            }
        })
        .collect();
    Ok((builds, capture))
}

/// the starts line `bar late` gives a kept job's build, for one trace read on its own.
pub fn starts_line(lines: &[Line]) -> String {
    let spans = crate::steps::spans(lines);
    let wakes = crate::steps::wakes(lines);
    starts::render(&starts::of(
        lines,
        &shikumi_trace::past_bound(&spans, &wakes),
    ))
}

/// `record`'s kept trace and its late steps, or none for Cargo's record or one whose trace the job
/// didn't keep.
fn trace_of(record: &Record, traces: &Path) -> Result<Option<Traced>, String> {
    let Some(crate::traces::Kept {
        candidate,
        started_ns: start_ns,
        lines,
        ..
    }) = crate::traces::kept(record, traces)?
    else {
        return Ok(None);
    };
    let spans = crate::steps::spans(&lines);
    let wakes = crate::steps::wakes(&lines);
    let end_ns = spans.iter().map(|span| span.end_ns()).max().unwrap_or(0);
    Ok(Some(Traced {
        row: record.scenario().name().to_owned(),
        candidate,
        round: record.iteration(),
        late: shikumi_trace::past_bound(&spans, &wakes),
        held: shikumi_trace::held_stretches(
            &spans,
            &wakes,
            &lines
                .iter()
                .filter_map(Line::wait)
                .cloned()
                .collect::<Vec<_>>(),
        ),
        timeline: Timeline::given(&lines, &spans, record.slots(), Some(record.wall_time_ns())),
        lines,
        start_ns,
        end_ns,
    }))
}

/// what each of `stretches`' workers ran over it, from the cpu-clock capture when the job gave
/// one.
fn ran_of<S: Stretch>(
    build: &Traced,
    stretches: &[S],
    sampled: Option<&Result<oncpu::Sampled, String>>,
) -> Option<Result<Vec<Ran>, String>> {
    sampled.map(|sampled| match sampled {
        Ok(sampled) => oncpu::ran(build, stretches, sampled),
        Err(why) => Err(why.clone()),
    })
}

/// each of `build`'s `stretches` broken down over what's known of the worker it's on, in the
/// order they came: a worker's parks and switches say nothing of another's stretch.
fn broken_by_worker<S: Stretch>(
    build: &Traced,
    stretches: &[S],
    capture: Option<&Capture>,
) -> Vec<Broken<S>> {
    let mut workers: BTreeMap<Option<u32>, Vec<usize>> = BTreeMap::new();
    for (index, step) in stretches.iter().enumerate() {
        workers.entry(step.worker()).or_default().push(index);
    }
    let mut broken: Vec<Option<Broken<S>>> = vec![None; stretches.len()];
    let parks = waking::workers_parks(&build.lines, build.end_ns);
    for (worker, indices) in workers {
        let observed = observed_of(build, capture, worker);
        let steps: Vec<S> = indices.iter().map(|&i| stretches[i].clone()).collect();
        let switches = capture.and_then(|capture| capture.switches.as_ref().ok());
        for (index, mut step) in indices.into_iter().zip(break_down(&steps, &observed)) {
            if let (Some(switches), Some(waiter)) = (switches, worker) {
                step.holders =
                    holders::holders(build.start_ns, step.late.ends(), waiter.into(), switches);
            }
            if let Some(worker) = worker {
                step.park_wait = waking::park_wait(&parks, step.late.ends().0, worker);
            }
            broken[index] = Some(step);
        }
    }
    broken.into_iter().flatten().collect()
}

/// what's known of the worker of `build` whose thread is `worker`: its trace's parks and, from
/// `capture`, its switches and stacks. `worker` none is a trace's one runtime thread from before
/// workers, found in the capture as [`runtime_thread`] says.
fn observed_of(build: &Traced, capture: Option<&Capture>, worker: Option<u32>) -> Observed {
    let parks = Parks::of(&build.lines, build.end_ns, worker);
    let locks: Vec<(u64, u64, String)> = build
        .lines
        .iter()
        .filter_map(Line::wait)
        .filter(|wait| wait.kind() == shikumi_trace::WaitKind::Lock)
        .filter_map(|wait| {
            let path = wait.what()?.as_str().to_owned();
            Some((wait.asked_ns(), wait.ended_ns(), path))
        })
        .collect();
    let Some(capture) = capture else {
        return Observed {
            parks,
            thread: None,
            without: Unobserved::NoRecord,
            locks,
        };
    };
    let switches = match &capture.switches {
        Ok(switches) => switches,
        Err(_) => {
            return Observed {
                parks,
                thread: None,
                without: Unobserved::SwitchesUnreadable,
                locks,
            };
        }
    };
    let (start, end) = (build.start_ns, build.start_ns + build.end_ns);
    let none = crate::perf_data::Losses::default();
    let losses = capture
        .system
        .as_ref()
        .map_or(&none, |system| &system.read.losses);
    let tid = match worker {
        Some(worker) => Some(i64::from(worker)),
        None => runtime_thread(switches, start, end),
    };
    let thread = tid.map(|tid| {
        let thread = Thread::of_within(switches, tid, build.start_ns, &capture.decoded, losses);
        match &capture.wakes {
            Some(Ok(wakes)) => {
                thread.with_wakes(wakes, tid, build.start_ns, build.start_ns + build.end_ns)
            }
            _ => thread,
        }
    });
    Observed {
        parks,
        thread,
        without: Unobserved::OutsideCapture,
        locks,
    }
}

/// the runtime thread of a build from before workers whose trace spans `start_ns` to `end_ns` on
/// the monotonic clock: the `shikumi` main thread with the most switch records inside it.
fn runtime_thread(switches: &[Switch], start_ns: u64, end_ns: u64) -> Option<i64> {
    let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
    for switch in switches
        .iter()
        .filter(|s| (start_ns..=end_ns).contains(&s.at_ns) && s.comm == "shikumi" && s.pid == s.tid)
    {
        *counts.entry(switch.tid).or_default() += 1;
    }
    counts
        .into_iter()
        .max_by_key(|(_, n)| *n)
        .map(|(tid, _)| tid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::late::fixtures::{MS, late, switch, traced};

    // a step late while its worker was parked names that park from the trace's wake lines: worker 7
    // parked at 10 ms and came back at 50 ms, so at the step's ready time, 20 ms, it was parked,
    // and worker 8, which never parked, wasn't. who Tokio notified for the step's task isn't in any
    // record, and the line says so rather than leave it out.
    #[test]
    fn a_step_late_on_a_parked_worker_names_the_park_and_the_workers_not_parked() {
        let on = |thread: u32, at_ms: u64, source: shikumi_trace::WakeSource| {
            Line::Wake(shikumi_trace::WakeLine {
                source,
                at_ns: at_ms * MS,
                by: None,
                site: None,
                counters: Some(shikumi_trace::Schedstat {
                    on_cpu_ns: at_ms,
                    run_delay_ns: 0,
                    thread: Some(thread),
                }),
            })
        };
        let build = Traced {
            lines: vec![
                on(8, 5, shikumi_trace::WakeSource::Woke),
                on(7, 10, shikumi_trace::WakeSource::Park),
                on(7, 50, shikumi_trace::WakeSource::Woke),
            ],
            ..traced(
                (0, 100 * MS),
                vec![Late {
                    worker: Some(7),
                    ..late(20, 50)
                }],
            )
        };
        let steps = broken_by_worker(&build, &build.late, None);
        let report = render(
            &[Build {
                row: "cold".to_owned(),
                candidate: "c".to_owned(),
                round: 0,
                steps,
                admission: Admission::default(),
                timeline: Timeline::of(&[], &[]),
                on_cpu: None,
                held: Vec::new(),
                held_on_cpu: None,
                starts: crate::late::Starts::default(),
            }],
            None,
        );
        assert!(
            report.contains("its worker 7 was parked from 10.000 ms to 50.000 ms")
                && report.contains("1 of 1 other workers weren't parked: 8")
                && report.contains("which worker Tokio notified isn't recorded"),
            "{report}"
        );
    }

    // a park over which a lock wait the trace recorded ran names the lock by its path, for as
    // long as the wait overlaps it, and not past the wait's end.
    #[test]
    fn a_park_over_a_lock_wait_names_the_lock() {
        let trace = format!(
            "{}\n{}\n{}\n{}\n",
            serde_json::to_string(&Line::Header(shikumi_trace::Header {
                schema_version: shikumi_trace::TraceVersion,
                started_at_unix_ms: 1,
                started_at_monotonic_ns: 1,
            }))
            .unwrap(),
            r#"{"kind":"wait","on":"lock","site":null,"what":"/state/worktrees/w/ingest.lock","task":null,"asked_ns":5000000,"began_ns":5000000,"ended_ns":50000000}"#,
            r#"{"kind":"wake","source":"park","at_ns":10000000,"by":null,"site":null}"#,
            r#"{"kind":"wake","source":"woke","at_ns":60000000,"by":"blocking","site":{"file":"crates/engine/src/ingest.rs","line":312}}"#,
        );
        let build = Traced {
            lines: shikumi_trace::read(&trace).unwrap(),
            ..traced((0, 100 * MS), vec![late(10, 60)])
        };
        let broken = &break_down(&build.late, &observed_of(&build, None, None))[0];
        let parts: Vec<(String, u64)> = broken
            .parts
            .iter()
            .map(|(part, ns)| (part.to_string(), *ns))
            .collect();
        let woke = "parked, woke by blocking from crates/engine/src/ingest.rs:312, no gatherer arm \
                    within 1 ms";
        assert_eq!(
            parts,
            [
                (woke.to_owned(), 10 * MS),
                (
                    format!("{woke}, while waiting for the lock /state/worktrees/w/ingest.lock"),
                    40 * MS
                ),
            ]
        );
        assert_eq!(broken.remainder_ns, 0);
    }

    // the `shikumi` main thread the system-wide capture saw most inside a build is its runtime
    // thread, and its switch records break a late step down into its time on its CPU and off it.
    #[test]
    fn the_capture_s_main_thread_breaks_a_late_step_down() {
        let files = CaptureFiles {
            switches: None,
            wakes: None,
        };
        // with no capture file given, no symbols are read.
        let mut capture = capture::read_capture(
            &files,
            &[(0, 200 * MS)],
            &std::collections::BTreeSet::new(),
            Path::new("/nonexistent/kallsyms"),
        );
        capture.switches = Ok(vec![
            switch(9, 0, 20, &[]),
            switch(7, 0, 50, &["schedule", "futex_wait"]),
            switch(9, 0, 80, &[]),
            switch(7, 0, 120, &["schedule", "futex_wait"]),
        ]);
        let build = traced((0, 200 * MS), vec![late(20, 100)]);
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture), None))[0];
        let parts: Vec<(Part, u64)> = broken.parts.clone().into_iter().collect();
        assert_eq!(
            parts,
            [
                (Part::Running, 50 * MS),
                (Part::Off("futex_wait".to_owned()), 30 * MS),
            ]
        );
        assert_eq!(broken.remainder_ns, 0);
    }

    // a poll that held its worker is named from the trace's lines alone, with where its task was
    // spawned and what it was doing, though no capture was given. a job with no step past the
    // bound and no poll held has nothing to break down.
    #[test]
    fn a_held_poll_is_named_without_a_capture() {
        let held = HeldStretch {
            worker: 7,
            began_ns: 10 * MS,
            ended_ns: 17 * MS,
            site: Some(shikumi_trace::WakeSite {
                file: "crates/engine/src/schedule.rs".into(),
                line: std::num::NonZeroU32::new(2528).unwrap(),
            }),
            under: None,
            counts: None,
            cpu_wait: None,
            on_cpu: None,
            holding: shikumi_trace::Holding::Unsure,
        };
        let observed = Observed {
            parks: None,
            thread: None,
            without: Unobserved::NoRecord,
            locks: Vec::new(),
        };
        let build = |held| Build {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            steps: Vec::new(),
            admission: Admission::default(),
            timeline: Timeline::of(&[], &[]),
            on_cpu: None,
            held,
            held_on_cpu: None,
            starts: crate::late::Starts::default(),
        };
        let named = breakdown(&[build(break_down(&[held], &observed))], None)
            .expect("a held poll is broken down with no capture");
        assert!(
            named.contains(
                "- cold c round 0: a poll of the task spawned at crates/engine/src/schedule.rs:2528, \
                 between its task's steps, with no reading from before it to tell its wait for a \
                 CPU, unsure whether past the bound 7.000 ms held"
            ),
            "{named}"
        );
        assert_eq!(breakdown(&[build(Vec::new())], None), None);
    }
}
