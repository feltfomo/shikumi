//! the closures of the paths units read, as docs/architecture/execution.md, under "References and
//! closures", describes them. a unit's closure is the union of its inputs' kept closures, so the
//! paths under an input many units share, such as a toolchain, are walked once rather than once a
//! unit. docs/architecture/scale.md, under Closures, says what that costs.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

use shikumi_derivation::StorePath;
use shikumi_trace::{Chain, SpanId, Step, Trace, UnitName};
use shikumi_transport::StoreTransport;
use tokio::sync::watch;

use crate::EngineError;

/// a path the table has seen, by the order it first saw it. a closure holds these rather than
/// the paths, so a unit's closure copies four bytes a path where a path's name would be an
/// allocation.
type Id = u32;

/// the paths the table has named, by id, in chunks of [`CHUNK`]. a closure holds the chunks as
/// they were when it was made, so it reads its paths' names without the table's lock. an id is
/// named before it's handed out, so the chunks a closure holds name every id in it.
#[derive(Clone, Default)]
struct Names(Arc<[Arc<[OnceLock<StorePath>]>]>);

const CHUNK: usize = 1024;

impl Names {
    fn get(&self, id: Id) -> &StorePath {
        let id = id as usize;
        self.0[id / CHUNK][id % CHUNK]
            .get()
            .expect("an id is named before anything holds it")
    }

    fn cmp(&self, a: Id, b: Id) -> Ordering {
        if a == b {
            Ordering::Equal
        } else {
            self.get(a).cmp(self.get(b))
        }
    }

    /// names `path` as id `id`, the next one.
    fn push(&mut self, id: usize, path: StorePath) {
        if id / CHUNK == self.0.len() {
            // a new chunk copies the list of chunks, not their names, once every `CHUNK` paths.
            let chunk: Arc<[OnceLock<StorePath>]> = (0..CHUNK).map(|_| OnceLock::new()).collect();
            self.0 = self.0.iter().cloned().chain([chunk]).collect();
        }
        self.0[id / CHUNK][id % CHUNK]
            .set(path)
            .expect("an id is named once");
    }
}

impl fmt::Debug for Names {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Names({} chunks)", self.0.len())
    }
}

/// the paths of a closure, in the order of their names, as a `BTreeSet` of them would list them.
/// a unit whose inputs' closures all fall under one of them is handed that one, shared.
#[derive(Default)]
pub(crate) struct Closure {
    ids: Box<[Id]>,
    names: Names,
}

impl Closure {
    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = &StorePath> {
        self.ids.iter().map(|id| self.names.get(*id))
    }

    pub(crate) fn contains(&self, path: &StorePath) -> bool {
        self.ids
            .binary_search_by(|id| self.names.get(*id).cmp(path))
            .is_ok()
    }

    /// the paths of this closure that `other` doesn't have, in order.
    pub(crate) fn difference<'a>(&'a self, other: &'a Self) -> impl Iterator<Item = &'a StorePath> {
        let mut theirs = other.iter().peekable();
        self.iter().filter(move |path| {
            while theirs.next_if(|their| their < path).is_some() {}
            theirs.peek() != Some(path)
        })
    }

