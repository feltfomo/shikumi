//! the closures of the paths units read. each path's references are asked of the store once,
//! whoever needs them first, and kept; a unit's closure is walked from its inputs over them when
//! it starts. what that costs is in docs/explanation/architecture.md, under Scale.
//!
//! a path no unit has asked about yet is claimed by the first unit to reach it, and a unit that
//! reaches a claimed path waits for that answer rather than asking again. nothing is locked while
//! the store answers, and units walking the table share it, so one unit's closure never waits for
//! another's.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use shikumi_derivation::StorePath;
use shikumi_trace::{Chain, SpanId, Step, Trace, UnitName};
use shikumi_transport::StoreTransport;
use tokio::sync::watch;

use crate::EngineError;

#[derive(Debug, Default)]
pub(crate) struct Closures {
    paths: RwLock<HashMap<StorePath, Known>>,
}

#[derive(Debug)]
enum Known {
    /// the path's references, without itself.
    References(Arc<[StorePath]>),
    /// a unit is asking the store for it. the sender sends once the answer is in, and is dropped
    /// unsent if the asking failed or was cancelled, which hands the path to whoever comes next.
    Asking(watch::Receiver<Option<SpanId>>),
}

/// where a path stands for a unit learning its inputs.
enum Found {
    Known(Arc<[StorePath]>),
    Waiting(watch::Receiver<Option<SpanId>>),
    Unclaimed,
}

/// one round of a unit's learning: the references to look at next, the paths another unit is
/// asking about, and those no one has claimed.
#[derive(Default)]
struct Sorted {
    next: Vec<StorePath>,
    waiting: Vec<(StorePath, watch::Receiver<Option<SpanId>>)>,
    unclaimed: Vec<StorePath>,
}

impl Sorted {
    fn take(&mut self, path: StorePath, at: Found, seen: &mut HashSet<StorePath>) {
        match at {
            Found::Known(references) => {
                if seen.insert(path) {
                    self.next.extend(references.iter().cloned());
                }
            }
            Found::Waiting(answered) => self.waiting.push((path, answered)),
            Found::Unclaimed => self.unclaimed.push(path),
        }
    }
}

impl Known {
    fn found(known: Option<&Self>) -> Found {
        match known {
            Some(Self::References(references)) => Found::Known(references.clone()),
            // its asker is still at it.
            Some(Self::Asking(answered)) if answered.has_changed().is_ok() => {
                Found::Waiting(answered.clone())
            }
            // never asked about, or its asker gave up.
            _ => Found::Unclaimed,
        }
    }
}

impl Closures {
    /// records the references of a path this engine produced, which the store needn't be asked.
    pub(crate) fn insert(&self, path: StorePath, references: &BTreeSet<StorePath>) {
        let references = references.iter().filter(|r| **r != path).cloned().collect();
        self.write().insert(path, Known::References(references));
    }

