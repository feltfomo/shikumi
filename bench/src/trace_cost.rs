//! what the build trace's recording costs a build, measured on the recording path itself rather
//! than by a switch in the product to turn it off: the nanoseconds one wait line costs to record
//! and to write, the nanoseconds a watched poll adds to a bare one, and the nanoseconds the
//! additions journal adds to recording one store path. a build's share is these times its line
//! and poll counts, which `bar late` prints for each build it reads, and its additions, which its
//! build line lists.

use std::panic::Location;
use std::time::Instant;

use shikumi_trace::{Trace, WaitKind};

/// the recording path's costs, each a mean over `count` repetitions on one thread, the way each of
/// a build's workers pays them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Costs {
    pub count: u32,
    /// recording one wait line into a live trace.
    pub record_ns: f64,
    /// making the same line by the record's own code, without appending it to the trace: the part
    /// of `record_ns` the line's own shape costs.
    pub line_ns: f64,
    /// the line's size in memory, which making and appending it each move.
    pub line_bytes: usize,
    /// the trace's finish over the waits recorded into it, a wait: where each kept wait's line is
    /// built.
    pub finish: shikumi_trace::cost::Spent,
    /// the finish's wait log take, which merges the parts and builds each line as it goes, a
    /// wait, read on a trace of the same waits.
    pub finish_take: shikumi_trace::cost::Spent,
    /// writing one wait line of a finished trace out as JSON.
    pub write_ns: f64,
    /// a poll of a watched future, less the same poll of the bare future.
    pub poll_ns: f64,
    /// a task's poll on a runtime with the trace's poll hooks, under its waking guard, less on one
    /// without: what the hooks add to every poll of a build's tasks.
    pub hook_ns: f64,
    /// recording one store path a build added into a trace with an additions journal, less into
    /// one without: the journal's append.
    pub journal_ns: f64,
}

/// measures each cost over `count` repetitions, the journal's written in `journal_dir`, where a
/// build's trace would be, and removed.
pub fn measure(count: u32, journal_dir: &std::path::Path) -> Result<Costs, String> {
    let site = Location::caller();
    let trace = Trace::start();
    let now = shikumi_trace::monotonic_ns();
    let started = Instant::now();
    for at in 0..u64::from(count) {
        trace.waits().record(
            WaitKind::Job,
            Some(site),
            None,
            Some(1),
            (now + at, now + at, now + at + 1),
        );
    }
    let record_ns = per(started, count);
    let line_ns = shikumi_trace::cost::line_alone(count, shikumi_trace::cost::read_ns(count)).ns;
    let mut finished = None;
    let finish = shikumi_trace::cost::per_wait(count, shikumi_trace::cost::read_ns(count), || {
        finished = Some(trace.finish());
    });
    let finished = finished
        .ok_or("the measured trace was never finished")?
        .map_err(|e| format!("finishing the measured trace: {e}"))?;
    // the same waits again, on a trace of their own, for the finish's two wait steps apart.
    let parted = Trace::start();
    let now = shikumi_trace::monotonic_ns();
    for at in 0..u64::from(count) {
        parted.waits().record(
            WaitKind::Job,
            Some(site),
            None,
            Some(1),
            (now + at, now + at, now + at + 1),
        );
    }
    let parts = shikumi_trace::cost::finish_parts(&parted, shikumi_trace::cost::read_ns(count));
    let finish_take = parts.take;
    let started = Instant::now();
    finished
        .write(&mut std::io::sink())
        .map_err(|e| format!("writing the measured trace: {e}"))?;
    let write_ns = per(started, count);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("starting a runtime: {e}"))?;
    let polled = |watched: bool| {
        let yields = async move {
            for _ in 0..count {
                tokio::task::yield_now().await;
            }
        };
        let trace = Trace::start();
        let started = Instant::now();
        if watched {
            runtime.block_on(trace.watched(yields));
        } else {
            runtime.block_on(yields);
        }
        per(started, count)
    };
    let bare = polled(false);
    let poll_ns = polled(true) - bare;
    // a runtime's start and its first polls weigh on whichever runs first, so the two run in
    // turns, and the median of their differences is the cost.
    let mut differences = Vec::with_capacity(PAIRS);
    for _ in 0..PAIRS {
        let without = task_polled(count, false)?;
        differences.push(task_polled(count, true)? - without);
    }
    differences.sort_by(f64::total_cmp);
    let hook_ns = differences[PAIRS / 2];
    let journal = shikumi_trace::journal_beside(&journal_dir.join("trace-cost.jsonl"));
    let adding = |journaled: bool| -> Result<f64, String> {
        let trace = Trace::start();
        if journaled {
            trace
                .journal_to(&journal)
                .map_err(|e| format!("creating {}: {e}", journal.display()))?;
        }
        let path = "/nix/store/00000000000000000000000000000000-added".to_owned();
        let started = Instant::now();
        for _ in 0..count {
            trace.added([path.clone()]);
        }
        let took = per(started, count);
        if let Some(failure) = trace.journal_failure() {
            return Err(failure.to_string());
        }
        trace
            .journal_done()
            .map_err(|e| format!("removing {}: {e}", journal.display()))?;
        Ok(took)
    };
    let journal_ns = adding(true)? - adding(false)?;
    Ok(Costs {
        count,
        record_ns,
        line_ns,
        line_bytes: shikumi_trace::cost::line_bytes(),
        finish,
        finish_take,
        write_ns,
        poll_ns,
        hook_ns,
        journal_ns,
    })
}

/// how many times the hooked and bare runtimes are measured in turn.
const PAIRS: usize = 7;

/// the nanoseconds one poll of a task takes on a one-worker runtime, built as a build's is, with
/// the trace's poll hooks and under its waking guard where `hooked` says, over `count` polls: a
/// task that yields `count` times is polled once for each.
fn task_polled(count: u32, hooked: bool) -> Result<f64, String> {
    let runtime = shikumi_parallel::runtime(std::num::NonZeroUsize::MIN, |builder| {
        if hooked {
            shikumi_trace::watch_wakes(builder)
        } else {
            builder
        }
    })
    .map_err(|e| format!("starting a runtime: {e}"))?;
    let trace = std::sync::Arc::new(Trace::start());
    let measured = runtime.spawn(async move {
        // made on the worker, the guard makes the trace the one its hooks record into.
        let waking = hooked.then(|| trace.waking());
        let started = Instant::now();
        let polled = tokio::spawn(async move {
            for _ in 0..count {
                tokio::task::yield_now().await;
            }
        });
        let polled = polled.await;
        let took = per(started, count);
        drop(waking);
        polled.map(|()| took)
    });
    runtime
        .block_on(measured)
        .map_err(|e| format!("the measured task: {e}"))?
        .map_err(|e| format!("the measured task's polls: {e}"))
}

fn per(started: Instant, count: u32) -> f64 {
    started.elapsed().as_nanos() as f64 / f64::from(count.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    // every cost is measured over the repetitions asked for, a wait line can't cost nothing to
    // record or write, and a journal's append, a write to a file each time, costs more than the
    // addition alone; the journal is gone afterwards.
    #[test]
    fn each_cost_is_measured_over_its_repetitions() {
        let directory = tempfile::tempdir().unwrap();
        let costs = measure(1000, directory.path()).unwrap();
        assert_eq!(costs.count, 1000);
        assert!(costs.record_ns > 0.0 && costs.write_ns > 0.0, "{costs:?}");
        assert!(costs.journal_ns > 0.0, "{costs:?}");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }
}