    /// `base` with the paths `extra` names added. the extra paths are sorted on their own and
    /// merged in one pass, so a large base is copied once, never sorted again.
    fn joined(base: &Self, mut extra: Vec<Id>, names: Names) -> Self {
        extra.sort_unstable_by(|a, b| names.cmp(*a, *b));
        extra.dedup();
        let (a, b) = (&base.ids, &extra);
        let mut ids = Vec::with_capacity(a.len() + b.len());
        let (mut i, mut j) = (0, 0);
        while i < a.len() && j < b.len() {
            match names.cmp(a[i], b[j]) {
                Ordering::Less => {
                    ids.push(a[i]);
                    i += 1;
                }
                Ordering::Greater => {
                    ids.push(b[j]);
                    j += 1;
                }
                Ordering::Equal => {
                    ids.push(a[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        ids.extend_from_slice(&a[i..]);
        ids.extend_from_slice(&b[j..]);
        Self {
            ids: ids.into(),
            names,
        }
    }

    /// the union of `kept`, the kept closures of `inputs` in the same order. a kept closure is
    /// a path's whole closure, so one that holds another input holds that input's closure too,
    /// and only the inputs the largest misses are merged into it.
    fn union(inputs: &BTreeSet<StorePath>, kept: Vec<Arc<Self>>, names: Names) -> Arc<Self> {
        let Some(base) = kept.iter().max_by_key(|closure| closure.len()) else {
            return Arc::new(Self {
                ids: Box::default(),
                names,
            });
        };
        let extra: Vec<Id> = inputs
            .iter()
            .zip(&kept)
            .filter(|(input, _)| !base.contains(input))
            .flat_map(|(_, closure)| closure.ids.iter().copied())
            .collect();
        if extra.is_empty() {
            return Arc::clone(base);
        }
        Arc::new(Self::joined(base, extra, names))
    }
}

impl fmt::Debug for Closure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.iter()).finish()
    }
}

/// a closure of paths no table named, as a test hands a slot one.
#[cfg(test)]
impl FromIterator<StorePath> for Closure {
    fn from_iter<I: IntoIterator<Item = StorePath>>(paths: I) -> Self {
        let paths: BTreeSet<StorePath> = paths.into_iter().collect();
        let (mut names, mut ids) = (Names::default(), Vec::new());
        for (id, path) in paths.into_iter().enumerate() {
            names.push(id, path);
            ids.push(Id::try_from(id).expect("a test's closure is small"));
        }
        let ids = ids.into();
        Self { ids, names }
    }
}

/// every path's references and kept closure, shared by the engine's units. nothing is locked
/// while the store answers, and units reading the table share it, so one unit's closure never
/// waits for another's.
#[derive(Debug, Default)]
pub(crate) struct Closures {
    table: RwLock<Table>,
}

#[derive(Debug, Default)]
struct Table {
    ids: HashMap<StorePath, Id>,
    names: Names,
    paths: Vec<Path>,
    #[cfg(test)]
    visited: std::sync::atomic::AtomicUsize,
}

#[derive(Debug, Default)]
struct Path {
    /// `None` for a path only named as another's reference so far.
    known: Option<Known>,
    /// the path's closure, once a unit reading it made it. it's set under the table's read lock,
    /// by whichever unit gets there first, and taken under its write lock when a path in the
    /// table is recorded naming other paths than before.
    kept: OnceLock<Arc<Closure>>,
}

#[derive(Debug)]
enum Known {
    /// the path's references, without itself.
    References(Arc<[Id]>),
    /// a unit is asking the store for it. the first unit to reach a path no unit has asked about
    /// claims it. a unit that reaches it claimed waits for that answer rather than asking again.
    /// the sender sends once the answer is in. it's dropped unsent if the asking failed or was
    /// cancelled, which hands the path to whoever comes next.
    Asking(watch::Receiver<Answer>),
}

/// where an asking unit's answer about a path stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Asking,
    /// the answer is in, with the span that read it where the build's trace kept one.
    In(Option<SpanId>),
}

/// where a path stands for a unit learning its inputs.
enum Found {
    Known(Arc<[Id]>),
    Waiting(watch::Receiver<Answer>),
    Unclaimed,
}

/// one round of a unit's learning.
#[derive(Default)]
struct Sorted {
    /// the references to look at next.
    next: Vec<StorePath>,
    /// the paths another unit is asking about.
    waiting: Vec<(StorePath, watch::Receiver<Answer>)>,
    /// the paths no one has claimed.
    unclaimed: Vec<StorePath>,
}

impl Sorted {
    fn take(&mut self, path: StorePath, at: Found, seen: &mut HashSet<StorePath>, names: &Names) {
        match at {
            Found::Known(references) => {
                if seen.insert(path) {
                    self.next
                        .extend(references.iter().map(|id| names.get(*id).clone()));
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

impl Table {
    fn id(&mut self, path: &StorePath) -> Id {
        if let Some(id) = self.ids.get(path) {
            return *id;
        }
        let next = self.paths.len();
        let id = Id::try_from(next).expect("a build reads fewer than 2^32 paths");
        self.names.push(next, path.clone());
        self.paths.push(Path::default());
        self.ids.insert(path.clone(), id);
        id
    }

    fn found(&self, path: &StorePath) -> Found {
        let known = self
            .ids
            .get(path)
            .and_then(|id| self.paths[*id as usize].known.as_ref());
        Known::found(known)
    }

    /// records `path`'s references. a store path's references are fixed while it's valid, so
    /// recording them again changes nothing. but a path collected and added again may name
    /// others. every kept closure then goes, since any may run through it, and is made again
    /// from the table as it is.
    fn record<'a>(&mut self, path: &StorePath, references: impl Iterator<Item = &'a StorePath>) {
        let id = self.id(path);
        let references: Arc<[Id]> = references
            .filter(|r| *r != path)
            .map(|r| self.id(r))
            .collect();
        let at = &mut self.paths[id as usize];
        let changed = matches!(&at.known, Some(Known::References(had)) if *had != references);
        at.known = Some(Known::References(references));
        if changed {
            for path in &mut self.paths {
                path.kept.take();
            }
        }
    }

    fn claim(&mut self, path: &StorePath, answered: watch::Receiver<Answer>) {
        let id = self.id(path);
        self.paths[id as usize].known = Some(Known::Asking(answered));
    }

    /// `id`'s closure, kept for the next unit that reads it, or `None` if a path under it isn't
    /// known yet. the walk stops at every path whose closure is kept and takes that closure
    /// whole, so it walks only what no kept closure covers.
    fn kept(&self, id: Id) -> Option<Arc<Closure>> {
        let path = &self.paths[id as usize];
        if let Some(kept) = path.kept.get() {
            return Some(Arc::clone(kept));
        }
        let mut seen: HashSet<Id> = HashSet::new();
        let (mut walked, mut covered): (Vec<Id>, Vec<&Arc<Closure>>) = (Vec::new(), Vec::new());
        // a walk, not recursion, since a store's reference chains can be thousands deep.
        let mut stack = vec![id];
        while let Some(at) = stack.pop() {
            if !seen.insert(at) {
                continue;
            }
            let entry = &self.paths[at as usize];
            if let Some(kept) = entry.kept.get() {
                covered.push(kept);
                continue;
            }
            let Some(Known::References(references)) = &entry.known else {
                return None;
            };
            #[cfg(test)]
            self.visited
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            walked.push(at);
            stack.extend(references.iter().copied());
        }
        let empty = Closure::default();
        let base = covered
            .iter()
            .copied()
            .max_by_key(|closure| closure.len())
            .map_or(&empty, AsRef::as_ref);
        let mut extra = walked;
        for closure in &covered {
            if !std::ptr::eq(closure.as_ref(), base) {
                extra.extend(closure.ids.iter().copied());
            }
        }
        let made = Arc::new(Closure::joined(base, extra, self.names.clone()));
        // another unit may have kept it meanwhile. both made it from the same table.
        Some(Arc::clone(path.kept.get_or_init(|| made)))
    }
}

impl Closures {
    /// records the references of a path this engine produced, which the store needn't be asked.
    pub(crate) fn insert(&self, path: StorePath, references: &BTreeSet<StorePath>) {
        self.write().record(&path, references.iter());
    }

    /// records what each path of a plan's tools refers to, under one take of the lock.
    pub(crate) fn insert_all(&self, references: &BTreeMap<StorePath, BTreeSet<StorePath>>) {
        let mut table = self.write();
        for (path, references) in references {
            table.record(path, references.iter());
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Table> {
        self.table.read().expect("no panic holds the closures")
    }

    fn write(&self) -> RwLockWriteGuard<'_, Table> {
        self.table.write().expect("no panic holds the closures")
    }

    /// every path `inputs` refer to, themselves included, asking the store only about paths no
    /// unit has asked about before. most units find every path under their inputs known, since
    /// an earlier unit read it or the engine made it, so the table is read first and the store
    /// asked only when the walk comes on a path it doesn't know.
    pub(crate) async fn of<T: StoreTransport>(
        &self,
        store: &T,
        inputs: &BTreeSet<StorePath>,
        trace: &Trace,
        unit: &UnitName,
        chain: &mut Chain,
    ) -> Result<Arc<Closure>, EngineError> {
        if let Some(closure) = self.known(inputs) {
            return Ok(closure);
        }
        self.learn(store, inputs, trace, unit, chain).await?;
        Ok(self
            .known(inputs)
            .expect("every path under a unit's inputs is known before its closure is made"))
    }

    /// every path `inputs` refer to, themselves included, or `None` if the table doesn't know
    /// one of them yet. the union is made after the lock is let go, since it needs only the kept
    /// closures, which nothing changes once they're made.
    pub(crate) fn known(&self, inputs: &BTreeSet<StorePath>) -> Option<Arc<Closure>> {
        let table = self.read();
        let mut kept = Vec::with_capacity(inputs.len());
        for input in inputs {
            kept.push(table.kept(*table.ids.get(input)?)?);
        }
        let names = table.names.clone();
        drop(table);
        Some(Closure::union(inputs, kept, names))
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
            let asking = watch::channel(Answer::Asking);
            let mut sorted = Sorted::default();
            // a round follows every reference it already knows before it asks about the rest, so
            // a chain of known paths, such as nodes naming nodes, costs no query of its own.
            {
                let table = self.read();
                while let Some(path) = frontier.pop() {
                    match table.found(&path) {
                        Found::Known(references) => {
                            if seen.insert(path) {
                                frontier.extend(
                                    references.iter().map(|id| table.names.get(*id).clone()),
                                );
                            }
                        }
                        at => sorted.take(path, at, &mut seen, &table.names),
                    }
                }
            }
            // claiming takes the table to write, so each path is looked at again there. another
            // unit may have claimed or answered it since the read.
            let mut mine = Vec::new();
            if !sorted.unclaimed.is_empty() {
                let mut table = self.write();
                for path in std::mem::take(&mut sorted.unclaimed) {
                    match table.found(&path) {
                        Found::Unclaimed => {
                            table.claim(&path, asking.1.clone());
                            mine.push(path);
                        }
                        at => sorted.take(path, at, &mut seen, &table.names),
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
                if let Some(span) = span {
                    chain.wait_for(span);
                }
                let mut table = self.write();
                for info in &infos {
                    table.record(&info.path, info.references.iter());
                }
                drop(table);
                // every waiter on these paths finds them known now.
                let _ = asking.0.send(Answer::In(span));
                frontier.extend(mine);
            }
            for (path, mut answered) in waiting {
                // an error means the asker gave up. the path is looked at again either way.
                if let Ok(answer) = answered.wait_for(|answer| *answer != Answer::Asking).await
                    && let Answer::In(Some(span)) = *answer
                {
                    chain.wait_for(span);
                }
                frontier.push(path);
            }
            frontier.extend(next.into_iter().filter(|path| !seen.contains(path)));
        }
        Ok(())
    }

    /// the paths the table keeps, references and kept closures, counted with repeats, as a test
    /// measures what it holds.
    #[cfg(test)]
    fn held(&self) -> usize {
        self.read()
            .paths
            .iter()
            .map(|path| {
                let references = match &path.known {
                    Some(Known::References(references)) => references.len(),
                    Some(Known::Asking(_)) | None => 0,
                };
                references + path.kept.get().map_or(0, |kept| kept.len())
            })
            .sum()
    }

    /// the paths the table has walked to make kept closures, counted with repeats.
    #[cfg(test)]
    fn visited(&self) -> usize {
        self.read()
            .visited
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// the table as a unit reading it holds it, for a test to hold from another thread.
    #[cfg(test)]
    fn reading(&self) -> RwLockReadGuard<'_, Table> {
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

    fn paths(closure: &Closure) -> BTreeSet<StorePath> {
        closure.iter().cloned().collect()
    }

    // units reading disjoint paths never wait for each other's answers. one unit's question to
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
            assert_eq!(paths(&first.unwrap()), BTreeSet::from([x.clone()]));
            let second = second.expect("a unit asking about y waited for another's answer about x");
            assert_eq!(paths(&second.unwrap()), BTreeSet::from([y.clone()]));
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
                    paths(&closure.unwrap()),
                    BTreeSet::from([top.clone(), below.clone()])
                );
            }
        });
        // one question for `top`, and one for what it refers to.
        assert_eq!(store.calls(Operation::QueryPathInfo), 2);
    }

    // what the engine made names what it refers to, as a node names the libraries below its
    // own. a closure that runs through a chain of such known paths to ones the store has to be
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
        assert_eq!(paths(&closure.unwrap()), expected);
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

    // one unit making its closure mustn't keep another from making its own. a unit holding the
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

    /// every path `inputs` refer to in `graph`, themselves included, in order. it's the walk the
    /// table's closures have to agree with.
    fn reference(
        graph: &HashMap<StorePath, BTreeSet<StorePath>>,
        inputs: &BTreeSet<StorePath>,
    ) -> Vec<StorePath> {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&StorePath> = inputs.iter().collect();
        while let Some(at) = stack.pop() {
            if seen.insert(at.clone()) {
                stack.extend(&graph[at]);
            }
        }
        seen.into_iter().collect()
    }

    // a diamond, a chain two hundred deep learned from the store, and a toolchain whose closure
    // crates share, read by units whose inputs overlap in every way. each closure, and the order
    // it lists its paths in, is the reference walk's. that holds before and after a path is
    // recorded again naming other paths.
    #[test]
    fn a_closure_is_what_a_walk_of_its_inputs_finds() {
        const CHAIN: usize = 200;
        let store = MemoryStore::default();
        let closures = Closures::default();
        let mut graph: HashMap<StorePath, BTreeSet<StorePath>> = HashMap::new();
        let plant = |graph: &mut HashMap<StorePath, BTreeSet<StorePath>>,
                     at: &str,
                     references: &[&str],
                     learned: bool| {
            let references: BTreeSet<StorePath> = references.iter().map(|r| path(r)).collect();
            if learned {
                store.insert(path(at), references.clone(), at.as_bytes().to_vec());
            } else {
                closures.insert(path(at), &references);
            }
            graph.insert(path(at), references);
        };
        plant(&mut graph, "base", &[], false);
        plant(&mut graph, "left", &["base"], false);
        plant(&mut graph, "right", &["base"], false);
        plant(&mut graph, "top", &["left", "right"], false);
        plant(&mut graph, "c0", &[], true);
        for i in 1..CHAIN {
            plant(
                &mut graph,
                &format!("c{i}"),
                &[&format!("c{}", i - 1)],
                true,
            );
        }
        plant(&mut graph, "glibc", &[], true);
        plant(&mut graph, "zlib", &["glibc"], true);
        plant(&mut graph, "gcc", &["glibc"], true);
        plant(&mut graph, "llvm", &["glibc", "zlib"], true);
        plant(&mut graph, "tc", &["glibc", "gcc", "llvm"], true);
        plant(&mut graph, "k0", &["tc"], false);
        for i in 1..6 {
            plant(
                &mut graph,
                &format!("k{i}"),
                &["tc", &format!("k{}", i - 1)],
                false,
            );
        }
        let sets: &[&[&str]] = &[
            &["top"],
            &["left", "right"],
            &["base"],
            &["top", "left"],
            &["c199"],
            &["c50", "c120"],
            &["tc"],
            &["tc", "k3"],
            &["k3", "k5", "top", "c10"],
            &["glibc", "tc"],
            &["zlib", "gcc"],
            &[],
        ];
        let trace = Trace::start();
        let unit = UnitName::new("u").unwrap();
        let check = |graph: &HashMap<StorePath, BTreeSet<StorePath>>| {
            for set in sets {
                let inputs: BTreeSet<StorePath> = set.iter().map(|name| path(name)).collect();
                let made = shikumi_testing::runtime()
                    .block_on(closures.of(&store, &inputs, &trace, &unit, &mut Chain::start()))
                    .unwrap();
                let made: Vec<StorePath> = made.iter().cloned().collect();
                assert_eq!(made, reference(graph, &inputs), "the closure of {set:?}");
            }
        };
        check(&graph);
        // a path that left the store and came back may name other paths than it did. every
        // closure through it follows.
        plant(&mut graph, "left", &["c5"], false);
        check(&graph);
    }

    // many units read one large shared closure, a toolchain's, beside a path of their own that
    // refers to it. the shared closure is walked once, whoever reads it first, and each unit
    // after walks only what's its own. units reading only the toolchain share its closure.
    #[test]
    fn units_over_a_shared_closure_walk_it_once() {
        const SHARED: usize = 500;
        const UNITS: usize = 40;
        let store = MemoryStore::default();
        let closures = Closures::default();
        let mut expected = BTreeSet::new();
        closures.insert(path("s0"), &BTreeSet::new());
        expected.insert(path("s0"));
        for i in 1..SHARED {
            let at = path(&format!("s{i}"));
            closures.insert(at.clone(), &BTreeSet::from([path(&format!("s{}", i - 1))]));
            expected.insert(at);
        }
        let tc = path("tc");
        closures.insert(
            tc.clone(),
            &BTreeSet::from([path(&format!("s{}", SHARED - 1))]),
        );
        expected.insert(tc.clone());
        let trace = Trace::start();
        let unit = UnitName::new("u").unwrap();
        let of = |inputs: &BTreeSet<StorePath>| {
            shikumi_testing::runtime()
                .block_on(closures.of(&store, inputs, &trace, &unit, &mut Chain::start()))
                .unwrap()
        };
        let only_tc = BTreeSet::from([tc.clone()]);
        let (first, second) = (of(&only_tc), of(&only_tc));
        for u in 0..UNITS {
            let (own, leaf) = (path(&format!("own{u}")), path(&format!("leaf{u}")));
            closures.insert(leaf.clone(), &BTreeSet::new());
            closures.insert(own.clone(), &BTreeSet::from([tc.clone(), leaf.clone()]));
            let made = of(&BTreeSet::from([tc.clone(), own.clone()]));
            let mut wanted = expected.clone();
            wanted.extend([own, leaf]);
            assert_eq!(paths(&made), wanted);
        }
        let visited = closures.visited();
        let bound = SHARED + 1 + 2 * UNITS;
        assert!(
            visited <= bound,
            "{UNITS} units over a shared closure of {SHARED} paths visited {visited} paths, past \
             {bound}: each unit walked the shared closure again"
        );
        assert!(
            Arc::ptr_eq(&first, &second),
            "units reading only the toolchain each made a copy of its closure"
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
