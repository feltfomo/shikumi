//! a plan's inputs into the store: the ones a build's hold found missing are added or built
//! before any unit runs, so every unit finds what it reads valid and held.

use std::collections::BTreeSet;

use shikumi_derivation::{StoreDerivation, StorePath};
use shikumi_trace::{Step, Trace, monotonic_ns};
use shikumi_transport::{BuildTarget, SourceNar, StoreTransport};

use crate::{EngineError, Input};

/// what a hold has to cover for `inputs`: each added path, and each fetched derivation with its
/// output, so whichever connection or process adds or builds one, it stays held.
pub(crate) fn held(inputs: &[Input]) -> impl Iterator<Item = &StorePath> {
    inputs
        .iter()
        .flat_map(|input| match input {
            Input::Added { address, .. } => [Some(address.path()), None],
            Input::Fetched(drv) => [Some(drv.path()), Some(output(drv))],
        })
        .flatten()
}

/// adds every input the store lacks, by `valid`, what the build's hold found, and builds every
/// fetch whose output it lacks. returns the NAR bytes the adds sent.
pub(crate) async fn place<T: StoreTransport>(
    store: &T,
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    trace: &Trace,
) -> Result<u64, EngineError> {
    let mut adds = Vec::new();
    let mut sent = 0;
    let mut missing: Vec<&StoreDerivation> = Vec::new();
    for input in inputs {
        match input {
            Input::Added {
                address,
                nar_size,
                nar,
            } => {
                if !valid.contains(address.path()) {
                    sent += nar_size;
                    adds.push(SourceNar {
                        address: address.clone(),
                        nar_size: *nar_size,
                        nar: nar(),
                    });
                }
            }
            Input::Fetched(drv) => {
                if !valid.contains(output(drv)) {
                    missing.push(drv);
                }
            }
        }
    }
    if !adds.is_empty() {
        let from = monotonic_ns();
        store.add_sources(adds).await?;
        trace.record(Step::SourceAdd, None, from, monotonic_ns());
    }
    if !missing.is_empty() {
        trace
            .time_async(Step::DrvWrite, None, store.add_derivations(&missing))
            .await?;
        let targets: Vec<BuildTarget> = missing
            .iter()
            .map(|drv| BuildTarget {
                derivation: drv.path().clone(),
                outputs: BTreeSet::from([shikumi_action::output().clone()]),
            })
            .collect();
        // downloads, which use no cores; the daemon's `max-jobs` paces them.
        trace
            .time_async(Step::Build, None, store.build(&targets, None))
            .await?;
    }
    Ok(sent)
}

/// a fetch's one output.
fn output(drv: &StoreDerivation) -> &StorePath {
    drv.output(shikumi_action::OUTPUT)
        .expect("a fetch has the one output every action has")
}
