//! how a plan's inputs come to be where a build's units read them. a build of derivations reads the
//! store: it adds each source its hold found missing before any unit starts, and has the daemon
//! build each fetch before a unit reads it. a build in the owned sandbox reads disk: it shows each
//! source from its tree, and `homing` downloads each fetch.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::Arc;

use shikumi_derivation::{StoreDerivation, StorePath};
use shikumi_trace::{Chain, Resource, Step, Trace};
use shikumi_transport::{BuildTarget, SourceNar, StoreTransport};
use tokio::sync::{mpsc, watch};

use crate::owned::HeldBy;
use crate::{EngineError, Input, Steps};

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
pub(crate) fn on_disk(inputs: &[Input], owned: bool) -> HashMap<StorePath, HeldBy> {
    inputs
        .iter()
        .enumerate()
        .filter_map(|(at, input)| match input {
            Input::Added {
                address,
                tree: Some(tree),
                ..
            } if owned => {
                let tree = HeldBy::Tree {
                    at: tree.path().to_owned(),
                    input: at,
                };
                Some((address.path().clone(), tree))
            }
            _ => None,
        })
        .collect()
}

/// where a build's units read what they need, which its executor decides, and so what of the plan's
/// inputs the store has to be asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reads {
    /// the store, where a daemon's build reads. everything a unit reads has to be there.
    Store,
    /// disk, where the owned sandbox shows it. only what a program may list has to be in the store.
    Disk,
}

impl Reads {
    /// what of `inputs` has a home to look up beside what the walk found: a download is the
    /// cache's, and what a daemon's build fetches is the store's.
    pub(crate) fn homed(self, inputs: &[Input]) -> Vec<StorePath> {
        match self {
            Self::Store => Vec::new(),
            Self::Disk => fetched(inputs).cloned().collect(),
        }
    }

    /// what the build holds in the store before its units, each once: the sources a program may
    /// `list`, or, where units read from the store, every input, what was `found` there and what
    /// the worktree's generations root.
    pub(crate) fn held<'a>(
        self,
        inputs: &'a [Input],
        listed: &BTreeSet<StorePath>,
        found: impl Iterator<Item = &'a StorePath>,
        rooted: &'a [StorePath],
    ) -> Vec<StorePath> {
        let every: BTreeSet<StorePath> = match self {
            Self::Store => found.chain(held(inputs)).chain(rooted).cloned().collect(),
            Self::Disk => listed.clone(),
        };
        every.into_iter().collect()
    }

    /// how the build brings `drvs`, the fetches it lacks, by what each gives. `first` are those
    /// some unit left to run reads.
    pub(crate) fn fetches(
        self,
        drvs: HashMap<StorePath, StoreDerivation>,
        first: BTreeSet<StorePath>,
    ) -> (Fetches, Placed, Unfetched) {
        let paths = || drvs.keys().cloned();
        match self {
            Self::Store => {
                let (placing, placed) = placings(paths(), None);
                let none = Unfetched {
                    paths: HashSet::new(),
                    landing: mpsc::channel(1).1,
                };
                (Fetches::Built { drvs, placing }, placed, none)
            }
            Self::Disk => {
                // each channel has room for every fetch, so neither side waits for the other.
                let room = drvs.len().max(1);
                let (asking, asks) = mpsc::channel(room);
                let (there, landing) = mpsc::channel(room);
                let (placing, placed) = placings(paths(), Some(asking));
                let unfetched = Unfetched {
                    paths: paths().collect(),
                    landing,
                };
                let downloads = Fetches::Downloaded {
                    drvs,
                    placing,
                    first,
                    asks,
                    there,
                };
                (downloads, placed, unfetched)
            }
        }
    }
}

/// the plan's fetches on their way, beside the units, which wait only for the ones they read.
pub(crate) enum Fetches {
    /// the daemon builds each into the store.
    Built {
        drvs: HashMap<StorePath, StoreDerivation>,
        placing: Placing,
    },
    /// the build downloads each, those in `first` at once and any other as a unit `asks` for it,
    /// and says on `there` that it has it.
    Downloaded {
        drvs: HashMap<StorePath, StoreDerivation>,
        placing: Placing,
        first: BTreeSet<StorePath>,
        asks: mpsc::Receiver<StorePath>,
        there: mpsc::Sender<StorePath>,
    },
}

/// the downloads a unit that reads one isn't ready without, and where the run hears of each.
pub(crate) struct Unfetched {
    pub(crate) paths: HashSet<StorePath>,
    pub(crate) landing: mpsc::Receiver<StorePath>,
}

/// the added inputs another step of the build adds rather than [`add`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Apart<'a> {
    /// those the owned sandbox shows from their trees on disk, added only for what reads them from
    /// the store.
    pub(crate) on_disk: &'a HashMap<StorePath, HeldBy>,
    /// those a program may list, added in the batch before the first compile.
    pub(crate) listed: &'a BTreeSet<StorePath>,
}

