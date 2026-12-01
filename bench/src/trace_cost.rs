//! what the build trace's wait recording costs a build, measured on the recording path itself
//! rather than by a switch in the product to turn it off: the nanoseconds one wait line costs to
//! record and to write, and the nanoseconds a watched poll adds to a bare one. a build's share is
//! these times its line and poll counts, which `bar late` prints for each build it reads.

use std::panic::Location;
use std::time::Instant;

use shikumi_trace::{Trace, WaitKind};

/// the recording path's costs, each a mean over `count` repetitions on one thread, the way a
/// build's runtime thread pays them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Costs {
    pub count: u32,
    /// recording one wait line into a live trace.
    pub record_ns: f64,
    /// writing one wait line of a finished trace out as JSON.
    pub write_ns: f64,
    /// a poll of a watched future, less the same poll of the bare future.
    pub poll_ns: f64,
}

/// measures each cost over `count` repetitions.
pub fn measure(count: u32) -> Result<Costs, String> {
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
    let finished = trace
        .finish()
        .map_err(|e| format!("finishing the measured trace: {e}"))?;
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
    Ok(Costs {
        count,
        record_ns,
        write_ns,
        poll_ns,
    })
}

fn per(started: Instant, count: u32) -> f64 {
    started.elapsed().as_nanos() as f64 / f64::from(count.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    // every cost is measured over the repetitions asked for, and a wait line can't cost nothing
    // to record or write.
    #[test]
    fn each_cost_is_measured_over_its_repetitions() {
        let costs = measure(1000).unwrap();
        assert_eq!(costs.count, 1000);
        assert!(costs.record_ns > 0.0 && costs.write_ns > 0.0, "{costs:?}");
    }
}