    fn read(&self) -> RwLockReadGuard<'_, HashMap<StorePath, Known>> {
        self.paths.read().expect("no panic holds the closures")
    }

    fn write(&self) -> RwLockWriteGuard<'_, HashMap<StorePath, Known>> {
        self.paths.write().expect("no panic holds the closures")
    }

    /// every path `inputs` refer to, themselves included, asking the store only about paths no
    /// unit has asked about before. most units find every path under their inputs known, since
    /// an earlier unit read it or the engine made it, so the table is walked first and the store
    /// asked only when the walk comes on a path it doesn't know.
    pub(crate) async fn of<T: StoreTransport>(
        &self,
        store: &T,
        inputs: &BTreeSet<StorePath>,
        trace: &Trace,
        unit: &UnitName,
        chain: &mut Chain,
    ) -> Result<Arc<BTreeSet<StorePath>>, EngineError> {
        if let Some(closure) = self.walk(inputs) {
            return Ok(Arc::new(closure));
        }
        self.learn(store, inputs, trace, unit, chain).await?;
        let closure = self
            .walk(inputs)
            .expect("every path under a unit's inputs is known before its closure is made");
        Ok(Arc::new(closure))
    }

    /// every path `inputs` refer to, themselves included, or `None` if the table doesn't know
    /// one of them yet. a path is copied once, into the closure.
    fn walk(&self, inputs: &BTreeSet<StorePath>) -> Option<BTreeSet<StorePath>> {
        let paths = self.read();
        let mut seen: HashSet<&StorePath> = HashSet::with_capacity(inputs.len());
        // a walk, not recursion, since a store's reference chains can be thousands deep.
        let mut stack: Vec<&StorePath> = inputs.iter().collect();
        while let Some(at) = stack.pop() {
            if !seen.insert(at) {
                continue;
            }
            let Some(Known::References(references)) = paths.get(at) else {
                return None;
            };
            stack.extend(references.iter());
        }
        Some(seen.into_iter().cloned().collect())
    }

    /// makes sure the references of every path under `inputs` are known. a path another unit
    /// is asking about is waited for, and its query's span joins `chain`, beside this unit's own.
    async fn learn<T: StoreTransport>(
        &self,
        store: &T,
        inputs: &BTreeSet<StorePath>,
        trace: &Trace,
        unit: &UnitName,
        chain: &mut Chain,
    ) -> Result<(), EngineError> {
        let mut seen: HashSet<StorePath> = HashSet::new();
        let mut frontier: Vec<StorePath> = inputs.iter().cloned().collect();
        while !frontier.is_empty() {
            let asking = watch::channel(None);
            let mut sorted = Sorted::default();
            // a round follows every reference it already knows before it asks about the rest, so
            // a chain of known paths, such as nodes naming nodes, costs no query of its own.
            {
                let paths = self.read();
                while let Some(path) = frontier.pop() {
                    match Known::found(paths.get(&path)) {
                        Found::Known(references) => {
                            if seen.insert(path) {
                                frontier.extend(references.iter().cloned());
                            }
                        }
                        at => sorted.take(path, at, &mut seen),
                    }
                }
            }
            // claiming takes the table to write, so each path is looked at again there: another
            // unit may have claimed or answered it since the read.
            let mut mine = Vec::new();
            if !sorted.unclaimed.is_empty() {
                let mut paths = self.write();
                for path in std::mem::take(&mut sorted.unclaimed) {
                    match Known::found(paths.get(&path)) {
                        Found::Unclaimed => {
                            paths.insert(path.clone(), Known::Asking(asking.1.clone()));
                            mine.push(path);
                        }
                        at => sorted.take(path, at, &mut seen),
                    }
                }
            }
            let Sorted { next, waiting, .. } = sorted;
            // the queries this round makes, and the ones it waits for, release the next round
            // together, so each is released by what this round started from.
            let from = chain.clone();
            if !mine.is_empty() {
                let (infos, span) = trace
                    .time_async(
                        Step::ValidityQuery,
                        Some(unit),
                        from.released(),
                        store.query_path_info(&mine),
                    )
                    .await;
                let infos = infos?;
                chain.wait_for(span);
                let mut paths = self.write();
                for info in infos {
                    let references = info
                        .references
                        .into_iter()
                        .filter(|r| *r != info.path)
                        .collect();
                    paths.insert(info.path, Known::References(references));
                }
                drop(paths);
                // every waiter on these paths finds them known now.
                let _ = asking.0.send(Some(span));
                frontier.extend(mine);
            }
            for (path, mut answered) in waiting {
                // an error means the asker gave up; the path is looked at again either way.
                if let Ok(answer) = answered.wait_for(Option::is_some).await
                    && let Some(span) = *answer
                {
                    chain.wait_for(span);
                }
                frontier.push(path);
            }
            frontier.extend(next.into_iter().filter(|path| !seen.contains(path)));
        }
        Ok(())
    }

    /// the store paths the table keeps, counted with repeats, as a test measures what it holds.
    #[cfg(test)]
    fn held(&self) -> usize {
        self.read()
            .values()
            .map(|known| match known {
                Known::References(references) => references.len(),
                Known::Asking(_) => 0,
            })
            .sum()
    }

    /// the table as a unit reading it holds it, for a test to hold from another thread.
    #[cfg(test)]
    fn reading(&self) -> RwLockReadGuard<'_, HashMap<StorePath, Known>> {
        self.read()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use shikumi_transport::{MemoryStore, Operation};

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    // units reading disjoint paths never wait for each other's answers: one unit's question to
    // the store held part way must not keep another, asking about a different path, from its own.
    #[test]
    fn a_unit_asking_about_other_paths_doesnt_wait_for_another_s_answer() {
        let store = MemoryStore::default();
        let (x, y) = (path("x"), path("y"));
        store.insert(x.clone(), BTreeSet::new(), b"x".to_vec());
        store.insert(y.clone(), BTreeSet::new(), b"y".to_vec());
        let closures = Closures::default();
        let trace = Trace::start();
        let (a, b) = (UnitName::new("a").unwrap(), UnitName::new("b").unwrap());
        let paused = store.pause(Operation::QueryPathInfo);
        let (only_x, only_y) = (BTreeSet::from([x.clone()]), BTreeSet::from([y.clone()]));
        let (mut chain_a, mut chain_b) = (Chain::start(), Chain::start());
        shikumi_testing::runtime().block_on(async {
            let first = closures.of(&store, &only_x, &trace, &a, &mut chain_a);
            let second = async {
                paused.entered.notified().await;
                let answered = tokio::time::timeout(
                    Duration::from_secs(10),
                    closures.of(&store, &only_y, &trace, &b, &mut chain_b),
                )
                .await;
                paused.release.notify_one();
                answered
            };
            let (first, second) = tokio::join!(first, second);
            assert_eq!(*first.unwrap(), BTreeSet::from([x.clone()]));
            let second = second.expect("a unit asking about y waited for another's answer about x");
            assert_eq!(*second.unwrap(), BTreeSet::from([y.clone()]));
        });
    }

    // the same path asked about by units starting together goes to the store once.
    #[test]
    fn units_needing_one_path_at_once_ask_the_store_once() {
        let store = MemoryStore::default();
        let (top, below) = (path("top"), path("below"));
        store.insert(below.clone(), BTreeSet::new(), b"below".to_vec());
        store.insert(
            top.clone(),
            BTreeSet::from([below.clone()]),
            b"top".to_vec(),
        );
        store.delay(Operation::QueryPathInfo, Duration::from_millis(20));
        let closures = Closures::default();
        let trace = Trace::start();
        let names: Vec<UnitName> = (0..8)
            .map(|i| UnitName::new(format!("u{i}")).unwrap())
            .collect();
        let inputs = BTreeSet::from([top.clone()]);
        let mut chains: Vec<Chain> = names.iter().map(|_| Chain::start()).collect();
        shikumi_testing::runtime().block_on(async {
            let asking = names
                .iter()
                .zip(chains.iter_mut())
                .map(|(name, chain)| closures.of(&store, &inputs, &trace, name, chain));
            for closure in futures_join(asking).await {
                assert_eq!(
                    *closure.unwrap(),
                    BTreeSet::from([top.clone(), below.clone()])
                );
            }
        });
        // one question for `top`, and one for what it refers to.
        assert_eq!(store.calls(Operation::QueryPathInfo), 2);
    }

    // what the engine made names what it refers to, as a node names the libraries below its
    // own: a closure that runs through a chain of such known paths to ones the store has to be
    // asked about asks once, not once for each known path along the way.
    #[test]
    fn a_chain_of_known_paths_costs_one_question_for_what_it_reaches() {
        const DEPTH: usize = 20;
        let store = MemoryStore::default();
        let closures = Closures::default();
        let mut expected = BTreeSet::new();
        let mut below: Option<StorePath> = None;
        for i in 0..DEPTH {
            let leaf = path(&format!("leaf{i}"));
            store.insert(leaf.clone(), BTreeSet::new(), b"leaf".to_vec());
            let node = path(&format!("node{i}"));
            let references: BTreeSet<StorePath> = [Some(leaf.clone()), below.take()]
                .into_iter()
                .flatten()
                .collect();
            closures.insert(node.clone(), &references);
            expected.extend([leaf, node.clone()]);
            below = Some(node);
        }
        let inputs = BTreeSet::from([below.unwrap()]);
        let closure = shikumi_testing::runtime().block_on(closures.of(
            &store,
            &inputs,
            &Trace::start(),
            &UnitName::new("u").unwrap(),
            &mut Chain::start(),
        ));
        assert_eq!(*closure.unwrap(), expected);
        assert_eq!(store.calls(Operation::QueryPathInfo), 1);
    }

    // a store's reference chains run thousands deep. what the table keeps has to grow with the
    // paths and references it knows, not with each path's whole closure kept again per path,
    // which is the square of a chain's depth.
    #[test]
    fn a_deep_chain_keeps_memory_linear_in_its_paths() {
        const DEPTH: usize = 300;
        let store = MemoryStore::default();
        let chain: Vec<StorePath> = (0..DEPTH).map(|i| path(&format!("p{i}"))).collect();
        for (i, at) in chain.iter().enumerate() {
            let references = chain[..i].last().cloned().into_iter().collect();
            store.insert(at.clone(), references, at.to_string().into_bytes());
        }
        let closures = Closures::default();
        let trace = Trace::start();
        let unit = UnitName::new("top").unwrap();
        let top = BTreeSet::from([chain[DEPTH - 1].clone()]);
        let closure = shikumi_testing::runtime()
            .block_on(closures.of(&store, &top, &trace, &unit, &mut Chain::start()))
            .unwrap();
        assert_eq!(closure.len(), DEPTH);
        let held = closures.held();
        assert!(
            held <= 3 * DEPTH,
            "the table holds {held} paths for a chain of {DEPTH}"
        );
    }

    // one unit making its closure mustn't keep another from making its own: a unit holding the
    // table while it reads it, here held from another thread, leaves a second unit free to read.
    #[test]
    fn a_unit_making_its_closure_doesnt_wait_for_another_s() {
        let store = MemoryStore::default();
        let (x, y) = (path("x"), path("y"));
        store.insert(x.clone(), BTreeSet::new(), b"x".to_vec());
        store.insert(y.clone(), BTreeSet::from([x.clone()]), b"y".to_vec());
        let closures = Arc::new(Closures::default());
        let trace = Arc::new(Trace::start());
        let inputs = BTreeSet::from([y.clone()]);
        let unit = UnitName::new("a").unwrap();
        shikumi_testing::runtime()
            .block_on(closures.of(&store, &inputs, &trace, &unit, &mut Chain::start()))
            .unwrap();
        let store = Arc::new(store);
        let reading = closures.reading();
        let (done, answer) = std::sync::mpsc::channel();
        let second = {
            let (closures, store, trace) = (closures.clone(), store.clone(), trace.clone());
            std::thread::spawn(move || {
                let unit = UnitName::new("b").unwrap();
                let made = shikumi_testing::runtime()
                    .block_on(closures.of(
                        store.as_ref(),
                        &inputs,
                        &trace,
                        &unit,
                        &mut Chain::start(),
                    ))
                    .unwrap();
                done.send(made.len()).unwrap();
            })
        };
        let answered = answer.recv_timeout(Duration::from_secs(5));
        drop(reading);
        second.join().unwrap();
        assert_eq!(
            answered.expect("a unit's closure waited for another unit reading the table"),
            2
        );
    }

    /// polls every future to its end on this task.
    async fn futures_join<F: Future>(futures: impl Iterator<Item = F>) -> Vec<F::Output> {
        let mut futures: Vec<_> = futures.map(Box::pin).collect();
        let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            let mut pending = false;
            for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
                if output.is_none() {
                    match future.as_mut().poll(cx) {
                        std::task::Poll::Ready(value) => *output = Some(value),
                        std::task::Poll::Pending => pending = true,
                    }
                }
            }
            if pending {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
        outputs.into_iter().map(Option::unwrap).collect()
    }
}
