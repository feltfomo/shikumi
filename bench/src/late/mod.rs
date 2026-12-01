//! the late-step breakdown: each late step of a job's Shikumi builds, its lateness split into what
//! the build's runtime thread was doing over it, from the job's kept traces and, when it kept one,
//! its perf capture; and beside it, any thread's whole window from a per-thread capture of its
//! switch records, in `window`. how a step is cut and what each part says is in
//! docs/architecture/bench.md, under "Breaking a late step down"; late steps are the trace
//! crate's own rule, [`shikumi_trace::late`]. this file reads each build's trace, finds its
//! runtime thread, and hands what's known of it to the breakdown.

mod admission;
mod breakdown;
mod capture;
mod cpu;
#[cfg(test)]
mod fixtures;
mod owner;
mod parks;
mod render;
mod script;
mod system;
mod thread;
mod wakes;
mod window;

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Late, Line};

pub use self::admission::{Admission, AdmissionWait, admission};
pub use self::breakdown::{Broken, Frame, Observed, Part, Unobserved, break_down};
pub use self::capture::{
    Allocating, Capture, CaptureFiles, Captured, Processes, StackDump, Timing, read_capture,
};
pub use self::cpu::{Cpu, Split, Unsplit};
pub use self::owner::{DaemonSwitches, OwnerWait, daemon_switches, owner_waits, render_owner};
pub use self::parks::Parks;
pub use self::render::render;
pub use self::script::{Switch, scan};
pub use self::thread::Thread;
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
    /// whether its version records the runtime thread's scheduler counters.
    counted: bool,
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, its late steps broken
/// down over its trace and, when `files` names one, the capture. the traces are read first, since
/// their late steps say which windows of the capture the breakdown needs; every trace, every file
/// and every build is read on the pool, and the builds come back in `records`' order.
pub fn read_job(
    records: &[Record],
    traces: &Path,
    files: Option<&CaptureFiles>,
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
    let builds = traced
        .into_par_iter()
        .map(|build| {
            let observed = observed_of(&build, capture.as_ref());
            Build {
                steps: break_down(&build.late, &observed),
                admission: admission(&build.lines),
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
        version,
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
        counted: version.counts_scheduling(),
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
    // with no system-wide capture, a per-thread cpu-clock capture of the build's main thread says
    // which thread it sampled, and its samples say when that thread ran.
    let alone = capture.system.is_none() && switches.is_empty();
    let (start, end) = (build.start_ns, build.start_ns + build.end_ns);
    let tid = runtime_thread(capture, switches, start, end).or_else(|| {
        alone
            .then(|| sampled_thread(&capture.ran.kept, start, end))
            .flatten()
    });
    let none = crate::perf_data::Losses::default();
    let losses = capture
        .system
        .as_ref()
        .map_or(&none, |system| &system.read.losses);
    let thread = tid.map(|tid| {
        let mut thread = match (alone, capture.ran.kept.get(&tid)) {
            (true, Some(ran)) => Thread::of_samples(ran, build.start_ns),
            _ => Thread::of_within(switches, tid, build.start_ns, &capture.decoded, losses),
        };
        thread.unread_stacks = !capture.stacks.unread.is_empty();
        let thread = match capture.stacks.kept.get(&tid) {
            Some(stacks) => thread.with_stacks(stacks, build.start_ns),
            None => thread,
        };
        let thread = match capture.ran.kept.get(&tid) {
            Some(ran) => thread.with_ran(ran, build.start_ns),
            None => thread,
        };
        // the runtime thread is its process's main thread, so its tid is the process's pid.
        let thread = match capture.threads.kept.allocating.get(&tid) {
            Some(samples) => thread.with_others(samples, tid, build.start_ns),
            None => thread,
        };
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

/// the thread a per-thread cpu-clock capture sampled most inside the build spanning `start_ns` to
/// `end_ns` on the monotonic clock, for a build no switch capture covered.
fn sampled_thread(ran: &BTreeMap<i64, Vec<Switch>>, start_ns: u64, end_ns: u64) -> Option<i64> {
    ran.iter()
        .map(|(tid, samples)| {
            let inside = samples
                .iter()
                .filter(|sample| (start_ns..=end_ns).contains(&sample.at_ns))
                .count();
            (inside, *tid)
        })
        .filter(|(inside, _)| *inside > 0)
        .max()
        .map(|(_, tid)| tid)
}

/// the runtime thread of the build whose trace spans `start_ns` to `end_ns` on the monotonic clock:
/// the thread a per-thread capture followed inside it, else the `shikumi` main thread with the most
/// switch records inside it.
fn runtime_thread(
    capture: &Capture,
    switches: &[Switch],
    start_ns: u64,
    end_ns: u64,
) -> Option<i64> {
    let inside = |switch: &Switch| (start_ns..=end_ns).contains(&switch.at_ns);
    let followed = capture
        .stacks
        .kept
        .iter()
        .filter(|(_, samples)| samples.iter().any(inside))
        .max_by_key(|(_, samples)| samples.iter().filter(|s| inside(s)).count())
        .map(|(tid, _)| *tid);
    followed.or_else(|| {
        let mut counts: BTreeMap<i64, usize> = BTreeMap::new();
        for switch in switches
            .iter()
            .filter(|s| inside(s) && s.comm == "shikumi" && s.pid == s.tid)
        {
            *counts.entry(switch.tid).or_default() += 1;
        }
        counts
            .into_iter()
            .max_by_key(|(_, n)| *n)
            .map(|(tid, _)| tid)
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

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
            r#"{"kind":"lock-wait","path":"/state/worktrees/w/ingest.lock","asked_ns":5000000,"held_ns":50000000}"#,
            r#"{"kind":"wake","source":"park","at_ns":10000000,"by":null,"site":null}"#,
            r#"{"kind":"wake","source":"woke","at_ns":60000000,"by":"blocking","site":{"file":"crates/engine/src/ingest.rs","line":312}}"#,
        );
        let build = Traced {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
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

    // a build no switch capture covered, with a per-thread cpu-clock capture of its main thread,
    // has that thread taken as its runtime thread and its samples' times as the stretches it ran:
    // a late step over them breaks down into what they ran, and the time no sample covers is
    // named no running part.
    #[test]
    fn a_cpu_capture_alone_names_what_a_late_step_ran() {
        let files = CaptureFiles {
            perf: PathBuf::from("/nonexistent/perf"),
            switches: None,
            stacks: Vec::new(),
            cpu: Vec::new(),
            threads: Vec::new(),
            wakes: None,
        };
        let mut capture = read_capture(&files, &[(0, 200 * MS)]);
        let gatherer = "<shikumi_engine::schedule::Gatherer>::run";
        let rehash = "<hashbrown::raw::RawTable<u64>>::reserve_rehash";
        let sample = |at_ms: u64, frame: &str| Switch {
            user: vec![frame.to_owned()],
            cpu: None,
            ..switch(7, 0, at_ms, &[])
        };
        let samples: Vec<Switch> = (20..=60)
            .map(|ms| sample(ms, gatherer))
            .chain((80..=100).map(|ms| sample(ms, rehash)))
            .collect();
        capture.ran.kept.insert(7, samples);
        let build = Traced {
            row: "cold".to_owned(),
            candidate: "c".to_owned(),
            round: 0,
            counted: false,
            lines: Vec::new(),
            start_ns: 0,
            end_ns: 200 * MS,
            late: vec![late(20, 100)],
        };
        let broken = &break_down(&build.late, &observed_of(&build, Some(&capture)))[0];
        let running: Vec<(Part, u64)> = broken
            .parts
            .clone()
            .into_iter()
            .filter(|(part, _)| matches!(part, Part::Running(_)))
            .collect();
        assert_eq!(
            running,
            [
                (Part::Running(Frame::Ran(gatherer.to_owned())), 40 * MS),
                (Part::Running(Frame::RanOutside(rehash.to_owned())), 20 * MS),
            ],
            "{:?}",
            broken.parts
        );
    }

    // a stack capture perf couldn't read is that capture's not-observed part: a thread left with
    // no stacks names it, and the switch records still give the rest of the breakdown.
    #[test]
    fn an_unreadable_stack_capture_is_its_own_not_observed_part() {
        let files = CaptureFiles {
            perf: PathBuf::from("/nonexistent/perf"),
            switches: None,
            stacks: vec![PathBuf::from("/nonexistent/rt-7.data")],
            cpu: Vec::new(),
            threads: Vec::new(),
            wakes: None,
        };
        let mut capture = read_capture(&files, &[(0, 200 * MS)]);
        assert_eq!(
            capture.stacks.unread.len(),
            1,
            "the unreadable file is named on its own"
        );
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
                (Part::Running(Frame::StacksUnreadable), 50 * MS),
                (Part::Off("futex_wait".to_owned()), 30 * MS),
            ]
        );
        assert_eq!(broken.remainder_ns, 0);
    }
}
