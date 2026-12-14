//! the late-step readers: each build's timeline from its trace alone, in `timeline`, and each late
//! step's lateness split into what the build's runtime thread was doing over it, from the trace's
//! wake lines and, when the job kept one, a system-wide capture; what that thread ran over each,
//! from a cpu-clock capture, in `oncpu`; and beside them, any thread's
//! whole window from a per-thread capture of its switch records, in `window`. how each reads a
//! step is in docs/architecture/bench.md, under "A build's timeline" and "Breaking a late step
//! down"; late steps are the trace crate's own rule, [`shikumi_trace::late`]. this file reads each
//! build's trace, finds its runtime thread, and hands what's known of it to both.

mod admission;
mod breakdown;
mod capture;
mod cpu;
#[cfg(test)]
mod fixtures;
mod oncpu;
mod owner;
mod parks;
mod render;
mod script;
mod system;
mod thread;
mod timeline;
mod wakes;
mod window;

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Late, Line};

pub use self::admission::{Admission, AdmissionWait, admission};
pub use self::breakdown::{Broken, Observed, Part, Unobserved, break_down};
pub use self::capture::{Capture, CaptureFiles, Timing, read_capture};
pub use self::cpu::{Cpu, Split, Unsplit};
pub use self::oncpu::{Ran, render_on_cpu};
pub use self::owner::{DaemonSwitches, OwnerWait, daemon_switches, owner_waits, render_owner};
pub use self::parks::Parks;
pub use self::render::render;
pub use self::script::{Switch, scan};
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
    /// what its runtime thread ran over each late step, from a cpu-clock capture; none when the
    /// job gave none, or why it couldn't be read for this build.
    pub on_cpu: Option<Result<Vec<Ran>, String>>,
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
    /// whether its trace records the runtime thread's scheduler counters: every trace the bench
    /// reads does, and a test's trace may say it doesn't.
    counted: bool,
    timeline: Timeline,
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, its late steps broken
/// down over its trace and, when `files` names one, the capture, and what its runtime thread ran
/// over each from the cpu-clock capture `cpu`, when there's one. the traces are read first, since
/// their late steps say which windows of the captures the breakdown needs; every trace, every file
/// and every build is read on the pool, and the builds come back in `records`' order.
pub fn read_job(
    records: &[Record],
    traces: &Path,
    files: Option<&CaptureFiles>,
    cpu: Option<&Path>,
) -> Result<(Vec<Build>, Option<Capture>), String> {
    let traced: Vec<Traced> = records
        .par_iter()
        .map(|record| trace_of(record, traces))
        .collect::<Result<Vec<_>, String>>()?
        .into_iter()
        .flatten()
        .collect();
    let capture = files
        .map(|files| system::observe(&traced, files, Path::new("/proc/kallsyms")))
        .transpose()?;
    let sampled = cpu.map(|file| oncpu::sampled(file, &traced, Path::new("/proc/kallsyms")));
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
            let observed = observed_of(&build, capture.as_ref());
            build.timeline.cargo_ns = cargo.get(&(build.row.clone(), build.round)).copied();
            let on_cpu = sampled.as_ref().map(|sampled| match sampled {
                Ok(sampled) => oncpu::ran(&build, sampled),
                Err(why) => Err(why.clone()),
            });
            Build {
                on_cpu,
                steps: break_down(&build.late, &observed),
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

/// `record`'s kept trace and its late steps, or none for Cargo's record or one whose trace the job
/// didn't keep.
fn trace_of(record: &Record, traces: &Path) -> Result<Option<Traced>, String> {
    let Some(crate::traces::Kept {
        path,
        candidate,
        lines,
    }) = crate::traces::kept(record, traces)?
    else {
        return Ok(None);
    };
    let start_ns = lines
        .iter()
        .find_map(|line| match line {
            Line::Header(header) => Some(header.started_at_monotonic_ns),
            _ => None,
        })
        .ok_or_else(|| format!("{}: no header", path.display()))?;
    let spans = crate::steps::spans(&lines);
    let end_ns = spans.iter().map(|span| span.end_ns()).max().unwrap_or(0);
    Ok(Some(Traced {
        row: record.scenario().name().to_owned(),
        candidate,
        round: record.iteration(),
        late: shikumi_trace::past_bound(&spans),
        counted: true,
        timeline: Timeline::given(&lines, &spans, record.slots(), Some(record.wall_time_ns())),
        lines,
        start_ns,
        end_ns,
    }))
}

/// what's known of `build`'s runtime thread: its trace's parks and, from `capture`, its switches
/// and stacks.
fn observed_of(build: &Traced, capture: Option<&Capture>) -> Observed {
    let parks = Parks::of(&build.lines, build.end_ns);
    let counts = build.counted;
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
            counts,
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
                counts,
            };
        }
    };
    let (start, end) = (build.start_ns, build.start_ns + build.end_ns);
    let none = crate::perf_data::Losses::default();
    let losses = capture
        .system
        .as_ref()
        .map_or(&none, |system| &system.read.losses);
    let thread = runtime_thread(switches, start, end).map(|tid| {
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
        counts,
    }
}

/// the runtime thread of the build whose trace spans `start_ns` to `end_ns` on the monotonic clock:
/// the `shikumi` main thread with the most switch records inside it.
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
    use crate::late::fixtures::{MS, late, switch};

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
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
            timeline: Timeline::of(&[], &[]),
            lines: shikumi_trace::read(&trace).unwrap(),
            start_ns: 0,
            end_ns: 100 * MS,
            late: vec![late(10, 60)],
        };
        let broken = &break_down(&build.late, &observed_of(&build, None))[0];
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
        let mut capture = read_capture(&files, &[(0, 200 * MS)]);
        capture.switches = Ok(vec![
            switch(9, 0, 20, &[]),
            switch(7, 0, 50, &["schedule", "futex_wait"]),
            switch(9, 0, 80, &[]),
            switch(7, 0, 120, &["schedule", "futex_wait"]),
        ]);
        let build = Traced {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
            timeline: Timeline::of(&[], &[]),
            lines: Vec::new(),
            start_ns: 0,
            end_ns: 200 * MS,
            late: vec![late(20, 100)],
        };
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture)))[0];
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
}
