//! a plan's inputs into the store. the ones a build's hold found missing are added or built
//! before any unit reads them, so every unit finds what it reads valid and held.

use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_derivation::{StoreDerivation, StoreDir, StorePath};
use shikumi_trace::{Chain, Resource, Step, Trace};
use shikumi_transport::{BuildTarget, SourceNar, StoreTransport};
use tokio::sync::watch;

use crate::{EngineError, Input};

/// what a hold has to cover for `inputs`. that's each added path, and each fetched derivation with
/// its output, so whichever connection or process adds or builds one, it stays held.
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
/// disk rather than the store, by path. a build of derivations has none.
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

/// the added inputs another step of the build adds rather than [`place`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Apart<'a> {
    /// those the owned sandbox shows from their trees on disk, added before any unit runs.
    pub(crate) on_disk: &'a HashMap<StorePath, PathBuf>,
    /// those a program may list, added in the batch before the first compile.
    pub(crate) listed: &'a BTreeSet<StorePath>,
}

impl Apart<'_> {
    fn holds(&self, path: &StorePath) -> bool {
        self.on_disk.contains_key(path) || self.listed.contains(path)
    }
}

/// the paths [`place`] adds or builds for `inputs`, by `valid`, what the build's hold found. that's
/// each added path the store lacks, and each fetched derivation's output it lacks, apart from
/// those `apart` holds.
pub(crate) fn placing(
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    apart: Apart<'_>,
) -> BTreeSet<StorePath> {
    inputs
        .iter()
        .map(|input| match input {
            Input::Added { address, .. } => address.path(),
            Input::Fetched(drv) => output(drv),
        })
        .filter(|path| !valid.contains(*path) && !apart.holds(path))
        .cloned()
        .collect()
}

/// every path [`place`] makes for `inputs`, by `valid`, what the build's hold found. that's what
/// [`placing`] names, and each fetched derivation's `.drv` it writes that the store lacked. no unit
/// reads a `.drv`, but the build added it all the same.
pub(crate) fn adding(
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    apart: Apart<'_>,
) -> BTreeSet<StorePath> {
    let mut adding = placing(inputs, valid, apart);
    adding.extend(inputs.iter().filter_map(|input| match input {
        Input::Fetched(drv) if !valid.contains(output(drv)) && !valid.contains(drv.path()) => {
            Some(drv.path().clone())
        }
        _ => None,
    }));
    adding
}

/// each path [`place`] adds or builds, as the store comes to have it, with what released it. a
/// unit that reads one waits on it. a unit waits for its own inputs alone, so one slow download
/// holds back the units that read it and no others.
pub(crate) struct Placed(HashMap<StorePath, watch::Receiver<Option<Chain>>>);

/// [`place`]'s side of [`Placed`]. dropped with a path unsent, as a failed placing drops it, it
/// tells every unit waiting on that path that it never will be.
pub(crate) struct Placing(HashMap<StorePath, watch::Sender<Option<Chain>>>);

/// both sides for `paths`, what [`placing`] names.
pub(crate) fn placings(paths: BTreeSet<StorePath>) -> (Placing, Placed) {
    let mut sending = HashMap::with_capacity(paths.len());
    let mut waiting = HashMap::with_capacity(paths.len());
    for path in paths {
        let (send, wait) = watch::channel(None);
        sending.insert(path.clone(), send);
        waiting.insert(path, wait);
    }
    (Placing(sending), Placed(waiting))
}

impl Placing {
    fn placed(&self, path: &StorePath, chain: &Chain) {
        if let Some(send) = self.0.get(path) {
            send.send_replace(Some(chain.clone()));
        }
    }

    /// `path`'s side alone, for the fetch that places it to send from its own task.
    fn take(&mut self, path: &StorePath) -> Option<watch::Sender<Option<Chain>>> {
        self.0.remove(path)
    }
}

impl Placed {
    /// waits until the store has each of `inputs` the build places, and adds what released each
    /// to `chain`. an input the build doesn't place, the store had already.
    pub(crate) async fn wait(
        &self,
        inputs: impl IntoIterator<Item = &StorePath>,
        chain: &mut Chain,
    ) -> Result<(), EngineError> {
        for input in inputs {
            let Some(placed) = self.0.get(input) else {
                continue;
            };
            let mut placed = placed.clone();
            let placed = placed.wait_for(Option::is_some).await.map_err(|_| {
                EngineError::Plan("the build's inputs were never placed".to_owned())
            })?;
            chain.join(placed.as_ref().expect("waited for until placed"));
        }
        Ok(())
    }
}