impl Apart<'_> {
    pub(crate) fn holds(&self, path: &StorePath) -> bool {
        self.on_disk.contains_key(path) || self.listed.contains(path)
    }
}

/// what each fetch of `inputs` gives.
pub(crate) fn fetched(inputs: &[Input]) -> impl Iterator<Item = &StorePath> {
    inputs.iter().filter_map(|input| match input {
        Input::Fetched(drv) => Some(output(drv)),
        Input::Added { .. } => None,
    })
}

/// each fetch of `inputs` whose output `valid` lacks, by that output.
pub(crate) fn unfetched(
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
) -> HashMap<StorePath, StoreDerivation> {
    inputs
        .iter()
        .filter_map(|input| match input {
            Input::Fetched(drv) if !valid.contains(output(drv)) => {
                Some((output(drv).clone(), (**drv).clone()))
            }
            _ => None,
        })
        .collect()
}

/// every path [`place`] makes for `fetches`: each one's output, and its `.drv` where `valid`, what
/// the build's hold found, lacked it. no unit reads a `.drv`, but the build added it all the same.
pub(crate) fn placing<'a>(
    fetches: impl IntoIterator<Item = &'a StoreDerivation>,
    valid: &BTreeSet<StorePath>,
) -> BTreeSet<StorePath> {
    fetches
        .into_iter()
        .flat_map(|drv| [output(drv), drv.path()])
        .filter(|path| !valid.contains(*path))
        .cloned()
        .collect()
}

/// adds every source of `inputs` the store lacks, by `valid`, what the build's hold found, apart
/// from those `apart` holds, and returns the paths and the NAR bytes it sent. it's one request,
/// before any unit starts, since an add is a write no compiler may run beside.
pub(crate) async fn add<T: StoreTransport>(
    store: &T,
    inputs: &[Input],
    valid: &BTreeSet<StorePath>,
    apart: Apart<'_>,
    mut steps: Steps<'_>,
) -> Result<(Vec<StorePath>, u64), EngineError> {
    let adds: Vec<SourceNar> = inputs
        .iter()
        .filter(|input| match input {
            Input::Added { address, .. } => {
                !valid.contains(address.path()) && !apart.holds(address.path())
            }
            Input::Fetched(_) => false,
        })
        .filter_map(nar_of)
        .collect();
    if adds.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let sent = adds.iter().map(|source| source.nar_size).sum();
    let paths = adds
        .iter()
        .map(|source| source.address.path().clone())
        .collect();
    steps.time(Step::SourceAdd, store.add_sources(adds)).await?;
    Ok((paths, sent))
}

/// adds each of `wanted`, which the store lacks, that `inputs` has as a source, and holds it in
/// `hold`. returns those it added, and those `inputs` doesn't have.
pub(crate) async fn add_wanted<T: StoreTransport>(
    store: &T,
    inputs: &[Input],
    wanted: Vec<StorePath>,
    hold: &T::Hold,
    mut steps: Steps<'_>,
) -> Result<(Vec<StorePath>, Vec<StorePath>), EngineError> {
    let sources: HashMap<&StorePath, &Input> = inputs
        .iter()
        .filter_map(|input| match input {
            Input::Added { address, .. } => Some((address.path(), input)),
            Input::Fetched(_) => None,
        })
        .collect();
    let (adding, missing): (Vec<StorePath>, Vec<StorePath>) = wanted
        .into_iter()
        .partition(|path| sources.contains_key(path));
    if !adding.is_empty() {
        let adds = adding
            .iter()
            .filter_map(|path| nar_of(sources[path]))
            .collect();
        steps.time(Step::SourceAdd, store.add_sources(adds)).await?;
        store.hold(hold, &adding).await?;
    }
    Ok((adding, missing))
}

/// each fetch the build makes, as it's there to read, with what released it. a unit that reads one
/// waits on it. a unit waits for its own inputs alone, so one slow download holds back the units
/// that read it and no others.
pub(crate) struct Placed {
    paths: HashMap<StorePath, watch::Receiver<Option<Chain>>>,
    /// where a unit asks for one, for a build that fetches only what a unit reads.
    asks: Option<mpsc::Sender<StorePath>>,
}

/// the fetching side of [`Placed`]. dropped with a path unsent, as a failed fetch drops it, it
/// tells every unit waiting on that path that it never will be.
pub(crate) struct Placing(HashMap<StorePath, watch::Sender<Option<Chain>>>);

/// both sides for the fetches `paths`, each asked for on `asks` where there's one.
fn placings(
    paths: impl ExactSizeIterator<Item = StorePath>,
    asks: Option<mpsc::Sender<StorePath>>,
) -> (Placing, Placed) {
    let mut sending = HashMap::with_capacity(paths.len());
    let mut waiting = HashMap::with_capacity(paths.len());
    for path in paths {
        let (send, wait) = watch::channel(None);
        sending.insert(path.clone(), send);
        waiting.insert(path, wait);
    }
    (
        Placing(sending),
        Placed {
            paths: waiting,
            asks,
        },
    )
}

