//! a plan's inputs into the store: the ones a build's hold found missing are added or built
//! before any unit reads them, so every unit finds what it reads valid and held.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use shikumi_derivation::{StoreDerivation, StoreDir, StorePath};
use shikumi_trace::{Chain, Step, Trace};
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

/// the added inputs a build in the owned sandbox, `owned`, shows its units from their trees on
/// disk rather than the store, by path: none for a build of derivations.
pub(crate) fn on_disk(inputs: &[Input], owned: bool) -> HashMap<StorePath, PathBuf> {
    inputs
        .iter()
        .filter_map(|input| match input {
            Input::Added {
                address,
                tree: Some(tree),
                ..
            } if owned => Some((address.path().clone(), tree.path().to_owned())),
            _ => None,
        })
        .collect()
}

/// the paths [`place`] adds or builds for `inputs`, by `valid`, what the build's hold found: each
/// added path the store lacks, and each fetched derivation's output it lacks, apart from those
/// in `on_disk`.
pub(crate) fn placing(
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    on_disk: &HashMap<StorePath, PathBuf>,
) -> BTreeSet<StorePath> {
    inputs
        .iter()
        .map(|input| match input {
            Input::Added { address, .. } => address.path(),
            Input::Fetched(drv) => output(drv),
        })
        .filter(|path| !valid.contains(*path) && !on_disk.contains_key(*path))
        .cloned()
        .collect()
}

/// every path [`place`] makes for `inputs`, by `valid`, what the build's hold found: what
/// [`placing`] names, and each fetched derivation's `.drv` it writes that the store lacked, which no
/// unit reads but the build added all the same.
pub(crate) fn adding(
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    on_disk: &HashMap<StorePath, PathBuf>,
) -> BTreeSet<StorePath> {
    let mut adding = placing(inputs, valid, on_disk);
    adding.extend(inputs.iter().filter_map(|input| match input {
        Input::Fetched(drv) if !valid.contains(output(drv)) && !valid.contains(drv.path()) => {
            Some(drv.path().clone())
        }
        _ => None,
    }));
    adding
}

/// adds every input the store lacks, by `valid`, what the build's hold found, apart from those
/// in `on_disk`, and builds every fetch whose output it lacks, the two side by side, since
/// neither reads the other. `chain` is what released the hold's answer, and once both are done,
/// it's what releases a unit that reads them. returns the NAR bytes the adds sent.
pub(crate) async fn place<T: StoreTransport>(
    store: &T,
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    on_disk: &HashMap<StorePath, PathBuf>,
    trace: &Trace,
    chain: &mut Chain,
) -> Result<u64, EngineError> {
    let mut adds = Vec::new();
    let mut sent = 0;
    let mut missing: Vec<&StoreDerivation> = Vec::new();
    for input in inputs {
        match input {
            Input::Added { address, .. } => {
                if !valid.contains(address.path()) && !on_disk.contains_key(address.path()) {
                    let source = nar_of(input).expect("an added input has a NAR");
                    sent += source.nar_size;
                    adds.push(source);
                }
            }
            Input::Fetched(drv) => {
                if !valid.contains(output(drv)) {
                    missing.push(drv);
                }
            }
        }
    }
    let (mut added, mut fetched) = (chain.clone(), chain.clone());
    let adding = async {
        if !adds.is_empty() {
            trace
                .time_step(&mut added, Step::SourceAdd, None, store.add_sources(adds))
                .await?;
        }
        Ok::<_, EngineError>(())
    };
    let fetching = async {
        if !missing.is_empty() {
            trace
                .time_step(
                    &mut fetched,
                    Step::DrvWrite,
                    None,
                    store.add_derivations(&missing),
                )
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
                .time_step(&mut fetched, Step::Build, None, store.build(&targets, None))
                .await?;
        }
        Ok::<_, EngineError>(())
    };
    tokio::try_join!(adding, fetching)?;
    *chain = added;
    chain.join(&fetched);
    Ok(sent)
}

/// adds the inputs at `shown`, by their place in `inputs`: the added inputs the owned sandbox
/// shows its units from disk that the build's hold found missing. an output can name one, as a
/// test executable names its package through `CARGO_MANIFEST_DIR`, and a program run right after
/// the build reads it in the store. so the build adds them in one request before any unit runs,
/// as a step of its own: what it sends follows the edit, not what the build makes. returns the
/// NAR bytes it sent.
pub(crate) async fn add_shown<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    inputs: &[Input],
    shown: &[usize],
    trace: &Trace,
    chain: &mut Chain,
) -> Result<u64, EngineError> {
    let adds: Vec<SourceNar> = shown.iter().filter_map(|&at| nar_of(&inputs[at])).collect();
    if adds.is_empty() {
        return Ok(0);
    }
    let sent = adds.iter().map(|source| source.nar_size).sum();
    let paths: Vec<StorePath> = adds
        .iter()
        .map(|source| source.address.path().clone())
        .collect();
    trace
        .time_step(chain, Step::SourceAdd, None, store.add_sources(adds))
        .await?;
    crate::added(trace, dir, &paths);
    Ok(sent)
}

/// what adds `input` to the store, if it's an added one.
fn nar_of(input: &Input) -> Option<SourceNar> {
    match input {
        Input::Added {
            address,
            nar_size,
            nar,
            ..
        } => Some(SourceNar {
            address: address.clone(),
            nar_size: *nar_size,
            nar: nar(),
        }),
        Input::Fetched(_) => None,
    }
}

/// a fetch's one output.
fn output(drv: &StoreDerivation) -> &StorePath {
    drv.output(shikumi_action::OUTPUT)
        .expect("a fetch has the one output every action has")
}

#[cfg(test)]
mod tests {
    use super::*;
    use shikumi_derivation::{Derivation, FixedHash, Ingestion, Outputs, Sha256, StoreName};

    fn fetch(name: &str) -> StoreDerivation {
        let drv = Derivation::new(
            StoreName::new(name).unwrap(),
            Outputs::Fixed(FixedHash {
                ingestion: Ingestion::Flat,
                sha256: Sha256::digest(name.as_bytes()),
            }),
            "x86_64-linux",
            "/bin/sh",
        );
        StoreDir::default().synthesize(drv).unwrap()
    }

    // a fetch the store lacks is written as a `.drv` and built, and a run that frees what its
    // builds added has to be told of both: the build names its `.drv` among what it added. a
    // `.drv` the store had already, or one whose output it had, the build didn't make.
    #[test]
    fn a_fetch_the_store_lacks_adds_its_derivation_beside_its_output() {
        let (missing, drv_held, output_held) = (fetch("a"), fetch("b"), fetch("c"));
        let inputs =
            [&missing, &drv_held, &output_held].map(|drv| Input::Fetched(Box::new(drv.clone())));
        let valid = BTreeSet::from([drv_held.path().clone(), output(&output_held).clone()]);
        let adding = adding(&inputs, &valid, &HashMap::new());
        assert_eq!(
            adding,
            BTreeSet::from([
                missing.path().clone(),
                output(&missing).clone(),
                output(&drv_held).clone(),
            ]),
            "the build's added paths for its fetches"
        );
        // the units wait only on what they read: a fetch's output, never its `.drv`.
        assert!(!placing(&inputs, &valid, &HashMap::new()).contains(missing.path()));
    }
}