/// how many fetches build at once. it's half the store's operations, rounded up, and never more
/// than there are fetches. each fetch holds an operation for its whole download, and the units'
/// own operations need the rest.
fn fetches_at_once(operations: Option<NonZeroUsize>, fetches: NonZeroUsize) -> NonZeroUsize {
    operations.map_or(fetches, |operations| {
        NonZeroUsize::new(operations.get().div_ceil(2))
            .expect("half of at least one, rounded up, is at least one")
            .min(fetches)
    })
}

/// adds every input the store lacks, by `valid`, what the build's hold found, apart from those
/// `apart` holds. beside that, since neither reads the other, it builds every fetch whose output
/// the store lacks. returns the NAR bytes the adds sent.
///
/// each fetch is a build of its own, started as soon as there's room for it, so a unit that reads
/// one fetch waits for that one alone. `chain` is what released the hold's answer. each path is
/// sent to `placing` with what released it once the store has it. once all are, `chain` is what
/// released them all.
pub(crate) async fn place<T>(
    store: &Arc<T>,
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    apart: Apart<'_>,
    trace: &Arc<Trace>,
    chain: &mut Chain,
    mut placing: Placing,
) -> Result<u64, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
{
    let mut adds = Vec::new();
    let mut sent = 0;
    let mut missing: Vec<&StoreDerivation> = Vec::new();
    for input in inputs {
        match input {
            Input::Added { address, .. } => {
                if !valid.contains(address.path()) && !apart.holds(address.path()) {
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
    // each fetch's task sends its own output's placing, so it's split from the adds' here.
    let mut fetching_jobs: Vec<(StoreDerivation, Option<watch::Sender<Option<Chain>>>)> = missing
        .iter()
        .map(|drv| ((*drv).clone(), placing.take(output(drv))))
        .collect();
    let (mut added, mut fetched) = (chain.clone(), chain.clone());
    let adding = async {
        if !adds.is_empty() {
            let paths: Vec<StorePath> = adds
                .iter()
                .map(|source| source.address.path().clone())
                .collect();
            trace
                .time_step(&mut added, Step::SourceAdd, None, store.add_sources(adds))
                .await?;
            for path in &paths {
                placing.placed(path, &added);
            }
        }
        Ok::<_, EngineError>(())
    };
    let fetching = async {
        let Some(fetches) = NonZeroUsize::new(missing.len()) else {
            return Ok(());
        };
        trace
            .time_step(
                &mut fetched,
                Step::DrvWrite,
                None,
                store.add_derivations(&missing),
            )
            .await?;
        let asked = trace.now();
        let mut jobs: Vec<Option<_>> = fetching_jobs.drain(..).map(Some).collect();
        let independent = vec![Vec::new(); jobs.len()];
        let room = fetches_at_once(store.operations(), fetches);
        let built = shikumi_parallel::batch::tasks(room, &independent, |at| {
            let (drv, sending): (StoreDerivation, Option<watch::Sender<Option<Chain>>>) =
                jobs[at].take().expect("each fetch starts once");
            let (store, trace, mut chain) = (Arc::clone(store), Arc::clone(trace), fetched.clone());
            async move {
                // a fetch starts once there's room among the store's connections for it to hold.
                chain.queued(Resource::Connection, asked, trace.now());
                let target = BuildTarget {
                    derivation: drv.path().clone(),
                    outputs: BTreeSet::from([shikumi_action::output().clone()]),
                };
                // a download, which uses no cores. the daemon's `max-jobs` paces its builds.
                trace
                    .time_step(&mut chain, Step::Build, None, store.build(&[target], None))
                    .await?;
                // the units reading this fetch go now, whatever the others' downloads take.
                if let Some(sending) = sending {
                    sending.send_replace(Some(chain.clone()));
                }
                Ok::<_, shikumi_transport::TransportError>(chain)
            }
        })
        .await?;
        fetched.join_all(&built);
        Ok::<_, EngineError>(())
    };
    tokio::try_join!(adding, fetching)?;
    *chain = added;
    chain.join(&fetched);
    Ok(sent)
}

/// adds the inputs at `shown`, by their place in `inputs`, and returns the NAR bytes it sent.
/// they're the added inputs the owned sandbox shows its units from disk that the build's hold
/// found missing.
///
/// an output can name one, as a test executable names its package through `CARGO_MANIFEST_DIR`,
/// and a program run right after the build reads it in the store. so the build adds them in one
/// request before any unit runs, as a step of its own. what it sends follows the edit, not what
/// the build makes.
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

/// what adds each input at `listed`, by its place in `inputs`, that `valid`, what the build's hold
/// found, says the store lacks. they're the sources a program may list, which the batch before the
/// first compile adds beside the listed units' outputs.
pub(crate) fn listed_sources(
    inputs: &[Input],
    listed: &[usize],
    valid: &BTreeSet<StorePath>,
) -> Vec<SourceNar> {
    listed
        .iter()
        .map(|&at| &inputs[at])
        .filter(|input| match input {
            Input::Added { address, .. } => !valid.contains(address.path()),
            Input::Fetched(_) => false,
        })
        .filter_map(nar_of)
        .collect()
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
    use std::time::Duration;

    use shikumi_derivation::{Derivation, FixedHash, Ingestion, Outputs, Sha256, StoreName};
    use shikumi_transport::{MemoryStore, Operation};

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
    // builds added has to be told of both, so the build names its `.drv` among what it added. a
    // `.drv` the store had already, or one whose output it had, the build didn't make.
    #[test]
    fn a_fetch_the_store_lacks_adds_its_derivation_beside_its_output() {
        let (missing, drv_held, output_held) = (fetch("a"), fetch("b"), fetch("c"));
        let inputs =
            [&missing, &drv_held, &output_held].map(|drv| Input::Fetched(Box::new(drv.clone())));
        let valid = BTreeSet::from([drv_held.path().clone(), output(&output_held).clone()]);
        let (on_disk, listed) = (HashMap::new(), BTreeSet::new());
        let apart = Apart {
            on_disk: &on_disk,
            listed: &listed,
        };
        let adding = adding(&inputs, &valid, apart);
        assert_eq!(
            adding,
            BTreeSet::from([
                missing.path().clone(),
                output(&missing).clone(),
                output(&drv_held).clone(),
            ]),
            "the build's added paths for its fetches"
        );
        // the units wait only on what they read, a fetch's output, never its `.drv`.
        assert!(!placing(&inputs, &valid, apart).contains(missing.path()));
    }

    fn added(name: &str) -> Input {
        let bytes = name.as_bytes().to_vec();
        let address = StoreDir::default()
            .source_address(
                &StoreName::new(name).unwrap(),
                Sha256::digest(&bytes),
                shikumi_derivation::References::default(),
            )
            .unwrap();
        Input::Added {
            address,
            nar_size: 1,
            nar: Arc::new(move || {
                let bytes = bytes.clone();
                shikumi_transport::produced(move |out| out.write_all(&bytes))
            }),
            tree: None,
        }
    }

    fn path_of(input: &Input) -> StorePath {
        match input {
            Input::Added { address, .. } => address.path().clone(),
            Input::Fetched(drv) => output(drv).clone(),
        }
    }

    // a source a program may list goes in the batch before the first compile, with the listed
    // units' outputs, never in the hold's placing beside the units. the store has it before any
    // compile starts, and nothing adds it twice. one the store has goes in neither.
    #[test]
    fn a_listed_input_is_added_by_the_batch_and_not_beside_the_units() {
        let inputs = [added("listed"), added("plain"), added("held")];
        let valid = BTreeSet::from([path_of(&inputs[2])]);
        let on_disk = HashMap::new();
        let listed = BTreeSet::from([path_of(&inputs[0]), path_of(&inputs[2])]);
        let apart = Apart {
            on_disk: &on_disk,
            listed: &listed,
        };
        assert_eq!(
            placing(&inputs, &valid, apart),
            BTreeSet::from([path_of(&inputs[1])]),
            "what the hold's placing adds beside the units"
        );
        let batch: Vec<StorePath> = listed_sources(&inputs, &[0, 2], &valid)
            .iter()
            .map(|source| source.address.path().clone())
            .collect();
        assert_eq!(batch, [path_of(&inputs[0])], "what the batch adds");
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    /// places `fetches`, none of which `store` has, with `checking` beside it, and fails if the
    /// placing does.
    fn placing_beside(
        store: &Arc<MemoryStore>,
        fetches: &[StoreDerivation],
        trace: &Arc<Trace>,
        checking: impl FnOnce(Placed) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>,
    ) {
        let inputs: Vec<Input> = fetches
            .iter()
            .map(|drv| Input::Fetched(Box::new(drv.clone())))
            .collect();
        let (valid, on_disk, listed) = (BTreeSet::new(), HashMap::new(), BTreeSet::new());
        let apart = Apart {
            on_disk: &on_disk,
            listed: &listed,
        };
        let paths = placing(&inputs, &valid, apart);
        let (sending, placed) = placings(paths);
        runtime().block_on(async {
            let mut chain = Chain::start();
            let placed_all = place(store, &inputs, &valid, apart, trace, &mut chain, sending);
            let (placed_all, ()) = tokio::join!(placed_all, checking(placed));
            placed_all.unwrap();
        });
    }

    // a cold build downloads every crate its plan names. each unit waits for its own fetch alone,
    // never for the last download to land. what released it names that fetch's build, so a
    // trace's reader sees which download it waited on.
    #[test]
    fn a_unit_waits_for_the_fetch_it_reads_and_no_other() {
        let store = Arc::new(MemoryStore::default());
        let fetches = [fetch("slow"), fetch("b"), fetch("c")];
        // the first fetch's build is the first build the store is asked for, and it's held.
        let held = store.pause(Operation::Build);
        let (outputs, checked) = (
            fetches.clone().map(|drv| output(&drv).clone()),
            store.clone(),
        );
        let trace = Arc::new(Trace::start());
        let released = Arc::new(std::sync::Mutex::new(Vec::new()));
        let waited = released.clone();
        placing_beside(&store, &fetches, &trace, |placed| {
            Box::pin(async move {
                held.entered.notified().await;
                for landed in &outputs[1..] {
                    let mut chain = Chain::start();
                    // a wait on the held fetch would never end. the guard is far past any load.
                    tokio::time::timeout(
                        Duration::from_secs(30),
                        placed.wait([landed], &mut chain),
                    )
                    .await
                    .expect("a unit reading a fetch that landed waited on the held one")
                    .unwrap();
                    waited.lock().unwrap().push(chain);
                }
                assert!(!checked.holds(&outputs[0]), "the held fetch landed");
                held.release.notify_one();
                tokio::time::timeout(
                    Duration::from_secs(2),
                    placed.wait([&outputs[0]], &mut Chain::start()),
                )
                .await
                .expect("the held fetch never placed once let go")
                .unwrap();
            })
        });
        assert_eq!(store.calls(Operation::Build), 3, "a build request each");
        let spans = trace.finish().unwrap().spans;
        let builds: Vec<Vec<usize>> = released
            .lock()
            .unwrap()
            .iter()
            .map(|chain| {
                chain
                    .released()
                    .iter()
                    .filter_map(|release| match release {
                        shikumi_trace::Release::After { span }
                            if spans[span.index()].step() == Step::Build =>
                        {
                            Some(span.index())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        assert!(
            builds.iter().all(|spans| spans.len() == 1) && builds[0] != builds[1],
            "a unit's release doesn't name the one fetch it waited on: {builds:?}"
        );
    }

    // each fetch holds one of the store's operations for its whole download, so the fetches take
    // half of them at most, rounded up, and the units' own queries and adds keep the rest.
    #[test]
    fn fetches_hold_at_most_half_the_store_s_operations() {
        let store = Arc::new(MemoryStore::default());
        store.bound_operations(NonZeroUsize::new(2).unwrap());
        let fetches = [fetch("a"), fetch("b"), fetch("c")];
        let held = store.pause(Operation::Build);
        let checked = store.clone();
        placing_beside(&store, &fetches, &Arc::new(Trace::start()), |_| {
            Box::pin(async move {
                held.entered.notified().await;
                for _ in 0..64 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    checked.calls(Operation::Build),
                    1,
                    "a second fetch started beside the first on a store of two operations"
                );
                held.release.notify_one();
            })
        });
        assert_eq!(store.calls(Operation::Build), 3);
        let at_once = |operations, fetches| {
            fetches_at_once(
                NonZeroUsize::new(operations),
                NonZeroUsize::new(fetches).unwrap(),
            )
            .get()
        };
        assert_eq!(
            [
                at_once(16, 550),
                at_once(5, 550),
                at_once(16, 3),
                at_once(0, 7)
            ],
            [8, 3, 3, 7]
        );
    }
}