impl Placing {
    /// `path`'s side alone, for the fetch that places it to send from its own task.
    pub(crate) fn take(&mut self, path: &StorePath) -> Option<watch::Sender<Option<Chain>>> {
        self.0.remove(path)
    }
}

impl Placed {
    /// waits until each of `inputs` the build fetches is there, and adds what released each to
    /// `chain`. an input the build doesn't fetch was there already.
    pub(crate) async fn wait(
        &self,
        inputs: impl IntoIterator<Item = &StorePath>,
        chain: &mut Chain,
    ) -> Result<(), EngineError> {
        for input in inputs {
            let Some(placed) = self.paths.get(input) else {
                continue;
            };
            let mut placed = placed.clone();
            if let Some(asks) = &self.asks
                && placed.borrow().is_none()
            {
                // the fetching side takes every ask until no unit is left.
                let _ = asks.send(input.clone()).await;
            }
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

/// has the daemon build each of `fetches`, for a build of derivations.
///
/// each is a build of its own, started as soon as there's room for it, so a unit that reads one
/// waits for that one alone. `chain` is what released the hold's answer. each path is sent to
/// `placing` with what released it once the store has it. once all are, `chain` is what released
/// them all.
pub(crate) async fn place<T>(
    store: &Arc<T>,
    fetches: Vec<StoreDerivation>,
    trace: &Arc<Trace>,
    chain: &mut Chain,
    mut placing: Placing,
) -> Result<(), EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
{
    let Some(count) = NonZeroUsize::new(fetches.len()) else {
        return Ok(());
    };
    let missing: Vec<&StoreDerivation> = fetches.iter().collect();
    trace
        .time_step(chain, Step::DrvWrite, None, store.add_derivations(&missing))
        .await?;
    let asked = trace.now();
    // each fetch's task sends its own output's placing.
    let mut jobs: Vec<Option<_>> = fetches
        .into_iter()
        .map(|drv| {
            let sending = placing.take(output(&drv));
            Some((drv, sending))
        })
        .collect();
    let independent = vec![Vec::new(); jobs.len()];
    let room = fetches_at_once(store.operations(), count);
    let built = shikumi_parallel::batch::tasks(room, &independent, |at| {
        let (drv, sending): (StoreDerivation, Option<watch::Sender<Option<Chain>>>) =
            jobs[at].take().expect("each fetch starts once");
        let (store, trace, mut chain) = (Arc::clone(store), Arc::clone(trace), chain.clone());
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
    chain.join_all(&built);
    Ok(())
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
pub(crate) fn nar_of(input: &Input) -> Option<SourceNar> {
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

    use shikumi_derivation::{
        Derivation, FixedHash, Ingestion, Outputs, Sha256, StoreDir, StoreName,
    };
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
        let fetches = unfetched(&inputs, &valid);
        let adding = placing(fetches.values(), &valid);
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
        assert!(!fetches.contains_key(missing.path()));
    }

    fn added(name: &str) -> Input {
        let nar = shikumi_derivation::NarNode::regular(false, name.as_bytes().to_vec())
            .to_nar()
            .unwrap();
        let address = StoreDir::default()
            .source_address(
                &StoreName::new(name).unwrap(),
                nar.hash,
                shikumi_derivation::References::default(),
            )
            .unwrap();
        let bytes: Arc<[u8]> = nar.bytes.into();
        Input::Added {
            address,
            nar_size: bytes.len() as u64,
            nar: Arc::new(move || Box::new(std::io::Cursor::new(bytes.clone()))),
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
    // units' outputs, and nothing adds it twice. one the store has goes in neither.
    #[test]
    fn a_listed_input_is_added_by_the_batch_alone() {
        let inputs = [added("listed"), added("plain"), added("held")];
        let valid = BTreeSet::from([path_of(&inputs[2])]);
        let on_disk = HashMap::new();
        let listed = BTreeSet::from([path_of(&inputs[0]), path_of(&inputs[2])]);
        let apart = Apart {
            on_disk: &on_disk,
            listed: &listed,
        };
        let store = MemoryStore::default();
        let trace = Trace::start();
        let (added, _) = runtime()
            .block_on(add(
                &store,
                &inputs,
                &valid,
                apart,
                Steps::new(&trace, &mut Chain::start()),
            ))
            .unwrap();
        assert_eq!(
            added,
            [path_of(&inputs[1])],
            "what's added before the batch"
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
        let paths: Vec<StorePath> = fetches.iter().map(|drv| output(drv).clone()).collect();
        let (sending, placed) = placings(paths.into_iter(), None);
        runtime().block_on(async {
            let mut chain = Chain::start();
            let placed_all = place(store, fetches.to_vec(), trace, &mut chain, sending);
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
