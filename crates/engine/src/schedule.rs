//! the dataflow schedule of one build. it owns these parts:
//!
//! - the walk;
//! - the run;
//! - the gatherer, which holds what the units made until they're done;
//! - the hand-over to Shikumi's cache;
//! - the shutdown every part of a build ends through.
//!
//! what each part does and why, and what it costs, is in docs/architecture/. the pages are
//! cutoff.md, scheduling.md, execution.md, cache.md, provenance.md, scale.md and memory-root.md
//! ("A filesystem that fills").

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use shikumi_action::{Action, Family, Writes};
use shikumi_derivation::{
    NarNode, References, Sha256, SourceAddress, StoreDerivation, StoreDir, StoreName, StorePath,
};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{
    Database, Facts, OutputRecord, Provenance, Read, Recorded, Redistribution, SourceReads,
};
use shikumi_trace::{
    Chain, LookupFound, Moment, Outcome, Resource, Run, SpanId, Step, Trace, UnitName, WakeSource,
    monotonic_ns,
};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::inputs::{Fetches, Reads};
use crate::jobserver::Jobserver;
use crate::owned::{Handoff, HeldBy, Release, Running, Staged, Staging};
use crate::plan::{Graph, Listing, Pair};
use crate::queue::{Place, Queue};
use crate::{
    Asked, Built, Core, EngineError, Input, Node, Plan, Produced, RootedBy, Rooting, Seeds, Spent,
    Steps,
};

/// an owned unit's output, on its way to the cache, or to the store where a derivation's build
/// reads it.
struct Adding {
    /// the action index's entry the output is recorded under, with the output's family: none for
    /// a node, which no action made, so nothing records it and nothing confirms it.
    record: Option<(StorePath, Family)>,
    staged: Staged,
    /// what the run read of its source, under its unit's source-reads key, to record beside the
    /// output.
    reads: Option<(Sha256, String)>,
    /// what released the output: its run's last step.
    chain: Chain,
    /// when it was sent to the gatherer, from which it queues for the build's quiet.
    sent: Moment,
}

/// what a unit is made into from its inputs' outputs: an action to run, with its derivation, or a
/// node the engine writes.
enum Recipe {
    Run(Box<Ran>),
    Write(Written),
}

struct Ran {
    action: Action,
    drv: StoreDerivation,
}

/// a node as the engine writes it: its file as a NAR, and the content address that gives.
#[derive(Clone)]
pub(crate) struct Written {
    pub(crate) node: Arc<Node>,
    pub(crate) nar: Arc<shikumi_derivation::Nar>,
    pub(crate) address: SourceAddress,
}

impl Written {
    /// `node`, the node of the unit named `name`, addressed by its file's bytes and what it names.
    fn new(dir: &StoreDir, name: &UnitName, mut node: Node) -> Result<Self, EngineError> {
        let named = StoreName::new(name.as_str()).map_err(|error| {
            EngineError::Plan(format!("node {name} can't be a store path's name: {error}"))
        })?;
        // a named input is shown at a path of its name's, as an action's is, so it takes the
        // rule an action's name does, rather than reaching the sandbox as a path to bind.
        if let Some(refused) = node
            .named
            .iter()
            .find_map(|(input, _)| shikumi_action::input_name(input.as_str()).err())
        {
            return Err(EngineError::Plan(format!("node {name}: {refused}")));
        }
        let references = node.references();
        let in_text = dir.hash_parts_in(&node.text);
        let referred: std::collections::BTreeSet<&str> =
            references.iter().map(StorePath::hash_part).collect();
        if let Some(part) = in_text.difference(&referred).next() {
            return Err(EngineError::Plan(format!(
                "node {name}'s file names {}/{part}-…, which the node doesn't refer to",
                dir.as_str()
            )));
        }
        if let Some(part) = referred.difference(&in_text).next() {
            return Err(EngineError::Plan(format!(
                "node {name} refers to {}/{part}-…, which its file doesn't name",
                dir.as_str()
            )));
        }
        let file = NarNode::regular(false, std::mem::take(&mut node.text).into_bytes());
        let nar = file.to_nar().expect("a regular file always serializes");
        let NarNode::Regular { contents, .. } = file else {
            unreachable!("the node's file was made a regular file above")
        };
        node.text = String::from_utf8(contents).expect("the node's file was a string");
        let address = dir
            .source_address(&named, nar.hash, References::new(references))
            .map_err(|error| EngineError::self_reference(name.as_str(), error))?;
        Ok(Self {
            node: Arc::new(node),
            nar: Arc::new(nar),
            address,
        })
    }
}

/// a node the build has, with the nodes it names, each the build's too, so what a run reading it
/// reaches is walked without the build's map or its lock, away from the runtime's workers.
#[derive(Debug)]
pub(crate) struct Reach {
    node: Arc<Node>,
    below: Box<[Arc<Reach>]>,
}

impl Reach {
    /// `node`, at `path`, with each node it names taken from `nodes`. a node is made after the
    /// nodes it names, which are its inputs, so one `nodes` lacks is a plan naming a node that
    /// isn't one of the build's: refused here, rather than as a library the program can't find.
    fn of(
        path: &StorePath,
        node: Arc<Node>,
        nodes: &HashMap<StorePath, Arc<Reach>>,
    ) -> Result<Arc<Self>, EngineError> {
        let below = node
            .nodes
            .iter()
            .map(|named| {
                nodes.get(named).cloned().ok_or_else(|| {
                    EngineError::Plan(format!(
                        "the node {path} names {named} as a node, and the build has no node there"
                    ))
                })
            })
            .collect::<Result<_, _>>()?;
        Ok(Arc::new(Self { node, below }))
    }
}

/// what a program sees at named paths, by entry name: `named`, its action's own, and those of
/// every node it reaches from `direct`, each node once. two that give one name different paths
/// are a plan that disagrees with itself, refused here rather than shown as either.
fn reached(
    named: &BTreeMap<String, StorePath>,
    direct: &[Arc<Reach>],
) -> Result<BTreeMap<OsString, StorePath>, EngineError> {
    let mut by_name: HashMap<&str, &StorePath> = named
        .iter()
        .map(|(name, path)| (name.as_str(), path))
        .collect();
    let mut seen: HashSet<*const Reach> = HashSet::new();
    let mut waiting: Vec<&Arc<Reach>> = direct.iter().collect();
    while let Some(reach) = waiting.pop() {
        if !seen.insert(Arc::as_ptr(reach)) {
            continue;
        }
        for (name, path) in &reach.node.named {
            match by_name.insert(name.as_str(), path) {
                Some(had) if had != path => {
                    return Err(EngineError::Plan(format!(
                        "{name} is named as both {had} and {path} by what one action reads"
                    )));
                }
                _ => {}
            }
        }
        waiting.extend(reach.below.iter());
    }
    Ok(by_name
        .into_iter()
        .map(|(name, path)| {
            (
                OsString::from(shikumi_action::named_entry(name)),
                path.clone(),
            )
        })
        .collect())
}

/// a unit the walk made into its recipe and looked up, with the inputs it was made from: a task
/// given the same inputs takes this rather than making and looking it up again.
struct Walked {
    inputs: Vec<StorePath>,
    /// none for a unit the index found, whose action and derivation the walk let go of once its
    /// lookup was answered: every unit's would otherwise be held to the build's end, while only a
    /// unit that runs reads its own, and one found that runs anyway is made again.
    recipe: Option<Recipe>,
    /// the unit's source-reads key, if its action exposes more than it reads.
    key: Option<Sha256>,
    found: Option<Found>,
    /// what released the lookup's answer.
    chain: Chain,
}

/// what a unit's task takes of what the walk made of it.
struct Kept {
    recipe: Recipe,
    key: Option<Sha256>,
    found: Option<Found>,
    chain: Chain,
}

impl Walked {
    /// what a task given `inputs` takes of this, if it was made from them and kept its recipe.
    fn kept(self, inputs: &[StorePath]) -> Option<Kept> {
        if self.inputs != inputs {
            return None;
        }
        Some(Kept {
            recipe: self.recipe?,
            key: self.key,
            found: self.found,
            chain: self.chain,
        })
    }
}

/// a unit's run, made by its walk, whose lookup found nothing: all that's left before its work is
/// admission.
struct FirstRun {
    ran: Box<Ran>,
    key: Option<Sha256>,
    chain: Chain,
}

impl FirstRun {
    /// takes the run out of `walked` where the unit has a run to make and its lookup found
    /// nothing, and leaves anything else where it was. a unit that waits on a partner first says
    /// so by its end, apart.
    fn taken(walked: &mut Option<Kept>) -> Option<Self> {
        match walked.take() {
            Some(Kept {
                recipe: Recipe::Run(ran),
                key,
                found: None,
                chain,
            }) => Some(Self { ran, key, chain }),
            other => {
                *walked = other;
                None
            }
        }
    }
}

/// a unit's run in the owned sandbox that failed: whether its program's tool had finished, and
/// the warm directory it had, which its caller gives back or keeps for a run again that places
/// what the tool finished.
struct Tried {
    failed: crate::owned::Failed,
    warm: Option<crate::warm::WarmDir>,
}

// boxed, since the warm directory in it makes it large for every `?` that returns one.
impl From<EngineError> for Box<Tried> {
    fn from(error: EngineError) -> Self {
        Box::new(Tried {
            failed: error.into(),
            warm: None,
        })
    }
}

/// a unit made into an action and derivation, with its source-reads key if it has one.
#[derive(Clone, Copy)]
struct Made<'a> {
    unit: usize,
    action: &'a Arc<Action>,
    drv: &'a StoreDerivation,
    key: Option<Sha256>,
}

/// an output a lookup found for a unit, and where.
#[derive(Debug, Clone)]
enum Found {
    /// the action index's entry for the unit's derivation.
    Action(StorePath),
    /// a run under the unit's source-reads key whose reads still hold. `due` says the run's
    /// record is due for a refresh, which reusing it then writes.
    SourceReads {
        key: Sha256,
        output: StorePath,
        due: bool,
    },
    /// a node's own address, which its inputs' outputs give without asking anything.
    Written(StorePath),
}

impl Found {
    fn output(&self) -> &StorePath {
        match self {
            Self::Action(output) | Self::SourceReads { output, .. } | Self::Written(output) => {
                output
            }
        }
    }
}

/// the output the action index names for `drv`, taken from `actions`, or else the newest run under
/// `key` whose reads `plan` says still hold.
fn find<P: Plan>(
    plan: &P,
    unit: usize,
    drv: &StoreDerivation,
    key: Option<&Sha256>,
    actions: &mut HashMap<StorePath, StorePath>,
    reads: &HashMap<Sha256, Vec<Recorded>>,
    now_ms: i64,
) -> Option<Found> {
    if let Some(output) = actions.remove(drv.path()) {
        return Some(Found::Action(output));
    }
    let key = key?;
    let record = reads
        .get(key)?
        .iter()
        .find(|record| plan.source_reads_hold(unit, &record.reads.reads))?;
    Some(Found::SourceReads {
        key: *key,
        output: record.reads.output.clone(),
        due: record.due(now_ms),
    })
}

/// what a lookup finds: each derivation's output in the action index, and each source-reads key's
/// runs.
type Looked = (
    HashMap<StorePath, StorePath>,
    HashMap<Sha256, Vec<Recorded>>,
);

/// [`looked_up`] in a read of its own on the blocking pool, for a caller on a runtime worker.
async fn look_up<T: StoreTransport>(
    core: &Core<T>,
    wanted: Vec<(StorePath, Option<Sha256>)>,
) -> Result<Looked, EngineError> {
    Ok(core
        .cache
        .database
        .read_blocking(move |read| looked_up(read, &wanted))
        .await?)
}

/// [`look_up`] as a state step of `chain`'s, with when it ran: the step's span and the interval
/// are the same two readings.
async fn look_up_timed<T: StoreTransport>(
    steps: Steps<'_>,
    core: &Core<T>,
    wanted: Vec<(StorePath, Option<Sha256>)>,
) -> Result<(Looked, (u64, u64)), EngineError> {
    let Steps { trace, chain } = steps;
    // the trace's own readings, which carry the worker's counters beside the clock.
    let start = trace.now();
    let looked = look_up(core, wanted).await;
    let end = trace.now();
    let at = (start.ns(), end.ns());
    trace.step(chain, Step::State, None, start, end);
    Ok((looked?, at))
}

/// looks up each derivation in the action index and, for each that's missing with a source-reads
/// key, that key's runs, in `read`.
fn looked_up(
    read: &Read<'_>,
    wanted: &[(StorePath, Option<Sha256>)],
) -> Result<Looked, shikumi_state::StateError> {
    let actions = read.actions(wanted.iter().map(|(drv, _)| drv))?;
    let keys: Vec<Sha256> = wanted
        .iter()
        .filter(|(drv, _)| !actions.contains_key(drv))
        .filter_map(|(_, key)| *key)
        .collect();
    let reads = if keys.is_empty() {
        HashMap::new()
    } else {
        read.source_reads(&keys)?
    };
    Ok((actions, reads))
}

/// a unit's end of a pair the walk didn't reuse, through which the pair decides as one and, in the
/// owned sandbox, runs as one process. its task alone holds it. each side holds only what it may
/// use, so neither can send the other's message.
enum End {
    Metadata {
        /// offers the output the metadata unit found and could reuse, none where it found none,
        /// with what released its offer.
        wanted: oneshot::Sender<(Option<StorePath>, Chain)>,
        /// the codegen unit's verdict: the pair reused, the released output, that its process
        /// failed and runs again, or that the metadata unit builds its own.
        handoff: mpsc::Receiver<Handoff>,
    },
    Codegen {
        wanted: oneshot::Receiver<(Option<StorePath>, Chain)>,
        handoff: mpsc::Sender<Handoff>,
        line: String,
        files: Vec<String>,
    },
}

/// what every task of one build shares.
struct Build<T: StoreTransport, P> {
    core: Arc<Core<T>>,
    plan: Arc<P>,
    /// each unit's name, checked once, as its spans and outcome name it.
    names: Arc<[UnitName]>,
    trace: Arc<Trace>,
    hold: Arc<T::Hold>,
    staging: Staging,
    /// the owned sandbox's slots, each kept for the build and lent to one unit at a time.
    slots: crate::owned::Slots,
    /// where the build stands among the engine's builds and confirmations. with `heights` it
    /// orders the build's claims on the engine's build slots.
    started: u64,
    /// each unit's height, its claim within the build.
    heights: Arc<[u32]>,
    /// the owned sandbox's pool of tokens, the engine's, which the build holds while it runs.
    jobserver: Option<Arc<Jobserver>>,
    /// each paired unit's partner, whose lookup [`decision`] limits.
    partner: Arc<[Option<usize>]>,
    /// what finished runs left warm, each with what released it, kept only once every unit is
    /// done: a keep's walk, hashes and record are file work of Shikumi's own, which never runs
    /// beside a compiler.
    warm_left: Mutex<Vec<LeftWarm>>,
    /// keeping those, joined before the build returns. it holds a task per unit that ran with
    /// warm state at most.
    warming: Mutex<JoinSet<Chain>>,
    /// what went wrong that fails nothing, such as with warm state, reported with the build.
    warnings: Mutex<Vec<String>>,
    /// warm directories runs couldn't finish where they stood, given back before the build returns.
    leftovers: Arc<crate::warm::Leftovers>,
    /// what the build's runs were seeded from, and what they reused.
    counts: crate::warm::Counts,
    /// the paths the build adds or builds for its plan's inputs, each as the store comes to have
    /// it: a unit reading one of them waits for it before it runs, and nothing else does.
    placed: crate::inputs::Placed,
    /// what each unit's program printed when it succeeded, by unit.
    printed: Mutex<Vec<(usize, String)>>,
    /// each unit whose derivation's build doesn't make its output built here, with why.
    unvouched: Mutex<Vec<(usize, crate::Unvouched)>>,
    /// what the build writes once its units are done, that none of them reads: the source-reads
    /// records units reused that are due for a refresh, and the rest [`Bookkeeping`] holds. it's
    /// one write, once the units are done.
    bookkeeping: Mutex<Bookkeeping>,
    gaps: Arc<crate::gaps::Gaps>,
    /// whether the run has nothing going but units that wait for a fetch.
    idle: watch::Sender<bool>,
    /// the store-homed outputs the build reuses, open so no collection takes one meanwhile.
    stored: Mutex<Vec<std::fs::File>>,
    /// every node the build has made, by its path, whose named inputs a run reading it is shown.
    nodes: Mutex<HashMap<StorePath, Arc<Reach>>>,
    /// set once a part of the build fails, which stops the others. each ends its tasks and waits
    /// for them before it returns, so nothing still holds the build when it's taken apart.
    stopping: watch::Sender<bool>,
    /// what the gatherer publishes as it's asked for: the batch of listed sources, and the
    /// outputs a unit built as a derivation reads, which the daemon's build reads from the store.
    needs: mpsc::Sender<Need>,
    /// set once the build is asked to stop, from its rooting.
    interrupt: Option<watch::Receiver<bool>>,
    /// what the build hands its worktree's owner. set only for a build that roots in a worktree,
    /// runs in the owned sandbox and may leave an owner its runs' keeps.
    handing: Option<crate::ingest::Handing>,
}

/// why a part of a build ended before its work did.
enum Halt {
    Failed(EngineError),
    /// another part failed first, and this one stopped.
    Stopped,
    /// the build was asked to stop. the units were stopped, and the rest saves what they
    /// finished.
    Interrupted,
}

impl From<EngineError> for Halt {
    fn from(error: EngineError) -> Self {
        Self::Failed(error)
    }
}

impl From<shikumi_state::StateError> for Halt {
    fn from(error: shikumi_state::StateError) -> Self {
        Self::Failed(error.into())
    }
}

/// aborts every task in `tasks` and waits for each to end, so whatever it held is back before
/// its owner returns. a task that panicked panics its owner.
async fn drain<T: 'static>(tasks: &mut JoinSet<T>) {
    tasks.abort_all();
    while let Some(joined) = tasks.join_next().await {
        if let Err(error) = joined
            && error.is_panic()
        {
            std::panic::resume_unwind(error.into_panic());
        }
    }
}

/// a build's units' tasks, each ending with its unit and what it came to.
type UnitTasks = JoinSet<(usize, Result<Done, EngineError>)>;

/// what a run's units wait for beside each other: the sources a program may list, which the run
/// adds in one batch before its first compile starts, and the plan's fetches.
struct Batch {
    /// which units wait for the batch.
    listing: Listing,
    /// what adds each listed input the hold found missing.
    sources: Vec<SourceNar>,
    /// the fetches that aren't there yet, for a build that makes them itself. a unit known to read
    /// one isn't started until it's there, so it holds no place another could run in.
    unfetched: crate::inputs::Unfetched,
}

/// where a run found a unit ready: its own poll, and the unit's place among those that poll found.
type FoundIn = (Option<u64>, u32);

/// what the run has of its units until each has its task: what the walk made of it, its pair's end,
/// its ask for admission, and those ready and held back for the batch.
struct Unstarted {
    walked: Vec<Option<Walked>>,
    ends: Vec<Option<End>>,
    /// the units the run asked admission for, each kept until its grant makes its task.
    pending: AskedFirsts,
    held_back: Vec<(usize, FoundIn)>,
    /// the poll of the run that started units last, and how many it started, which each unit's line
    /// carries.
    polled: FoundIn,
}

impl Unstarted {
    /// where the run finds the next unit ready.
    fn found(&mut self) -> FoundIn {
        let poll = shikumi_trace::poll_number();
        if self.polled.0 != poll {
            self.polled = (poll, 0);
        }
        let found = (poll, self.polled.1);
        self.polled.1 += 1;
        found
    }
}

/// brings the plan's fetches, released by `chain`, until `over` says no unit is left to read one.
/// `valid` is what the build's hold found. returns what the build downloaded, for it to hand over.
async fn bring<T, P>(
    shared: &Arc<Build<T, P>>,
    fetches: Fetches,
    valid: &BTreeSet<StorePath>,
    over: oneshot::Receiver<()>,
    mut chain: Chain,
) -> Result<crate::homing::Downloaded, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let (core, trace) = (&shared.core, &shared.trace);
    match fetches {
        Fetches::Built { drvs, placing } => {
            let made = crate::inputs::placing(drvs.values(), valid);
            let drvs = drvs.into_values().collect();
            crate::inputs::place(&core.store, drvs, trace, &mut chain, placing).await?;
            crate::added(trace, &core.dir, &made);
            Ok(crate::homing::Downloaded::default())
        }
        Fetches::Downloaded {
            drvs,
            placing,
            first,
            asks,
            there,
        } => {
            let homing = crate::homing::Homing {
                trace,
                gaps: &shared.gaps,
                found: &|row| {
                    let path = row.path.clone();
                    shared.staging.fetched(row);
                    // a run that's over reads none.
                    let _ = there.try_send(path);
                },
                idle: shared.idle.subscribe(),
                chain,
            };
            crate::homing::download(core, drvs, first, asks, over, placing, homing).await
        }
    }
}

/// asks the gatherer to put the batch in the store: the outputs of the units at `listed`, every
/// one done, with `sources` beside them, released by `held` and those units. returns what hears
/// the add land.
async fn ask_batch<T, P>(
    shared: &Build<T, P>,
    listed: &[usize],
    done: &[Option<Done>],
    sources: Vec<SourceNar>,
    held: &Chain,
) -> oneshot::Receiver<Chain>
where
    T: StoreTransport,
{
    let mut chain = held.clone();
    let want = listed
        .iter()
        .map(|&unit| {
            let done = done[unit]
                .as_ref()
                .expect("the batch is asked for once every listed unit is done");
            chain.join(&done.chain);
            done.produced.output.clone()
        })
        .collect();
    #[cfg(test)]
    shared
        .core
        .probe
        .batches
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let (told, landed) = oneshot::channel();
    // the gatherer is gone only once the build failed, and that failure is the build's.
    let _ = shared
        .needs
        .send(Need::Listed {
            ask: Ask { want, chain },
            sources,
            told,
        })
        .await;
    landed
}

/// the units a run asked admission for before their tasks, each until its grant, and how many
/// that is, so the run's end needs no walk of every unit to see none is left.
struct AskedFirsts {
    slots: Vec<Option<AskedFirst>>,
    outstanding: usize,
}

impl AskedFirsts {
    fn new(units: usize) -> Self {
        Self {
            slots: (0..units).map(|_| None).collect(),
            outstanding: 0,
        }
    }

    fn ask(&mut self, unit: usize, asked: AskedFirst) {
        if self.slots[unit].replace(asked).is_none() {
            self.outstanding += 1;
        }
    }

    fn take(&mut self, unit: usize) -> Option<AskedFirst> {
        let taken = self.slots[unit].take();
        if taken.is_some() {
            self.outstanding -= 1;
        }
        taken
    }
}

/// how the run started a unit, for its line.
#[derive(Clone, Copy)]
struct StartedBy {
    /// the run's poll that found it ready, and its place in that poll.
    started_in: FoundIn,
    /// when its gathering began.
    gathering: u64,
    /// for a unit asked for first, its ask and its grant.
    asked: Option<(u64, u64)>,
}

/// a unit the run asked admission for as it found it ready, kept until its grant makes its task.
struct AskedFirst {
    ready: Ready,
    run: FirstRun,
    asked: Moment,
    /// how the run started it, its ask and grant still to come.
    started: StartedBy,
}

/// spawns `work`, unit `unit`'s, into `tasks` as every unit's task is: watched, holding the
/// build's quiet until it ends, and its line told how it started.
fn spawn_unit<T, P>(
    shared: &Arc<Build<T, P>>,
    unit: usize,
    StartedBy {
        started_in,
        gathering,
        asked,
    }: StartedBy,
    work: impl std::future::Future<Output = Result<Done, EngineError>> + Send + 'static,
    tasks: &mut UnitTasks,
) where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let owner = Arc::clone(shared);
    // when the spawn began and returned. the task can be polled before either, so they're read as
    // the task ends, and one not yet set reads as the wrapping's end.
    let spawn: Arc<[std::sync::atomic::AtomicU64; 2]> = Arc::default();
    let spawn_at = Arc::clone(&spawn);
    let wrapping = monotonic_ns();
    // the unit's task holds the build's quiet until it ends, which a step queued for the quiet
    // waits behind.
    let task = shared.trace.watched(async move {
        let started = monotonic_ns();
        let decided = work.await;
        let name = &owner.names[unit];
        owner
            .trace
            .hold(name, Resource::Quiet, started, monotonic_ns());
        let [spawning, spawned] =
            [&spawn_at[0], &spawn_at[1]].map(|at| at.load(std::sync::atomic::Ordering::Acquire));
        let spawning = spawning.max(wrapping);
        owner.trace.started(
            name,
            started_in,
            [gathering, wrapping, spawning, spawned.max(spawning)],
            asked,
            started,
        );
        (unit, decided)
    });
    spawn[0].store(monotonic_ns(), std::sync::atomic::Ordering::Release);
    tasks.spawn(task);
    spawn[1].store(monotonic_ns(), std::sync::atomic::Ordering::Release);
}

/// gives up every ask a halted run made: a permit already granted goes back as the closed channel
/// drops it, and the asks still waiting leave admission's queue.
fn drop_asks(grants: &mut mpsc::Receiver<(usize, crate::queue::Permit)>, admission: &Queue) {
    grants.close();
    while grants.try_recv().is_ok() {}
    admission.sweep();
}

/// what a build learned before it asks the store.
enum Decided {
    /// the guards held and every unit is reused.
    Reused {
        walked: Vec<Option<Walked>>,
        chain: Chain,
        generation: shikumi_outputs::Generation,
        homes: Homes,
    },
    /// what the walk found, why the store is asked, and the generations' manifests with what
    /// released them.
    Ask {
        walked: Vec<Option<Walked>>,
        chain: Chain,
        found: Vec<Option<StorePath>>,
        asked: Asked,
        roots: Roots,
        homes: Homes,
    },
}

/// where the paths a build found are kept.
struct Homes {
    at: HashMap<StorePath, At>,
    /// the lease the rows were read under, which keeps their copies.
    leasing: Arc<shikumi_cache::Leasing>,
}

/// where one path a build found is, which its home decides.
enum At {
    /// the cache is its home, and its copy holds.
    Cache(shikumi_cache::Cached),
    /// the cache is its home, and its copy is gone or doesn't hold.
    Lost,
    /// the store is its home. a build in the owned sandbox found it there, open so no collection
    /// takes it.
    Open(std::fs::File),
    /// the store is its home, and whether it's there is the store's to say. a build in the owned
    /// sandbox found it isn't, or not what it refers to.
    Store,
}

impl Homes {
    /// the cache's row of `path`, if its copy holds.
    fn row(&self, path: &StorePath) -> Option<&shikumi_cache::Cached> {
        match self.at.get(path)? {
            At::Cache(row) => Some(row),
            At::Lost | At::Open(_) | At::Store => None,
        }
    }

    /// the paths a build can use with nothing asked of the store.
    fn usable(&self) -> impl Iterator<Item = &StorePath> {
        self.at
            .iter()
            .filter(|(_, at)| matches!(at, At::Cache(_) | At::Open(_)))
            .map(|(path, _)| path)
    }

    /// where each usable cached output's copy is, as the guards stat it.
    fn copies(&self) -> BTreeMap<StorePath, PathBuf> {
        self.at
            .keys()
            .filter_map(|path| Some((path.clone(), self.row(path)?.copy(self.leasing.dir()))))
            .collect()
    }

    /// the cache's rows whose copies hold, and the store's paths, open.
    fn into_parts(
        self,
    ) -> (
        HashMap<StorePath, shikumi_cache::Cached>,
        Vec<std::fs::File>,
    ) {
        let (mut rows, mut open) = (HashMap::new(), Vec::new());
        for (path, at) in self.at {
            match at {
                At::Cache(row) => {
                    rows.insert(path, row);
                }
                At::Open(file) => open.push(file),
                At::Lost | At::Store => {}
            }
        }
        (rows, open)
    }
}

/// the homes of `paths`, as [`shikumi_cache::Leasing::homes`] resolves them under `leasing`.
/// the lease keeps every copy the build found from being released from under it. each row's copy
/// is then checked on the pool, since a wide build reuses thousands.
async fn homes<T>(
    core: &Core<T>,
    leasing: Arc<shikumi_cache::Leasing>,
    paths: Vec<StorePath>,
) -> Result<Homes, EngineError> {
    use shikumi_cache::Homed;
    if paths.is_empty() {
        return Ok(Homes {
            at: HashMap::new(),
            leasing,
        });
    }
    let (homed, leasing) = shikumi_parallel::blocking(move || {
        let homed = leasing.homes(&paths)?;
        Ok::<_, EngineError>((homed, leasing))
    })
    .await?;
    let elsewhere: Vec<StorePath> = homed
        .iter()
        .filter(|(_, home)| matches!(home, Homed::Store))
        .map(|(path, _)| path.clone())
        .collect();
    let mut open = if core.owned.is_some() && !elsewhere.is_empty() {
        stored(core, elsewhere).await?
    } else {
        HashMap::new()
    };
    let homed: Vec<(StorePath, Homed, Option<std::fs::File>)> = homed
        .into_iter()
        .map(|(path, home)| {
            let file = open.remove(&path);
            (path, home, file)
        })
        .collect();
    let cache = leasing.dir().clone();
    let at = shikumi_parallel::run(move || {
        homed
            .into_par_iter()
            .map(|(path, home, file)| {
                let at = match (home, file) {
                    (Homed::Cache(Some(row)), _) if row.holds(&cache) => At::Cache(row),
                    (Homed::Cache(_), _) => At::Lost,
                    (Homed::Store, Some(file)) => At::Open(file),
                    (Homed::Store, None) => At::Store,
                };
                (path, at)
            })
            .collect()
    })
    .await;
    Ok(Homes { at, leasing })
}

/// which of `paths`, outputs whose home is the store, are there, each open. one whose references
/// aren't recorded is left out: a unit that reads it would have to ask a daemon what it needs.
async fn stored<T>(
    core: &Core<T>,
    paths: Vec<StorePath>,
) -> Result<HashMap<StorePath, std::fs::File>, EngineError> {
    let references = core
        .cache
        .database
        .read_blocking(move |read| read.store_references(&paths))
        .await?;
    core.closures
        .insert_all(&references.clone().into_iter().collect());
    let dir = core.dir.clone();
    shikumi_parallel::blocking(move || crate::tools::open_there(references.into_keys(), &dir)).await
}

/// what the worktree's generations root, read for a build that asks the store: the paths the
/// newest generation names, and what released the read.
struct Roots {
    rooted: Vec<StorePath>,
    read: Chain,
}

/// a unit whose inputs are done: their outputs, whether any rests on a source-reads hit, and what
/// released them.
struct Ready {
    inputs: Arc<[StorePath]>,
    rests: bool,
    chain: Chain,
}

/// a unit's admission and its place for unit work, held through its work.
struct Admitted<'a> {
    admission: crate::queue::Admission<'a>,
    place: Place<'a>,
}

/// who wrote a rooted build's generation: the build itself, or the owner it named its set for.
enum Wrote {
    Itself(shikumi_outputs::Generation),
    Owner,
    /// nobody yet, since the store couldn't be reached, for the reason given. it's named for the
    /// next owner.
    Owed(String),
}

/// what a finished run left warm, set aside until every unit is done.
struct LeftWarm {
    unit: usize,
    warm: crate::warm::WarmDir,
    name: StoreName,
    /// the run's, which released it.
    chain: Chain,
    /// when it was set aside, from which it queues for the build's quiet.
    asked: Moment,
}

/// a unit's output, and whether it rests on an output a lookup found through the source-reads
/// index in this build. such an output stands for an action no sandbox ran, so whatever is built
/// on it is asserted until a derivation of that action confirms it.
struct Done {
    produced: Produced,
    rests: bool,
    /// what released the output, which releases the units that read it. none for a unit reused
    /// from the hold's answer, since every unit's start rests on what released that answer
    /// already.
    chain: Chain,
}

/// the most owned outputs waiting for the gatherer at once, however small.
const ADDS: usize = 1024;

pub(crate) async fn build<T, P>(
    core: &Arc<Core<T>>,
    plan: Arc<P>,
    trace: &Arc<Trace>,
    released: Chain,
    rooting: Option<&Rooting>,
) -> Result<Built<T::Hold>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = plan.units();
    // checking the plan walks every edge, which on a worker would hold every step queued behind
    // it there, so it's the pool's, as a step of its own.
    let mut released = released;
    let (graph, names, listing) = {
        let (plan, core) = (plan.clone(), core.clone());
        trace
            .time_step(
                &mut released,
                Step::Planning,
                None,
                shikumi_parallel::run(move || {
                    core.closures.insert_all(plan.tools().references);
                    checked(&*plan)
                }),
            )
            .await?
    };
    // held to the build's end, a no-op's included.
    let _tools = {
        let (plan, dir) = (plan.clone(), core.dir.clone());
        shikumi_parallel::blocking(move || crate::tools::open(plan.tools().paths, &dir)).await?
    };
    // the inputs a program may list, which the batch before the first compile adds rather than
    // the hold's placing beside the units.
    let listed: Arc<BTreeSet<StorePath>> = Arc::new(
        listing
            .inputs
            .iter()
            .filter_map(|&at| match &plan.inputs()[at] {
                Input::Added { address, .. } => Some(address.path().clone()),
                Input::Fetched(_) => None,
            })
            .collect(),
    );
    let mut partner = vec![None; units.len()];
    for pair in plan.pairs() {
        partner[pair.metadata] = Some(pair.codegen);
        partner[pair.codegen] = Some(pair.metadata);
    }
    let partner: Arc<[Option<usize>]> = partner.into();
    let reads = match core.owned {
        Some(_) => Reads::Disk,
        None => Reads::Store,
    };
    // the store is opened as soon as anything says the build will ask it. that's at once for a
    // build whose guards can't hold, and otherwise at the walk's first unit the index doesn't
    // know, while the walk goes on.
    let (miss, missed) = oneshot::channel::<Chain>();
    let guarded = rooting.is_some_and(|rooting| rooting.cached);
    let miss = match reads {
        // nobody asks the store, which ends the wait for someone to.
        Reads::Disk => {
            drop(miss);
            None
        }
        Reads::Store if guarded => Some(miss),
        Reads::Store => {
            let _ = miss.send(released.clone());
            None
        }
    };
    let connecting = async {
        match missed.await {
            Ok(mut chain) => {
                trace
                    .time_step(&mut chain, Step::Connect, None, core.store.open())
                    .await?;
                Ok::<_, EngineError>(Some(chain))
            }
            Err(_) => Ok(None),
        }
    };
    // the walk, the guards and, where they fail, the generations' manifests, read so they go out
    // with the query, all go on while the store opens.
    let deciding = async {
        let (walked, mut chain) = walk(core, &plan, &names, &graph, trace, &released, miss).await?;
        // what the walk found, by unit, and as the set the guards hold to the newest generation.
        // it's a pass over every unit, so it's the pool's, as a state step of its own.
        let guarded = rooting.is_some();
        let (walked, found, outputs) = trace
            .time_step(
                &mut chain,
                Step::State,
                None,
                shikumi_parallel::run(move || {
                    let found: Vec<Option<StorePath>> = walked
                        .iter()
                        .map(|walked| {
                            walked
                                .as_ref()
                                .and_then(|walked| walked.found.as_ref())
                                .map(|found| found.output().clone())
                        })
                        .collect();
                    let outputs: Option<BTreeSet<StorePath>> = if guarded {
                        found.iter().cloned().collect()
                    } else {
                        None
                    };
                    (walked, found, outputs)
                }),
            )
            .await;
        // where each found output's home is, and, for one the cache is home to, whether its
        // copy holds. that decides whether the store is asked about it at all.
        let homes = {
            let mut wanted: Vec<StorePath> = found.iter().flatten().cloned().collect();
            wanted.extend(reads.homed(plan.inputs()));
            trace
                .time_step(
                    &mut chain,
                    Step::State,
                    None,
                    homes(
                        core,
                        Arc::new(shikumi_cache::Leasing::new(core.cache.clone())),
                        wanted,
                    ),
                )
                .await?
        };
        let Some(rooting) = rooting else {
            let roots = Roots {
                rooted: Vec::new(),
                read: chain.clone(),
            };
            return Ok::<_, EngineError>(Decided::Ask {
                walked,
                chain,
                found,
                asked: Asked::Store(None),
                roots,
                homes,
            });
        };
        let local = core.store.local_roots();
        let copies = homes.copies();
        let outputs = outputs.map(|mut outputs| {
            outputs.extend(beyond(
                &*plan,
                |unit| found[unit].as_ref(),
                |path| homes.row(path),
            ));
            outputs
        });
        let guarding = rooting.generations.rooted(
            &core.dir,
            local,
            rooting.cached,
            (outputs, &copies),
            trace.waits().on_wait(),
        );
        let guard = match trace
            .time_step(&mut chain, Step::State, None, guarding)
            .await
        {
            Ok(generation) => {
                return Ok(Decided::Reused {
                    walked,
                    chain,
                    generation,
                    homes,
                });
            }
            Err(guard) => guard,
        };
        let (generations, dir) = (rooting.generations.clone(), core.dir.clone());
        let mut read = chain.clone();
        let rooted = trace
            .time_step(
                &mut read,
                Step::State,
                None,
                shikumi_parallel::blocking(move || generations.rooting(&dir)),
            )
            .await;
        Ok(Decided::Ask {
            walked,
            chain,
            found,
            asked: Asked::Store(Some(guard)),
            roots: Roots { rooted, read },
            homes,
        })
    };
    let (decided, connected) = tokio::join!(deciding, connecting);
    let (
        walked,
        mut chain,
        found,
        asked,
        Roots {
            rooted: rooted_before,
            read,
        },
        homes,
    ) = match decided? {
        Decided::Reused {
            walked,
            chain,
            generation,
            homes,
        } => {
            let mut built = reuse(
                core,
                &names,
                &graph,
                (walked, generation, homes),
                trace,
                chain,
            )
            .await?;
            built.spent.keep(graph);
            built.owed = rooting.is_some_and(|rooting| rooting.generations.has_pending());
            return Ok(built);
        }
        Decided::Ask {
            walked,
            chain,
            found,
            asked,
            roots,
            homes,
        } => (walked, chain, found, asked, roots, homes),
    };
    chain.join(&read);
    match connected? {
        Some(connected) => chain.join(&connected),
        None if reads == Reads::Disk => {}
        None => {
            trace
                .time_step(&mut chain, Step::Connect, None, core.store.open())
                .await?;
        }
    }
    let hold = Arc::new(T::Hold::default());
    // only store paths: what the cache is home to is found by its row and a stat, never held. in
    // the owned sandbox that's only a source a program may list, which the store has to have.
    let in_store = found
        .iter()
        .flatten()
        .filter(|path| !matches!(homes.at.get(*path), Some(At::Cache(_) | At::Lost)));
    let named = reads.held(plan.inputs(), &listed, in_store, &rooted_before);
    trace.held(named.iter().map(|path| core.dir.display(path)));
    let mut valid = if named.is_empty() {
        BTreeSet::new()
    } else {
        trace
            .time_step(&mut chain, Step::Hold, None, core.store.hold(&hold, &named))
            .await?
    };
    valid.extend(homes.usable().cloned());
    // what the hold's answer makes of every unit and input is a pass over each, so it's the
    // pool's, as a state step of its own. on a worker it would hold every step queued behind it
    // there, with nothing recorded.
    let Reusing {
        graph,
        valid,
        walked,
        on_disk,
        fetches,
        first,
        done,
        refreshed,
        gone,
        nodes,
        mut spent,
    } = {
        let (plan, core, trace, names, partner) = (
            plan.clone(),
            core.clone(),
            trace.clone(),
            names.clone(),
            partner.clone(),
        );
        trace
            .clone()
            .time_step(
                &mut chain,
                Step::State,
                None,
                shikumi_parallel::run(move || {
                    let answered = Answered {
                        graph,
                        valid,
                        found,
                        walked,
                    };
                    reusing(&*plan, &core, &trace, &names, &partner, answered)
                }),
            )
            .await?
    };
    let apart = crate::inputs::Apart {
        on_disk: &on_disk,
        listed: &listed,
    };
    let (added, sources_sent) = crate::inputs::add(
        &*core.store,
        plan.inputs(),
        &valid,
        apart,
        Steps::new(trace, &mut chain),
    )
    .await?;
    crate::added(trace, &core.dir, &added);
    // the daemon reads a unit's inputs from the store, so what the walk found in the cache for one
    // that runs goes there now, before a compiler that an add would have to wait out.
    let exported = if reads == Reads::Store {
        let wanted: BTreeSet<StorePath> = units
            .iter()
            .zip(&done)
            .filter(|(_, done)| done.is_none())
            .flat_map(|(unit, _)| &unit.inputs)
            .filter_map(|&input| Some(done[input].as_ref()?.produced.output.clone()))
            .filter(|output| homes.row(output).is_some())
            .collect();
        export_found(
            core,
            &hold,
            wanted.into_iter().collect(),
            Steps::new(trace, &mut chain),
        )
        .await?
    } else {
        Vec::new()
    };
    let used: Vec<StorePath> = done
        .iter()
        .flatten()
        .map(|done| &done.produced.output)
        .filter(|output| homes.row(output).is_some())
        .cloned()
        .collect();
    // a walk that reused every unit leaves the run nothing to start, so it sets nothing up: no
    // pool threads ahead, no jobserver, no RunSetup step, and its set-aside starts here.
    let runs_units = done.iter().any(Option::is_none);
    // setting up the run, from here until its units start, is a step of the build's own. no unit
    // can start before it ends, and nothing else names the time it takes.
    let setting_up = trace.now();
    // a pair the walk didn't reuse decides as one at its units' own lookups, in every executor.
    // only the owned sandbox also runs it as one process.
    let mut ends: Vec<Option<End>> = (0..units.len()).map(|_| None).collect();
    for pair in plan.pairs() {
        if done[pair.metadata].is_none() && done[pair.codegen].is_none() {
            let (wanted, told) = oneshot::channel();
            let (handoff, handed) = mpsc::channel(crate::owned::HANDOFFS);
            ends[pair.metadata] = Some(End::Metadata {
                wanted,
                handoff: handed,
            });
            ends[pair.codegen] = Some(End::Codegen {
                wanted: told,
                handoff,
                line: pair.line.clone(),
                files: pair.files.clone(),
            });
        }
    }
    // the gatherer holds an entry per output until the units are done. the channel's bound only
    // caps how many wait to be taken at once.
    let (adds, made) = mpsc::channel(ADDS);
    let (needs, needed) = mpsc::channel(ADDS);
    let jobserver = match &core.owned {
        Some(owned) if runs_units => Some(owned.pool()?),
        _ => None,
    };
    let (fetches, placed, unfetched) = reads.fetches(fetches, first);
    let leasing = Arc::clone(&homes.leasing);
    let (rows, open) = homes.into_parts();
    let shared = Arc::new(Build {
        started: core
            .started
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        heights: graph.heights.as_slice().into(),
        core: core.clone(),
        partner,
        warm_left: Mutex::new(Vec::new()),
        warming: Mutex::new(JoinSet::new()),
        warnings: Mutex::new(Vec::new()),
        leftovers: crate::warm::Leftovers::new(),
        counts: crate::warm::Counts::default(),
        plan: plan.clone(),
        names: names.clone(),
        trace: trace.clone(),
        hold,
        staging: Staging::new(core.owned.as_ref(), on_disk, leasing, graph.heights.len()),
        slots: crate::owned::Slots::default(),
        jobserver,
        placed,
        printed: Mutex::new(Vec::new()),
        unvouched: Mutex::new(Vec::new()),
        bookkeeping: Mutex::new(Bookkeeping {
            refreshed,
            gone,
            ..Bookkeeping::default()
        }),
        gaps: Arc::default(),
        idle: watch::channel(false).0,
        stored: Mutex::new(open),
        nodes: Mutex::new(nodes),
        stopping: watch::channel(false).0,
        interrupt: rooting.and_then(|rooting| rooting.interrupt.clone()),
        needs,
        handing: match (rooting, &core.owned) {
            (
                Some(Rooting {
                    owner: true,
                    generations,
                    ..
                }),
                Some(_),
            ) => Some(crate::ingest::Handing::new(generations.clone())),
            _ => None,
        },
    });
    shared.take_cached(rows);
    shared.staging.export(exported);
    let mut setting_aside = (!runs_units).then(|| start_set_aside(&shared));
    // the plan's fetches come beside the units, which wait only for the ones they read.
    let (over, units_over) = oneshot::channel::<()>();
    let placing = async {
        #[cfg(test)]
        if core.probe.stops_after_first_poll() {
            // the placing fails once the run has asked for its first wave, which stops the run
            // as any other part's failure does.
            core.probe.first_poll().await;
            return Err(EngineError::Unit {
                unit: "placing".to_owned(),
                detail: "a test planted its failure".to_owned(),
            });
        }
        bring(&shared, fetches, &valid, units_over, chain.clone()).await
    };
    // every part runs to its end, and the first to fail stops the rest, so the build returns
    // that failure only once every task it started has ended.
    let first = std::sync::OnceLock::new();
    let failing = |part: usize| {
        let (first, stopping) = (&first, &shared.stopping);
        move |halt: Halt| {
            if let Halt::Failed(_) = halt {
                let _ = first.set(part);
                stopping.send_replace(true);
            }
            halt
        }
    };
    // the blocking pool's threads for the units' jobs are started inside set-up. run-setup's end
    // is what lets the units start, so a wait for the threads after it would be a lateness of
    // theirs that nothing names.
    if runs_units {
        #[cfg(test)]
        shared.core.probe.hold_set_up().await;
        shikumi_parallel::start_ahead(jobs_in_flight(&shared.core)).await;
    }
    let window = if runs_units {
        // the registration is a commit, so it's in before the first compiler starts.
        if let Some(rooting) = rooting {
            rooting.registered.landed().await?;
        }
        Some(open_window(&shared).await?)
    } else {
        None
    };
    // from here until every unit is done, the build's quiet is held.
    let units_from = trace.now();
    let mut ready = chain.clone();
    let set_up = runs_units
        .then(|| trace.step(&mut ready, Step::RunSetup, None, setting_up, units_from))
        .flatten();
    let (ran, added, placed) = tokio::join!(
        async {
            let batch = Batch {
                sources: crate::inputs::listed_sources(plan.inputs(), &listing.inputs, &valid),
                listing,
                unfetched,
            };
            let running = run(&shared, &graph, done, walked, ends, (adds, batch), &ready);
            // the reserve's readings go on while the units run, and end with them.
            let ran = match shared.staging.reserve() {
                Some(reserve) => tokio::select! {
                    ran = running => ran,
                    () = reserve.watch() => unreachable!("the reserve's watch never returns"),
                },
                None => running.await,
            };
            let _ = over.send(());
            ran.map_err(failing(0))
        },
        async { gather(&shared, made, needed).await.map_err(failing(1)) },
        async {
            placing
                .await
                .map_err(|error| failing(2)(Halt::Failed(error)))
        },
    );
    // the last compiler has ended, so removals may run again.
    drop(window);
    let (downloaded, placed) = match placed {
        Ok(downloaded) => (downloaded, Ok(())),
        Err(error) => (crate::homing::Downloaded::default(), Err(error)),
    };
    if downloaded.waited > 0 {
        shared.warn(format!(
            "{} of the build's downloads went to disk rather than memory, so each waited until none \
             of its compilers ran",
            downloaded.waited
        ));
    }
    let (filled, drained) = (shared.staging.filled(), shared.staging.why_drained());
    // a build asked to stop saves what its units finished before it says it was interrupted. the
    // hand-over below gives it to the cache, and the warm work keeps what their runs left.
    let mut saved = None;
    let built = match (ran, added, placed) {
        (Ok(ran), Ok(added), Ok(())) => Ok((ran, added)),
        (Err(Halt::Interrupted), Ok(gathered), Ok(())) => {
            saved = Some(gathered);
            Err(EngineError::Interrupted)
        }
        (ran, added, placed) => {
            let mut halts = [ran.err(), added.err(), placed.err()];
            let part = *first
                .get()
                .expect("a part stops only once another has failed");
            match halts[part].take() {
                Some(Halt::Failed(error)) => Err(error),
                _ => unreachable!("the first part to fail recorded its failure"),
            }
        }
    };
    // a build whose units ran and made nothing sets its run directories aside once they're done,
    // which is all that releases it, so its job starts here, before the warm work and the end
    // work below, and waits on neither. its span starts as the job does.
    let made_nothing =
        saved.is_none() && matches!(&built, Ok((_, gathered)) if gathered.made.is_empty());
    if setting_aside.is_none() && made_nothing {
        setting_aside = Some(start_set_aside(&shared));
    }
    // every unit is done, so what their runs left warm is kept now, and joined, and what it left
    // given back, however the units ended. a failed build's keeps finish before it returns, and
    // its warnings go with its error.
    let left = std::mem::take(
        &mut *shared
            .warm_left
            .lock()
            .expect("no panic holds what the build's runs left warm"),
    );
    let quiet = trace.now();
    #[cfg(test)]
    shared.core.probe.hold_for_set_aside().await;
    // a build that hands over hands each run's keep to the worktree's owner with its key's lock,
    // so the build returns without it. the owner keeps them once it holds what the build handed
    // it.
    let mut keeps = Vec::new();
    let hands_keeps =
        built.is_ok() && hands_at_end(&shared) && left.iter().any(|left| left.warm.in_slot());
    // a wait for the worktree's ingest lock, which another build's owner may hold, holds up
    // everything after it here: the warm work, the hand-over and the build's end, which each
    // name it.
    let mut begun = Chain::of(Vec::new());
    if hands_keeps
        && let Some(handing) = &shared.handing
        && let Err(error) = handing.begin(Steps::new(&shared.trace, &mut begun)).await
    {
        shared.warn(format!("handing the runs' sessions to the owner: {error}"));
    }
    let handed_begun = hands_keeps
        && shared
            .handing
            .as_ref()
            .is_some_and(crate::ingest::Handing::begun);
    let mut handed_warm = Vec::new();
    for LeftWarm {
        unit,
        mut warm,
        name,
        mut chain,
        asked,
    } in left
    {
        let handed = if handed_begun { warm.hand(&name) } else { None };
        if let Some(keep) = handed {
            keeps.push(keep);
            handed_warm.push(warm);
            continue;
        }
        chain.queued(Resource::Quiet, asked, quiet);
        chain.join(&begun);
        shared.finish_warm(unit, warm, chain);
    }
    // what's left of each handed warm directory is freed on the data-parallel pool, starting now,
    // beside the hand-over and the warm work. the leftovers go back only once it's freed.
    // docs/architecture/scheduling.md ("What a worker never frees") says why for both.
    let freeing = shikumi_parallel::free(handed_warm);
    let mut warming = std::mem::take(
        &mut *shared
            .warming
            .lock()
            .expect("no panic holds the build's warming"),
    );
    let mut warmed = Chain::of(Vec::new());
    while let Some(joined) = warming.join_next().await {
        match joined {
            Ok(chain) => warmed.join(&chain),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                unreachable!("warming is aborted only when the build is dropped: {error}")
            }
        }
    }
    let giving_back = async {
        freeing.await;
        shared.leftovers.give_back(&shared.warnings).await;
    };
    // what set the run directories aside waits for: the units, done, and what the gatherer
    // published, which the build's own chain names only further on.
    let aside_after = chain.clone();
    let handing_over = async {
        let mut setting_aside = setting_aside;
        // a set-aside started at the walk's end for a build that then stopped or failed still
        // ends before the build does. the made-nothing branch below takes its own.
        if !made_nothing && let Some(started) = setting_aside.take() {
            let (_, set_aside) = ended(started).await;
            if let Err(error) = set_aside {
                shared.warn(format!(
                    "setting the build's run directories aside: {error}"
                ));
            }
        }
        if let Some(saved) = saved {
            // the stopped run left no unit done to name, so its end is the wait for the
            // build's quiet, which the hand-over is the first work after.
            let mut released = aside_after.clone();
            released.join(&saved.chain);
            released.join(&warmed);
            released.join_all(saved.made.iter().map(|adding| &adding.chain));
            if let Some(set_up) = set_up {
                released.wait_for(set_up);
            }
            released.queued(Resource::Quiet, units_from, quiet);
            let (handed, span) = trace
                .time_async(
                    Step::State,
                    None,
                    released.released(),
                    hand_over(&shared, saved.made, &downloaded.rows, &mut spent),
                )
                .await;
            if handed.is_err() {
                home_downloads(&shared, &downloaded.rows).await;
            }
            return (handed.and(Err(EngineError::Interrupted)), span);
        }
        match built {
            Ok((done, mut gathered)) if !gathered.made.is_empty() => {
                // what each output's run released, and its wait for the build's quiet, which the
                // hand-over is the first work of. joining every output's chain and finding the
                // last one sent is a pass over every output, so it's worked out on the pool.
                let made = std::mem::take(&mut gathered.made);
                let joining = shikumi_parallel::run({
                    let (mut released, warmed) = (gathered.chain.clone(), warmed.clone());
                    move || {
                        released.join(&warmed);
                        released.join_all(made.iter().map(|adding| &adding.chain));
                        let last = made
                            .iter()
                            .map(|adding| adding.sent)
                            .max_by_key(|sent| sent.ns());
                        (released, last, made)
                    }
                });
                let (mut released, last, made) = joining.await;
                if let Some(last) = last {
                    released.queued(Resource::Quiet, last, quiet);
                }
                let (handed, span) = trace
                    .time_async(
                        Step::State,
                        None,
                        released.released(),
                        hand_over(&shared, made, &downloaded.rows, &mut spent),
                    )
                    .await;
                if handed.is_err() {
                    home_downloads(&shared, &downloaded.rows).await;
                }
                (handed.map(|rows| (done, gathered, rows)), span)
            }
            Ok((done, gathered)) => {
                // a build that made nothing hands nothing over. what's left of its run
                // directories goes aside whole, off every unit's path, for its engine to remove.
                let mut after = aside_after;
                after.join_all(
                    std::iter::once(&gathered.chain).chain(done.iter().map(|done| &done.chain)),
                );
                let started = setting_aside.expect(
                    "a build that made nothing started its set-aside at its walk's end or as its \
                     units ended",
                );
                let (start_ns, set_aside) = ended(started).await;
                let span = trace.record(
                    Step::SetAside,
                    None,
                    after.released(),
                    start_ns,
                    trace.now(),
                );
                if let Err(error) = set_aside {
                    shared.warn(format!(
                        "setting the build's run directories aside: {error}"
                    ));
                }
                let rows = home_downloads(&shared, &downloaded.rows).await;
                (Ok((done, gathered, rows)), span)
            }
            // whatever became of the units, what the build downloaded is the next one's too.
            Err(error) => {
                home_downloads(&shared, &downloaded.rows).await;
                (Err(error), None)
            }
        }
    };
    let ((), (built, handed)) = tokio::join!(giving_back, handing_over);
    // a row names each now, so nothing else has to keep them.
    downloaded.release();
    chain.join(&begun);
    if let Some(span) = handed {
        chain.wait_for(span);
    }
    // from here to the tidy and the rooting the build takes itself apart on this thread, with
    // nothing to wait for, as a span of its own.
    let ending = trace.now();
    // a failed build may have run something, whatever it returns.
    let ran = match &built {
        Ok((done, ..)) => done
            .iter()
            .any(|unit| matches!(unit.produced.outcome, Outcome::Ran { .. })),
        Err(_) => true,
    };
    let Build {
        hold,
        warnings,
        counts,
        slots,
        printed,
        unvouched,
        bookkeeping,
        stored,
        nodes,
        placed,
        handing,
        staging,
        ..
    } = Arc::into_inner(shared).expect("every task of the build has finished");
    // the units are done, so nothing binds what the lease kept.
    let found_cached = staging.take_cached();
    drop(staging);
    // a pass over every unit to free, which a worker would pay before rooting.
    spent.keep((nodes, placed));
    let mut bookkeeping = bookkeeping
        .into_inner()
        .expect("no panic holds the build's bookkeeping");
    bookkeeping.used = used;
    let mut printed = printed
        .into_inner()
        .expect("no panic holds what the build's programs printed");
    printed.sort_by_key(|(unit, _)| *unit);
    let unwatched = slots.unwatched();
    // the slots end in one job of the blocking pool, which nothing here waits for.
    drop(slots);
    let mut warnings = warnings
        .into_inner()
        .expect("no panic holds the build's warnings");
    warnings.extend(asserted_builds(
        unvouched
            .into_inner()
            .expect("no panic holds why the build's outputs aren't vouched for"),
        &names,
    ));
    let (done, sent, source_bytes, homed, published) = match built {
        Ok((done, gathered, rows)) => {
            let Gathered {
                sent,
                listed_sent,
                chain: published,
                ..
            } = gathered;
            (done, sent, sources_sent + listed_sent, rows, published)
        }
        Err(error) => {
            // the tidy bounds the sessions the warm work kept, as a build that succeeded does. it
            // waits for every unit to end, since a build that didn't finish its units has no
            // output of each to say so.
            chain.join(&warmed);
            if let Some(set_up) = set_up {
                chain.wait_for(set_up);
            }
            chain.queued(Resource::Quiet, units_from, quiet);
            let (tidied, ()) = tokio::join!(tidy(core, trace, &chain, ran), spent.free());
            warnings.extend(tidied.warning);
            if warnings.is_empty() {
                return Err(error);
            }
            return Err(EngineError::Warned {
                error: Box::new(error),
                warnings,
            });
        }
    };
    // what each unit released, its result, the cache's rows and the outputs the cache is home to
    // are each a pass over every unit or output, so they're worked out on the pool, and the
    // build's chain joins what the units released in one step.
    let collecting = shikumi_parallel::run(move || {
        let mut homed = homed;
        let mut released = Chain::of(Vec::new());
        released.join_all(std::iter::once(&published).chain(done.iter().map(|done| &done.chain)));
        let mut done: Vec<Produced> = done.into_iter().map(|done| done.produced).collect();
        // only an output a unit ran for was sent.
        for produced in done.iter_mut() {
            if matches!(produced.outcome, Outcome::Ran { .. })
                && let Some(sent) = sent.get(&produced.output)
            {
                produced.sent = *sent;
            }
        }
        // the hand-over gave a row for each output it took and none for one the build found.
        let handed: Vec<StorePath> = homed.keys().cloned().collect();
        // the rows of the outputs the build found in the cache, beside those it handed over,
        // are every unit output whose home is the cache.
        for (path, row) in found_cached {
            homed.entry(path).or_insert(row);
        }
        let local: BTreeSet<StorePath> = homed.keys().cloned().collect();
        (released, done, (handed, homed), local)
    });
    let (released, done, (handed, homed), local) = collecting.await;
    let homed = Arc::new(homed);
    chain.join(&released);
    // the sessions are tidied while the outputs are rooted, since neither reads the other.
    // the tidy bounds the sessions the warm work kept.
    chain.join(&warmed);
    trace.step(&mut chain, Step::Results, None, ending, trace.now());
    let tidied_after = chain.clone();
    let tidying = tidy(core, trace, &tidied_after, ran);
    // what the rooting names is worked out on the pool, as the build's `results` work.
    // docs/architecture/scheduling.md ("What a worker never frees") says why. the units come
    // back for the build's result. a generation whose store part stays is written by files
    // alone, here. one whose store part changed asks the store, which is the owner's work where
    // the build may leave it one, and the build's own otherwise.
    let generations = rooting.map(|rooting| rooting.generations.clone());
    let rooting = async {
        let Some(rooting) = rooting else {
            return Ok::<_, EngineError>((done, None));
        };
        let named_by = plan.clone();
        let rows = Arc::clone(&homed);
        let naming = shikumi_parallel::run(move || {
            let mut outputs: BTreeSet<StorePath> = done
                .iter()
                .map(|produced| produced.output.clone())
                .collect();
            outputs.extend(beyond(
                &*named_by,
                |unit| done.get(unit).map(|produced| &produced.output),
                |path| rows.get(path),
            ));
            let live = shikumi_outputs::Rooted::new(outputs, |path| local.contains(path));
            let found: BTreeSet<StorePath> = rooted_before
                .into_iter()
                .filter(|path| valid.contains(path))
                .collect();
            (done, live, found)
        });
        let mut rooted = chain.clone();
        let (done, live, found) = trace
            .time_step(&mut rooted, Step::Results, None, naming)
            .await;
        // a program may be run the moment the build returns, so the sources a placed one names are
        // there before it does.
        let sources = named_sources(plan.inputs(), &live);
        let missing = named_missing(core, &sources, &hold, Steps::new(trace, &mut rooted)).await;
        let unreached = missing.as_ref().err().map(ToString::to_string);
        let named: Vec<String> = sources
            .iter()
            .map(|source| core.dir.display(&source.path))
            .collect();
        // the build's roots are what the worktree's registration guards, so nothing is rooted
        // before it lands.
        rooting.registered.landed().await?;
        // a build whose handing began holds the worktree's ingest lock already, through another
        // open file, which a second take of the lock would wait on forever.
        let locked = match &handing {
            Some(handing) if handing.begun() => None,
            _ => Some(
                crate::ingest::ingest_lock(&rooting.generations, Steps::new(trace, &mut rooted))
                    .await?,
            ),
        };
        // a build that handed its runs' keeps to the owner starts one anyway, so it leaves the
        // generation to it too, off the build's own path.
        let by_files = if keeps.is_empty() {
            trace.rooted(live.store_part().iter().map(|path| core.dir.display(path)));
            trace
                .time_step(
                    &mut rooted,
                    Step::RootingFiles,
                    None,
                    rooting.generations.write_rooted(
                        &core.dir,
                        &live,
                        shikumi_outputs::Asking::<T>::Files {
                            local: core.store.local_roots(),
                        },
                        trace.waits().on_wait(),
                    ),
                )
                .await?
        } else {
            None
        };
        let wrote = match (by_files, &handing) {
            (Some(written), _) => Wrote::Itself(written.generation),
            (None, Some(handing)) => {
                handing.root(live, sources).await?;
                Wrote::Owner
            }
            (None, None) => {
                let written = crate::ingest::write_generation(
                    &*core.store,
                    &core.dir,
                    &rooting.generations,
                    live.clone(),
                    &found,
                    &hold,
                    Steps::new(trace, &mut rooted),
                )
                .await;
                match written {
                    Ok(generation) => Wrote::Itself(generation),
                    // what the owned sandbox made is in the cache whatever the store does, so the
                    // build is done and its roots are owed.
                    Err(EngineError::Transport(error)) if core.owned.is_some() => {
                        crate::ingest::owe(&rooting.generations, live, sources).await?;
                        Wrote::Owed(error.to_string())
                    }
                    Err(error) => return Err(error),
                }
            }
        };
        if matches!(wrote, Wrote::Itself(_)) {
            crate::ingest::supersede(&rooting.generations).await?;
        }
        drop(locked);
        spent.keep(found);
        let mut owing = Vec::new();
        if let Some(why) = unreached {
            owing.push(format!(
                "{} couldn't be added to the store, and a program the build placed names it, so \
                 running it may miss that source until a later build adds it: {why}",
                named.join(" and ")
            ));
        }
        if let Wrote::Owed(why) = &wrote {
            owing.push(format!(
                "the store couldn't be reached to root what the build placed, so a collection may take \
                 what it needs until a later build reaches the store: {why}"
            ));
        }
        Ok((done, Some((wrote, rooted, owing))))
    };
    let refreshing = refresh(core, trace, &tidied_after, bookkeeping);
    // the rooting is polled first, so its work is on the pool before the tidy's job is started.
    // a start finding no blocking thread idle makes one under the pool's lock, on this thread
    // (tokio 1.54.1, runtime/blocking/pool.rs, `Spawner::spawn_task`). there's no checkpoint
    // here, since `results` waits on this join and the WAL is left to the worktree's owner.
    let (rooted, tidied, refreshed) = tokio::join!(rooting, tidying, refreshing);
    refreshed?;
    warnings.extend(tidied.warning);
    let (done, generation) = rooted?;
    let rooted_by = match generation {
        None => RootedBy::Nothing,
        Some((wrote, rooted, owing)) => {
            chain = rooted;
            warnings.extend(owing);
            match wrote {
                Wrote::Itself(generation) if keeps.is_empty() => RootedBy::Generation(generation),
                Wrote::Itself(generation) => RootedBy::Owner {
                    keeps,
                    written: Some(generation),
                },
                Wrote::Owner => RootedBy::Owner {
                    keeps,
                    written: None,
                },
                Wrote::Owed(_) if keeps.is_empty() => RootedBy::Nothing,
                Wrote::Owed(_) => RootedBy::Owner {
                    keeps,
                    written: None,
                },
            }
        }
    };
    // the build returns once both the rooting and the tidy are done, so what follows it waits on
    // both.
    if let Some(span) = tidied.span {
        chain.wait_for(span);
    }
    let owes = generations.is_some_and(|generations| generations.has_pending());
    record_partners(core, &*plan, &done).await?;
    let irreproducible = irreproducible(core, trace, &names, &done).await?;
    Ok(Built {
        owed: owes,
        irreproducible,
        units: done,
        asked,
        source_bytes,
        rooted_by,
        cached: Arc::unwrap_or_clone(homed),
        handed,
        warnings,
        filled,
        drained,
        seeds: counts.seeds(),
        reused: counts.reused.into_inner(),
        unwatched,
        printed,
        chain,
        hold: Arc::into_inner(hold).expect("every task that held paths has finished"),
        stored: stored
            .into_inner()
            .expect("no panic holds the build's open outputs"),
        spent: {
            spent.keep(graph);
            spent
        },
    })
}

/// starts setting `shared`'s run directories aside on the blocking pool, the job reading the
/// clock as it starts, for the set-aside's span.
fn start_set_aside<T, P>(
    shared: &Arc<Build<T, P>>,
) -> shikumi_parallel::Started<(u64, std::io::Result<()>)>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let aside = shared.clone();
    shikumi_parallel::start_blocking(move || {
        #[cfg(test)]
        aside.core.probe.set_aside_has_started();
        (monotonic_ns(), aside.staging.set_aside())
    })
}

/// a started set-aside's end: when its job started and what it did. a panic in it carries on
/// here.
async fn ended(
    started: shikumi_parallel::Started<(u64, std::io::Result<()>)>,
) -> (u64, std::io::Result<()>) {
    match started.await {
        Ok(ended) => ended,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// opens the build's compile window, which its caller closes once every unit has ended. past the
/// compile lock's gate, and before any unit starts, the build's lease comes to cover the whole
/// cache, so no unit's lookup writes to it beside the compilers.
async fn open_window<T, P>(
    shared: &Build<T, P>,
) -> Result<shikumi_state::locks::Compiling, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let (locks, leasing) = (shared.core.locks.clone(), shared.staging.leasing());
    let on_wait = shared.trace.waits().on_wait();
    shikumi_parallel::blocking(move || {
        let failed = |path: PathBuf| move |source| EngineError::Io { path, source };
        let window = locks
            .compiling(on_wait)
            .map_err(failed(locks.file(shikumi_state::locks::Name::Compile)))?;
        leasing
            .cover_everything()
            .map_err(failed(leasing.dir().leases()))?;
        Ok(window)
    })
    .await
}

/// hands what the units made to the cache, in the steps [`shikumi_cache::HandOver`] holds. its one
/// transaction writes, for each output:
///
/// - its row, with the stats of its copy as its run left it, and beside them `downloaded`'s;
/// - its provenance record, homed in the cache;
/// - its action index entry;
/// - what its run read.
///
/// so a row never names a copy that isn't there. a path whose row an earlier build left with a
/// whole copy keeps that row. so two builds that make one output leave one copy, and each is given
/// the copy that stays. a node is cached as its unit's output is, and recorded nowhere else, since
/// no action made it. what this reads and builds that grows with the outputs goes to `spent`.
async fn hand_over<T, P>(
    shared: &Arc<Build<T, P>>,
    made: Vec<Adding>,
    downloaded: &[shikumi_cache::Cached],
    spent: &mut Spent,
) -> Result<BTreeMap<StorePath, shikumi_cache::Cached>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let core = &shared.core;
    let name = shikumi_state::unique_name("");
    let runs = core.handed.join(&name);
    let making = core.handed.clone();
    shikumi_parallel::blocking(move || making.iter().try_for_each(std::fs::create_dir_all))
        .await
        .map_err(|source| EngineError::Io {
            path: core.handed.dir.clone(),
            source,
        })?;
    // the made outputs' paths, where each lands in the cache and their records are each a pass
    // over every output, so they're worked out on the pool.
    let gathering = shikumi_parallel::run({
        let (shared, runs) = (Arc::clone(shared), runs.clone());
        move || {
            let mut made = made;
            let outputs: Vec<StorePath> = made
                .iter()
                .map(|adding| adding.staged.address.path().clone())
                .collect();
            let handed: HashMap<StorePath, PathBuf> = shared
                .staging
                .handable(&outputs, &runs)
                .into_iter()
                .collect();
            let records = Records::of(&mut made, shikumi_state::Home::Cache);
            (made, outputs, handed, records)
        }
    });
    let (made, outputs, handed, records) = gathering.await;
    // each copy's stats walk its tree, and a build makes thousands, so they're the pool's.
    let mut rows = shikumi_parallel::run(move || {
        made.into_par_iter()
            .filter_map(|adding| {
                let path = adding.staged.address.path().clone();
                let front = handed.get(&path)?.clone();
                let stats = shikumi_cache::CopyStats::of(&adding.staged.written);
                Some(
                    stats
                        .map(|stats| shikumi_cache::Cached {
                            nar_hash: adding.staged.nar_hash,
                            bytes: adding.staged.nar_size,
                            references: adding
                                .staged
                                .address
                                .references()
                                .iter()
                                .cloned()
                                .collect(),
                            stats,
                            front: Some(front),
                            path,
                        })
                        .map_err(|source| EngineError::Io {
                            path: adding.staged.written.clone(),
                            source,
                        }),
                )
            })
            .collect::<Result<Vec<_>, _>>()
    })
    .await?;
    spent.keep(outputs);
    let paths: Vec<StorePath> = rows.iter().map(|row| row.path.clone()).collect();
    rows.extend_from_slice(downloaded);
    let handing = shikumi_cache::HandOver {
        cache: core.cache.clone(),
        dirs: runs.iter().cloned().collect(),
        rows,
    };
    let moving = shared.clone();
    let now = core.cache.database.now_ms();
    let forgetting = shared
        .bookkeeping
        .lock()
        .expect("no panic holds the build's bookkeeping")
        .forgetting();
    let (rows, times) = handing
        .run(
            move || {
                let moved = moving.staging.hand_over(&runs);
                moved.map_err(|(path, source)| EngineError::Io { path, source })
            },
            move |write| {
                forgetting.write(write, now)?;
                records.write(write, now)?;
                write.touch_warm(&paths, now)
            },
        )
        .await?;
    // what another build's lookup can see of these records begins with this commit's end.
    shared.trace.committed(times.queue.0, times.commit);
    Ok(rows)
}

/// a build whose guards all held: every unit reuses what the walk found, which the worktree's
/// newest generation roots and the disk holds, so nothing runs and the store isn't asked. the
/// source-reads records it took are refreshed, as any reuse refreshes them, and what the walk
/// made goes to the caller as spent.
async fn reuse<T>(
    core: &Arc<Core<T>>,
    names: &[UnitName],
    graph: &Graph,
    (walked, generation, homes): (Vec<Option<Walked>>, shikumi_outputs::Generation, Homes),
    trace: &Trace,
    chain: Chain,
) -> Result<Built<T::Hold>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
{
    // taking each unit's output from what the walk found is a pass over every unit, so it's the
    // pool's, as a state step of its own, beside the tidy, which reads none of it.
    let taking = {
        let order = graph.order.clone();
        let mut taken = chain.clone();
        async move {
            let (units, refreshed, walked) = trace
                .time_step(
                    &mut taken,
                    Step::State,
                    None,
                    shikumi_parallel::run(move || {
                        let mut units: Vec<Option<Produced>> =
                            (0..walked.len()).map(|_| None).collect();
                        let mut refreshed = Vec::new();
                        for &unit in &order {
                            let found = walked[unit]
                                .as_ref()
                                .and_then(|walked| walked.found.as_ref())
                                .expect("every unit was found when the guards hold");
                            if let Found::SourceReads {
                                key,
                                output,
                                due: true,
                            } = found
                            {
                                refreshed.push((*key, output.clone()));
                            }
                            units[unit] = Some(Produced {
                                output: found.output().clone(),
                                outcome: Outcome::Reused,
                                sent: 0,
                            });
                        }
                        let units: Vec<Produced> = units
                            .into_iter()
                            .map(|unit| unit.expect("the order names every unit"))
                            .collect();
                        (units, refreshed, walked)
                    }),
                )
                .await;
            trace.units(names.iter().map(|name| (name.clone(), Outcome::Reused)));
            let bookkeeping = Bookkeeping {
                refreshed,
                ..Bookkeeping::default()
            };
            refresh(core, trace, &taken, bookkeeping).await?;
            Ok::<_, EngineError>((units, walked, taken))
        }
    };
    let tidying = tidy(core, trace, &chain, false);
    let (taken, tidied) = tokio::join!(taking, tidying);
    let (units, walked, chain) = taken?;
    let warnings: Vec<String> = tidied.warning.into_iter().collect();
    let (rows, open) = homes.into_parts();
    Ok(Built {
        irreproducible: Vec::new(),
        units,
        asked: Asked::Guards,
        source_bytes: 0,
        rooted_by: RootedBy::Generation(generation),
        cached: rows.into_iter().collect(),
        handed: Vec::new(),
        owed: false,
        seeds: Seeds::default(),
        filled: false,
        drained: None,
        reused: 0,
        warnings,
        unwatched: None,
        printed: Vec::new(),
        chain,
        hold: T::Hold::default(),
        stored: open,
        spent: {
            let mut spent = Spent::default();
            spent.keep(walked);
            spent
        },
    })
}

/// `plan`'s units checked and laid out, with each one's name as its spans and outcome name it.
fn checked<P: Plan>(plan: &P) -> Result<(Graph, Arc<[UnitName]>, Listing), EngineError> {
    let units = plan.units();
    let graph = Graph::new(units, plan.pairs(), |unit| plan.cost(unit))?;
    let listing = Listing::new(units, plan.inputs(), plan.listed(), |unit| {
        plan.compiles(unit)
    })?;
    let names = units
        .iter()
        .map(|unit| {
            UnitName::new(unit.name.as_str())
                .map_err(|error| EngineError::Plan(format!("a unit's name: {error}")))
        })
        .collect::<Result<_, _>>()?;
    Ok((graph, names, listing))
}

/// one unit's lookup in a group: what it was made from, and what the lookup found for it.
struct Hit {
    unit: usize,
    inputs: Vec<StorePath>,
    recipe: Option<Recipe>,
    key: Option<Sha256>,
    found: Option<Found>,
}

/// what the walk has taken of the groups it has joined, which a group reads while it runs.
#[derive(Clone)]
struct Taken {
    /// what a lookup found for each unit, once the walk has taken its group.
    found: Arc<[OnceLock<Found>]>,
    /// each unit's pair, by its place among the plan's.
    pair_of: Arc<[Option<usize>]>,
}

/// for each of `outputs`, a metadata and a codegen output, whether the codegen output's compile
/// recorded that metadata output as its partner. if it did, one compile made both. it's one
/// indexed read for each.
async fn one_compile(
    database: &Database,
    outputs: Vec<(StorePath, StorePath)>,
) -> Result<Vec<bool>, EngineError> {
    let codegens: Vec<StorePath> = outputs.iter().map(|(_, codegen)| codegen.clone()).collect();
    let partners = database
        .read_blocking(move |read| read.partners(&codegens))
        .await?;
    Ok(outputs
        .iter()
        .map(|(metadata, codegen)| partners.get(codegen) == Some(metadata))
        .collect())
}

/// keeps a pair's hits only where both units have one, in this group or one the walk has already
/// taken, and [`one_compile`] says one compile made the two. any other hit of a pair is dropped,
/// so the pair runs, as one, from this build's actions. it looks only at the pairs of the group's
/// own units. why, and what it costs, is docs/architecture/cutoff.md, "Pairs are reused whole".
async fn paired_hits<T, P>(
    core: &Core<T>,
    plan: &P,
    taken: &Taken,
    hits: &mut [Hit],
) -> Result<(), EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let here: HashMap<usize, usize> = hits
        .iter()
        .enumerate()
        .map(|(at, hit)| (hit.unit, at))
        .collect();
    let found = |unit: usize| -> Option<&Found> {
        match here.get(&unit) {
            Some(&at) => hits[at].found.as_ref(),
            None => taken.found[unit].get(),
        }
    };
    let mut pairs: Vec<usize> = hits
        .iter()
        .filter_map(|hit| taken.pair_of[hit.unit])
        .collect();
    pairs.sort_unstable();
    pairs.dedup();
    let mut checks = Vec::new();
    let mut dropped = Vec::new();
    for pair in pairs.into_iter().map(|at| &plan.pairs()[at]) {
        match (found(pair.metadata), found(pair.codegen)) {
            (None, None) => {}
            (Some(metadata), Some(codegen)) => checks.push((
                pair.clone(),
                metadata.output().clone(),
                codegen.output().clone(),
            )),
            _ => dropped.push(pair.clone()),
        }
    }
    // most groups have no pair found, and read nothing for it.
    let disagree: Vec<Pair> = if checks.is_empty() {
        Vec::new()
    } else {
        let outputs = checks
            .iter()
            .map(|(_, metadata, codegen)| (metadata.clone(), codegen.clone()))
            .collect();
        let whole = one_compile(&core.cache.database, outputs).await?;
        checks
            .into_iter()
            .zip(whole)
            .filter(|(_, whole)| !whole)
            .map(|((pair, _, _), _)| pair)
            .collect()
    };
    for pair in dropped.into_iter().chain(disagree) {
        for unit in [pair.metadata, pair.codegen] {
            if let Some(&at) = here.get(&unit) {
                hits[at].found = None;
            }
        }
    }
    Ok(())
}

/// what a build writes that none of its units reads, kept until none of its compilers runs.
#[derive(Debug, Default)]
struct Bookkeeping {
    /// the source-reads records reused that are due for a refresh.
    refreshed: Vec<(Sha256, StorePath)>,
    /// the source-reads records whose output is lost.
    gone: Vec<(Sha256, StorePath)>,
    /// the index's entries whose output is lost, that output by its derivation. forgotten, each
    /// leaves room for what the unit's run records, which an entry worth more would otherwise keep
    /// from it.
    lost: BTreeMap<StorePath, StorePath>,
    /// what each unit built as a derivation read.
    reads: Vec<(Sha256, SourceReads)>,
    /// the outputs of Shikumi's cache the build reused.
    used: Vec<StorePath>,
}

impl Bookkeeping {
    /// what has to be forgotten before the build's own records are written.
    fn forgetting(&mut self) -> Self {
        Self {
            gone: std::mem::take(&mut self.gone),
            lost: std::mem::take(&mut self.lost),
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        let Self {
            refreshed,
            gone,
            lost,
            reads,
            used,
        } = self;
        refreshed.is_empty()
            && gone.is_empty()
            && lost.is_empty()
            && reads.is_empty()
            && used.is_empty()
    }

    fn write(
        &self,
        write: &shikumi_state::Write<'_>,
        now_ms: i64,
    ) -> Result<(), shikumi_state::StateError> {
        let lost: Vec<(StorePath, StorePath)> = self
            .lost
            .iter()
            .map(|(derivation, output)| (derivation.clone(), output.clone()))
            .collect();
        write.forget_actions(&lost)?;
        write.forget_source_reads(&self.gone)?;
        write.refresh_source_reads(&self.refreshed, now_ms)?;
        write.record_source_reads(&self.reads, now_ms)?;
        write.touch_warm(&self.used, now_ms)
    }
}

/// writes `bookkeeping` as one write released by `chain`. a use is written only where the last one
/// recorded is older than the state's grain.
///
/// a no-op records no use. what it reuses is in the worktree's newest generation, which eviction
/// leaves alone, and the build that wrote that generation recorded them.
async fn refresh<T: StoreTransport>(
    core: &Core<T>,
    trace: &Trace,
    chain: &Chain,
    mut bookkeeping: Bookkeeping,
) -> Result<(), EngineError> {
    let now = core.cache.database.now_ms();
    if !bookkeeping.used.is_empty() {
        let used = std::mem::take(&mut bookkeeping.used);
        bookkeeping.used = core
            .cache
            .database
            .read_blocking(move |read| read.stale_uses(&used, now))
            .await?;
    }
    if bookkeeping.is_empty() {
        return Ok(());
    }
    let mut written = chain.clone();
    trace
        .time_step(
            &mut written,
            Step::State,
            None,
            core.cache
                .database
                .write_blocking(move |write| bookkeeping.write(write, now)),
        )
        .await?;
    Ok(())
}

/// records `downloaded` in the cache for a build with no hand-over to record them in, a row each
/// naming its copy where it was downloaded. a commit that fails costs the next build the downloads
/// and this one nothing.
async fn home_downloads<T, P>(
    shared: &Build<T, P>,
    downloaded: &[shikumi_cache::Cached],
) -> BTreeMap<StorePath, shikumi_cache::Cached>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    if downloaded.is_empty() {
        return BTreeMap::new();
    }
    let handing = shikumi_cache::HandOver {
        cache: shared.core.cache.clone(),
        dirs: Vec::new(),
        rows: downloaded.to_vec(),
    };
    match handing.run(|| Ok::<_, EngineError>(()), |_| Ok(())).await {
        Ok((rows, _)) => rows,
        Err(error) => {
            shared.warn(format!("keeping what the build downloaded: {error}"));
            BTreeMap::new()
        }
    }
}

/// the sources of `inputs` that `live` has in the store, with the trees the worktree keeps them in.
fn named_sources(
    inputs: &[Input],
    live: &shikumi_outputs::Rooted,
) -> Vec<shikumi_outputs::NamedSource> {
    let stored = live.store_part();
    inputs
        .iter()
        .filter_map(|input| match input {
            Input::Added {
                address,
                tree: Some(tree),
                ..
            } if stored.contains(address.path()) => Some(shikumi_outputs::NamedSource {
                path: address.path().clone(),
                tree: tree.path().to_owned(),
                lock: tree.lock().to_owned(),
            }),
            _ => None,
        })
        .collect()
}

/// which of `sources` are on disk in the store `local` reads.
async fn on_disk(
    local: shikumi_transport::LocalRoots,
    sources: &[shikumi_outputs::NamedSource],
) -> BTreeSet<StorePath> {
    let paths: Vec<StorePath> = sources.iter().map(|source| source.path.clone()).collect();
    shikumi_parallel::blocking(move || {
        paths
            .into_iter()
            .filter(|path| std::fs::symlink_metadata(local.on_disk(path)).is_ok())
            .collect()
    })
    .await
}

/// adds those of `sources` that aren't on disk in the store, once none of the build's compilers
/// runs. with every one there, the store isn't asked.
async fn named_missing<T: StoreTransport + Send + Sync + 'static>(
    core: &Core<T>,
    sources: &[shikumi_outputs::NamedSource],
    hold: &T::Hold,
    mut steps: Steps<'_>,
) -> Result<(), EngineError> {
    let there = match core.store.local_roots() {
        Some(local) => on_disk(local, sources).await,
        None => BTreeSet::new(),
    };
    let missing: Vec<StorePath> = sources
        .iter()
        .map(|source| source.path.clone())
        .filter(|path| !there.contains(path))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let valid = steps
        .time(Step::Hold, core.store.hold(hold, &missing))
        .await?;
    let known: BTreeSet<StorePath> = there.into_iter().chain(valid).collect();
    let adding = crate::ingest::add_named(&*core.store, &core.dir, sources, &known);
    let added = steps.time(Step::SourceAdd, adding).await?;
    crate::added(steps.trace, &core.dir, &added);
    match sources
        .iter()
        .find(|source| !known.contains(&source.path) && !added.contains(&source.path))
    {
        Some(source) => Err(EngineError::Io {
            path: source.tree.clone(),
            source: std::io::Error::other("the source changed as the build ran"),
        }),
        None => Ok(()),
    }
}

/// what a worktree's generation has beside its units' outputs, whose rows `row` gives:
///
/// - each of the plan's fetched inputs the cache holds, so no eviction makes the next build
///   download it again;
/// - what each output the plan places names in the store, itself or through others the cache holds.
fn beyond<'a, P: Plan>(
    plan: &P,
    output: impl Fn(usize) -> Option<&'a StorePath>,
    row: impl Fn(&StorePath) -> Option<&'a shikumi_cache::Cached>,
) -> BTreeSet<StorePath> {
    let mut beyond: BTreeSet<StorePath> = crate::inputs::fetched(plan.inputs())
        .filter(|path| row(path).is_some())
        .cloned()
        .collect();
    let mut named: Vec<&StorePath> = plan
        .placed()
        .iter()
        .filter_map(|&unit| output(unit))
        .filter(|output| row(output).is_some())
        .collect();
    let mut seen: HashSet<&StorePath> = named.iter().copied().collect();
    while let Some(path) = named.pop() {
        match row(path) {
            Some(row) => named.extend(row.references.iter().filter(|path| seen.insert(path))),
            None => {
                beyond.insert(path.clone());
            }
        }
    }
    beyond
}

/// tidies the worktree's sessions once a build is done with them, as warm-state bookkeeping
/// released by `chain`. `ran` says whether the build ran a unit. what goes wrong comes back as a
/// warning, beside the tidy's span.
async fn tidy<T>(core: &Core<T>, trace: &Trace, chain: &Chain, ran: bool) -> Tidied {
    let Some(owned) = core.owned.as_ref() else {
        return Tidied::default();
    };
    let (tidied, span) = trace
        .time_async(
            Step::IncrementalState,
            None,
            chain.released(),
            owned.warm.tidy(ran),
        )
        .await;
    Tidied {
        warning: tidied
            .err()
            .map(|error| format!("tidying the worktree's sessions: {error}")),
        span,
    }
}

/// what a build says, once, of the units it built as derivations whose builds don't vouch for their
/// outputs: how many, and the first in the plan with why.
fn asserted_builds(
    mut unvouched: Vec<(usize, crate::Unvouched)>,
    names: &[UnitName],
) -> Option<String> {
    unvouched.sort_by_key(|(unit, _)| *unit);
    let ((unit, why), rest) = unvouched.split_first()?;
    let name = &names[*unit];
    Some(match rest.len() {
        0 => format!("{name}'s output can't be shared yet: {why}"),
        1 => format!("the outputs of {name} and 1 other unit can't be shared yet: {why}"),
        more => format!("the outputs of {name} and {more} other units can't be shared yet: {why}"),
    })
}

/// what tidying a build's sessions said, and its span, for what waits on it.
#[derive(Debug, Default)]
struct Tidied {
    warning: Option<String>,
    span: Option<SpanId>,
}

/// each unit whose inputs the index knows, made into its action and derivation and looked up, in
/// groups as docs/architecture/cutoff.md ("A build's walk") says. `released` releases the first
/// group, the units with no inputs, and each group's lookup the groups it releases. the first
/// lookup with a unit the index doesn't know says so through `miss`, since the build will then
/// ask the store. returns what released the walk's last answer beside what it found.
async fn walk<T, P>(
    core: &Arc<Core<T>>,
    plan: &Arc<P>,
    names: &Arc<[UnitName]>,
    graph: &Graph,
    trace: &Arc<Trace>,
    released: &Chain,
    mut miss: Option<oneshot::Sender<Chain>>,
) -> Result<(Vec<Option<Walked>>, Chain), EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = plan.units();
    let mut walked: Vec<Option<Walked>> = (0..units.len()).map(|_| None).collect();
    // how many of each unit's inputs the index named an output for.
    let mut found = vec![0usize; units.len()];
    // a later group reads its units' inputs from what the walk took on the pool. a unit names
    // every library below it, so its inputs are copied there, not on a worker the steps need.
    let mut pair_of = vec![None; units.len()];
    for (at, pair) in plan.pairs().iter().enumerate() {
        pair_of[pair.metadata] = Some(at);
        pair_of[pair.codegen] = Some(at);
    }
    let taken = Taken {
        found: (0..units.len()).map(|_| OnceLock::new()).collect(),
        pair_of: pair_of.into(),
    };
    let mut groups = JoinSet::new();
    let start = |groups: &mut JoinSet<_>, ready: Vec<usize>, chain: Chain| {
        if !ready.is_empty() {
            groups.spawn(trace.watched(group(
                core.clone(),
                plan.clone(),
                (names.clone(), trace.clone()),
                taken.clone(),
                ready,
                chain,
            )));
        }
    };
    let first = (0..units.len())
        .filter(|&unit| units[unit].inputs.is_empty())
        .collect();
    start(&mut groups, first, released.clone());
    let mut chain = released.clone();
    while let Some(joined) = groups.join_next().await {
        let (hits, looked) = match joined {
            Ok(answered) => answered?,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        };
        if hits.iter().any(|hit| hit.found.is_none())
            && let Some(miss) = miss.take()
        {
            let _ = miss.send(looked.clone());
        }
        let mut ready = Vec::new();
        for Hit {
            unit,
            inputs,
            recipe,
            key,
            found: hit,
        } in hits
        {
            if let Some(hit) = &hit {
                let _ = taken.found[unit].set(hit.clone());
                for &dependent in &graph.dependents[unit] {
                    found[dependent] += 1;
                    if found[dependent] == units[dependent].inputs.len() {
                        ready.push(dependent);
                    }
                }
            }
            walked[unit] = Some(Walked {
                inputs,
                recipe,
                key,
                found: hit,
                chain: looked.clone(),
            });
        }
        start(&mut groups, ready, looked.clone());
        chain = looked;
    }
    Ok((walked, chain))
}

/// one group of the walk: its units made side by side on the data-parallel pool, then looked up
/// together once the last is made, then its pairs' hits checked. returns each unit's hit and what
/// released the group's last step.
async fn group<T, P>(
    core: Arc<Core<T>>,
    plan: Arc<P>,
    (names, trace): (Arc<[UnitName]>, Arc<Trace>),
    taken: Taken,
    ready: Vec<usize>,
    released: Chain,
) -> Result<(Vec<Hit>, Chain), EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let made = {
        let (plan, dir, trace, names, taken) = (
            plan.clone(),
            core.dir.clone(),
            trace.clone(),
            names.clone(),
            taken.found.clone(),
        );
        let asked = trace.now();
        shikumi_parallel::run(move || {
            ready
                .into_par_iter()
                .map(|unit| {
                    // a unit waits for a thread of the pool, once the group's other units have
                    // every one.
                    let mut chain = released.clone();
                    let granted = monotonic_ns();
                    chain.queued(Resource::Core, asked, granted);
                    let inputs: Vec<StorePath> = plan.units()[unit]
                        .inputs
                        .iter()
                        .map(|&input| {
                            taken[input]
                                .get()
                                .map(|found| found.output().clone())
                                .expect("a unit is ready once every input has an indexed output")
                        })
                        .collect();
                    let derived = derive(
                        &*plan,
                        &names[unit],
                        &dir,
                        unit,
                        &inputs,
                        &trace,
                        &mut chain,
                    );
                    trace.hold(&names[unit], Resource::Core, granted, monotonic_ns());
                    let (recipe, key, made) = derived?;
                    Ok((unit, inputs, recipe, key, made))
                })
                .collect::<Result<Vec<_>, EngineError>>()
        })
        .await?
    };
    // the lookup waits for the group's last unit to be made. a group none of whose synthesis
    // the trace kept is one recorded after the trace finished, which names no release.
    let last = made
        .iter()
        .filter_map(|(.., (span, end))| Some((span.as_ref().copied()?, *end)))
        .max_by_key(|&(_, end)| end)
        .map(|(span, _)| span);
    let wanted: Vec<_> = made
        .iter()
        .filter_map(|(_, _, recipe, _, _)| match recipe {
            Recipe::Run(ran) => Some((ran.drv.path().clone(), None)),
            Recipe::Write(_) => None,
        })
        .collect();
    let mut looked = last.map_or_else(Chain::start, Chain::after);
    // a group of nodes alone asks the index nothing.
    let mut actions = HashMap::new();
    let mut by_derivation = None;
    if !wanted.is_empty() {
        let ((found, _), at) =
            look_up_timed(Steps::new(&trace, &mut looked), &core, wanted).await?;
        actions = found;
        by_derivation = Some(at);
    }
    let missed = |recipe: &Recipe, actions: &HashMap<StorePath, StorePath>| match recipe {
        Recipe::Run(ran) => !actions.contains_key(ran.drv.path()),
        Recipe::Write(_) => false,
    };
    // only the units the index missed need their source-reads keys, made side by side and looked
    // up in one more read.
    let mut reads = HashMap::new();
    let mut by_key = None;
    let mut made = made;
    if made
        .iter()
        .any(|(_, _, recipe, _, _)| missed(recipe, &actions))
    {
        let (plan, tracing, released, indexed) =
            (plan.clone(), trace.clone(), looked.clone(), actions.clone());
        let asked = tracing.now();
        let keyed_at;
        let names = names.clone();
        (made, keyed_at) = shikumi_parallel::run(move || {
            let keyed_at = std::sync::Mutex::new(Vec::new());
            made.par_iter_mut()
                .filter(|(_, _, recipe, _, _)| missed(recipe, &indexed))
                .for_each(|(unit, inputs, recipe, key, _)| {
                    let Recipe::Run(ran) = recipe else {
                        return;
                    };
                    let action = &ran.action;
                    let mut chain = released.clone();
                    let granted = monotonic_ns();
                    chain.queued(Resource::Core, asked, granted);
                    *key = keyed(
                        &*plan,
                        &names[*unit],
                        *unit,
                        inputs,
                        action,
                        &tracing,
                        &mut chain,
                    );
                    tracing.hold(&names[*unit], Resource::Core, granted, monotonic_ns());
                    keyed_at
                        .lock()
                        .expect("no panic holds the keys' spans")
                        .push(chain);
                });
            (
                made,
                keyed_at
                    .into_inner()
                    .expect("no panic holds the keys' spans"),
            )
        })
        .await;
        let wanted: Vec<_> = made
            .iter()
            .filter_map(|(_, _, recipe, key, _)| match recipe {
                Recipe::Run(ran) => key.map(|key| (ran.drv.path().clone(), Some(key))),
                Recipe::Write(_) => None,
            })
            .collect();
        if !wanted.is_empty() {
            looked.join_all(&keyed_at);
            let ((_, found), at) =
                look_up_timed(Steps::new(&trace, &mut looked), &core, wanted).await?;
            reads = found;
            by_key = Some(at);
        }
    }
    // finding each unit in the lookup's answer, and reading its pairs' partner rows, is a state
    // step of the group's own, which the units it releases wait for, and no other group does.
    let checking = trace.now();
    let now = core.cache.database.now_ms();
    let mut hits: Vec<Hit> = made
        .into_iter()
        .map(|(unit, inputs, recipe, key, _)| {
            let found = match &recipe {
                Recipe::Run(ran) => find(
                    &*plan,
                    unit,
                    &ran.drv,
                    key.as_ref(),
                    &mut actions,
                    &reads,
                    now,
                ),
                Recipe::Write(written) => Some(Found::Written(written.address.path().clone())),
            };
            Hit {
                unit,
                inputs,
                recipe: Some(recipe),
                key,
                found,
            }
        })
        .collect();
    paired_hits(&*core, &*plan, &taken, &mut hits).await?;
    for hit in &hits {
        let Some(recipe) = &hit.recipe else { continue };
        // a node asks nothing. a unit was in the runs' read only with a key.
        let reads = match recipe {
            Recipe::Run(_) => [by_derivation, hit.key.as_ref().and(by_key)],
            Recipe::Write(_) => [None, None],
        };
        record_lookup(
            &trace,
            &names[hit.unit],
            Lookup {
                recipe,
                key: hit.key.as_ref(),
                found: hit.found.as_ref(),
                reads,
            },
        );
    }
    trace.step(&mut looked, Step::State, None, checking, trace.now());
    // a found unit's action and derivation go on the pool, where they were made, so the walk
    // keeps one group's at a time, not the build's. a node stays, since reuse reads what it names.
    let let_go: Vec<Box<Ran>> = hits
        .iter_mut()
        .filter(|hit| hit.found.is_some())
        .filter_map(|hit| match hit.recipe.take() {
            Some(Recipe::Run(ran)) => Some(ran),
            kept => {
                hit.recipe = kept;
                None
            }
        })
        .collect();
    drop(shikumi_parallel::free(let_go));
    Ok((hits, looked))
}

/// what [`derive`] makes of a unit: its recipe, no source-reads key yet, which [`keyed`] makes
/// once a lookup misses, and its synthesis's span with when that ended, as a monotonic-clock
/// reading.
type Derived = (Recipe, Option<Sha256>, (Option<SpanId>, u64));

/// what the walk found and the hold answered, which [`reusing`] takes.
struct Answered {
    graph: Graph,
    valid: BTreeSet<StorePath>,
    found: Vec<Option<StorePath>>,
    walked: Vec<Option<Walked>>,
}

/// what a build makes of the hold's answer before any unit runs, which [`reusing`] works out.
struct Reusing {
    graph: Graph,
    valid: BTreeSet<StorePath>,
    walked: Vec<Option<Walked>>,
    on_disk: HashMap<StorePath, HeldBy>,
    /// the plan's fetches that aren't there yet, by output, and those a unit about to run reads.
    fetches: HashMap<StorePath, StoreDerivation>,
    first: BTreeSet<StorePath>,
    /// each unit reused here.
    done: Vec<Option<Done>>,
    refreshed: Vec<(Sha256, StorePath)>,
    gone: Vec<(Sha256, StorePath)>,
    nodes: HashMap<StorePath, Arc<Reach>>,
    spent: Spent,
}

/// what a build makes of the hold's answer:
///
/// - every unit the walk found whose output the hold says is valid, and whose inputs are reused
///   too, reused;
/// - the inputs kept on disk, and those the store lacks;
/// - the nodes the walk made, each with what it reaches.
fn reusing<P: Plan, T>(
    plan: &P,
    core: &Core<T>,
    trace: &Trace,
    names: &[UnitName],
    partner: &[Option<usize>],
    answered: Answered,
) -> Result<Reusing, EngineError> {
    let Answered {
        graph,
        valid,
        found,
        mut walked,
    } = answered;
    let units = plan.units();
    // an input the owned sandbox shows from its tree isn't added before the units, and names no
    // other path, so a run's closure never asks the store about it.
    let on_disk = crate::inputs::on_disk(plan.inputs(), core.owned.is_some());
    for path in on_disk.keys() {
        core.closures.insert(path.clone(), &BTreeSet::new());
    }
    let fetches = crate::inputs::unfetched(plan.inputs(), &valid);
    if core.owned.is_some() {
        // a fetched file refers to nothing.
        for path in crate::inputs::fetched(plan.inputs()) {
            core.closures.insert(path.clone(), &BTreeSet::new());
        }
    }
    let mut usable: Vec<bool> = found
        .iter()
        .map(|found| found.as_ref().is_some_and(|output| valid.contains(output)))
        .collect();
    // a pair's hit is reused only beside its partner's output, which the walk checked is its own
    // compile's. without it, the partner runs from this build's action while the hit stands for
    // another compile.
    for (unit, partner) in partner.iter().enumerate() {
        if let Some(partner) = *partner
            && !usable[partner]
        {
            usable[unit] = false;
        }
    }
    let mut done: Vec<Option<Done>> = (0..units.len()).map(|_| None).collect();
    let mut refreshed = Vec::new();
    for &unit in &graph.order {
        let inputs = &units[unit].inputs;
        if !usable[unit] || !inputs.iter().all(|&input| done[input].is_some()) {
            continue;
        }
        let output = found[unit].clone().expect("a usable unit was found");
        let by_reads = match walked[unit]
            .as_ref()
            .and_then(|walked| walked.found.as_ref())
        {
            Some(Found::SourceReads { key, due, .. }) => {
                if *due {
                    refreshed.push((*key, output.clone()));
                }
                true
            }
            _ => false,
        };
        trace.unit(&names[unit], Outcome::Reused);
        done[unit] = Some(Done {
            produced: Produced {
                output,
                outcome: Outcome::Reused,
                sent: 0,
            },
            rests: by_reads
                || inputs
                    .iter()
                    .any(|&input| done[input].as_ref().is_some_and(|done| done.rests)),
            chain: Chain::of(Vec::new()),
        });
    }
    // a paired unit not reused here never takes a source-reads hit later. one whose output the
    // store has lost is forgotten, as a unit's own lookup forgets it.
    let mut gone = Vec::new();
    for (unit, walked) in walked.iter_mut().enumerate() {
        if partner[unit].is_some()
            && done[unit].is_none()
            && let Some(walked) = walked
            && let Some(Found::SourceReads { key, output, .. }) = &walked.found
        {
            if !valid.contains(output) {
                gone.push((*key, output.clone()));
            }
            walked.found = None;
        }
    }
    // the nodes the walk made, which a run reading one is shown the named inputs of, in the
    // graph's order, so each finds the nodes it names. a node's references are what it names, so
    // a run's closure never asks the store for them.
    let mut nodes: HashMap<StorePath, Arc<Reach>> = HashMap::new();
    for &unit in &graph.order {
        if let Some(Walked {
            recipe: Some(Recipe::Write(written)),
            ..
        }) = &walked[unit]
        {
            let path = written.address.path().clone();
            core.closures
                .insert(path.clone(), written.address.references());
            let reach = Reach::of(&path, written.node.clone(), &nodes)?;
            nodes.insert(path, reach);
        }
    }
    // nothing reads what the walk made of a unit reused here again. it goes to the caller with
    // the rest the build spent. freed where `run` ends, it would hold the gatherer's worker for
    // as long.
    let mut spent = Spent::default();
    spent.keep(
        walked
            .iter_mut()
            .zip(&done)
            .filter(|(_, done)| done.is_some())
            .filter_map(|(walked, _)| walked.take())
            .collect::<Vec<_>>(),
    );
    let first = walked
        .iter()
        .flatten()
        .filter_map(|walked| match &walked.recipe {
            Some(Recipe::Run(ran)) => Some(ran.action.inputs()),
            _ => None,
        })
        .flatten()
        .filter(|input| fetches.contains_key(*input))
        .cloned()
        .collect();
    Ok(Reusing {
        graph,
        valid,
        walked,
        on_disk,
        fetches,
        first,
        done,
        refreshed,
        gone,
        nodes,
        spent,
    })
}

/// a unit made into everything it's looked up by, or the node it is, timed as the unit's
/// synthesis, a step of `chain`'s sequence.
fn derive<P: Plan>(
    plan: &P,
    name: &UnitName,
    dir: &StoreDir,
    unit: usize,
    inputs: &[StorePath],
    trace: &Trace,
    chain: &mut Chain,
) -> Result<Derived, EngineError> {
    let start = monotonic_ns();
    let node = plan
        .node(unit, inputs)
        .map_err(|message| EngineError::Plan(format!("node {name}: {message}")))?;
    let recipe = match node {
        Some(node) => Recipe::Write(Written::new(dir, name, node)?),
        None => {
            let action = plan
                .action(unit, inputs)
                .map_err(|message| EngineError::Plan(format!("unit {name}: {message}")))?;
            let drv = action.derivation(dir)?;
            Recipe::Run(Box::new(Ran { action, drv }))
        }
    };
    let end = monotonic_ns();
    let span = trace.step(chain, Step::DrvSynthesis, Some(name), start, end);
    Ok((recipe, None, (span, end)))
}

/// a unit's source-reads key, made only once the action index has missed it, since a hit never
/// reads it. it's a step of `chain`'s sequence.
fn keyed<P: Plan>(
    plan: &P,
    name: &UnitName,
    unit: usize,
    inputs: &[StorePath],
    action: &Action,
    trace: &Trace,
    chain: &mut Chain,
) -> Option<Sha256> {
    let start = monotonic_ns();
    let key = plan.source_reads_key(unit, inputs, action);
    trace.step(chain, Step::ReadsKey, Some(name), start, monotonic_ns());
    key
}

/// a unit the walk didn't look up, decided on a thread of the pool. that's its recipe, then for
/// an action the index's output for it. once the index misses it, it's also its source-reads key
/// and that key's runs. each is a step of `chain`'s sequence. the lookups are reads of a few rows,
/// made in place rather than on the blocking pool, whose wake back would be one more hand-back.
/// a paired unit (`alone` false) reads only the action index. a pair's source-reads hits are the
/// walk's, which keeps them only for both units at once ([`paired_hits`]).
fn decision<P: Plan>(
    plan: &P,
    database: &Database,
    (name, dir, trace): (&UnitName, &StoreDir, &Trace),
    unit: usize,
    inputs: &[StorePath],
    alone: bool,
    chain: &mut Chain,
) -> Result<(Recipe, Option<Sha256>, Option<Found>), EngineError> {
    let (recipe, _, _) = derive(plan, name, dir, unit, inputs, trace, chain)?;
    let Recipe::Run(ran) = recipe else {
        return Ok((recipe, None, None));
    };
    let looking = |wanted: &[(StorePath, Option<Sha256>)], chain: &mut Chain| {
        let start = monotonic_ns();
        let looked = database.read(|read| looked_up(read, wanted));
        let end = monotonic_ns();
        trace.step(chain, Step::State, Some(name), start, end);
        looked.map(|looked| (looked, (start, end)))
    };
    let ((mut actions, _), by_derivation) = looking(&[(ran.drv.path().clone(), None)], chain)?;
    // the key's made only once the index misses, as the walk makes it, since it hashes every
    // argument and input of the action.
    let key = match actions.contains_key(ran.drv.path()) {
        true => None,
        false => keyed(plan, name, unit, inputs, &ran.action, trace, chain),
    };
    let looked = key.filter(|_| alone);
    let (reads, by_key) = match looked {
        Some(looked) => {
            let ((_, reads), at) = looking(&[(ran.drv.path().clone(), Some(looked))], chain)?;
            (reads, Some(at))
        }
        None => (HashMap::new(), None),
    };
    let found = find(
        plan,
        unit,
        &ran.drv,
        looked.as_ref(),
        &mut actions,
        &reads,
        database.now_ms(),
    );
    let recipe = Recipe::Run(ran);
    record_lookup(
        trace,
        name,
        Lookup {
            recipe: &recipe,
            key: key.as_ref(),
            found: found.as_ref(),
            reads: [Some(by_derivation), by_key],
        },
    );
    Ok((recipe, key, found))
}

/// one lookup of a unit, as its trace line records it.
struct Lookup<'a> {
    /// what the unit was made into, whose derivation the line names.
    recipe: &'a Recipe,
    key: Option<&'a Sha256>,
    found: Option<&'a Found>,
    /// when its action-index and runs' reads ran, as monotonic-clock readings, each none where
    /// that read wasn't made.
    reads: [Option<(u64, u64)>; 2],
}

fn record_lookup(
    trace: &Trace,
    name: &UnitName,
    Lookup {
        recipe,
        key,
        found,
        reads,
    }: Lookup<'_>,
) {
    let derivation = match recipe {
        Recipe::Run(ran) => Some(ran.drv.path().to_string()),
        Recipe::Write(_) => None,
    };
    let key = key.map(Sha256::to_hex);
    let found = match found {
        Some(Found::Action(_)) => LookupFound::Action,
        Some(Found::SourceReads { .. }) => LookupFound::SourceReads,
        Some(Found::Written(_)) => LookupFound::Written,
        None => LookupFound::Missed,
    };
    trace.lookup(name, (derivation.as_deref(), key.as_deref()), found, reads);
}

/// every unit not reused yet, each started as its own task once its inputs are done, with what
/// the walk made of it and `held`, what released the build's hold, whose answer each unit's
/// start rests on. the first failure returns at once, and dropping the set aborts every other
/// unit's task. `adds` goes to each task, and the gatherer ends once the last one is dropped, with
/// this call.
async fn run<T, P>(
    shared: &Arc<Build<T, P>>,
    graph: &Graph,
    mut done: Vec<Option<Done>>,
    walked: Vec<Option<Walked>>,
    ends: Vec<Option<End>>,
    (adds, batch): (mpsc::Sender<Adding>, Batch),
    held: &Chain,
) -> Result<Vec<Done>, Halt>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = shared.plan.units();
    let pool_at_start = shikumi_parallel::blocking_threads();
    let threads_at_start = shikumi_parallel::thread::counts();
    let mut stopping = shared.stopping.subscribe();
    // a unit that waits for the batch is held back while it's ready and the batch hasn't landed,
    // with where it was found ready, and started once it has, released by the batch's add. what
    // released the batch is `landed`, which a run with nothing listed, or with no unit left to
    // wait for it, starts with. a build whose waiting units were all reused asks for none.
    let Batch {
        listing,
        sources,
        mut unfetched,
    } = batch;
    let waits_left = |done: &[Option<Done>]| {
        (0..units.len()).any(|unit| listing.waits[unit] && done[unit].is_none())
    };
    let mut sources = Some(sources);
    let mut is_listed = vec![false; units.len()];
    for &unit in &listing.units {
        is_listed[unit] = true;
    }
    let mut listed_left = (0..units.len())
        .filter(|&unit| is_listed[unit] && done[unit].is_none())
        .count();
    let mut landed: Option<Chain> =
        (!listing.batches() || !waits_left(&done)).then(|| held.clone());
    let mut asked: Option<oneshot::Receiver<Chain>> = None;
    let mut waiting: Vec<usize> = units
        .iter()
        .map(|unit| unit.inputs.iter().filter(|&&i| done[i].is_none()).count())
        .collect();
    // the units known to read each fetch that isn't there, each counted among what it waits for.
    let mut readers: HashMap<StorePath, Vec<usize>> = HashMap::new();
    for (unit, walked) in walked.iter().enumerate() {
        if let Some(Walked {
            recipe: Some(Recipe::Run(ran)),
            ..
        }) = walked
            && done[unit].is_none()
        {
            for input in ran
                .action
                .inputs()
                .iter()
                .filter(|input| unfetched.paths.contains(*input))
            {
                readers.entry(input.clone()).or_default().push(unit);
                waiting[unit] += 1;
            }
        }
    }
    let mut tasks = JoinSet::new();
    let mut unstarted = Unstarted {
        walked,
        ends,
        pending: AskedFirsts::new(units.len()),
        held_back: Vec::new(),
        polled: (None, 0),
    };
    // the channel the grants come on holds one for each unit, so a grant never waits for room.
    let (granting, mut grants) = mpsc::channel(units.len().max(1));
    // starts `unit`, whose inputs are `done`, released by `from` beside them.
    let start = |unit: usize,
                 started_in: FoundIn,
                 from: &Chain,
                 done: &[Option<Done>],
                 unstarted: &mut Unstarted,
                 tasks: &mut UnitTasks| {
        let gathering = monotonic_ns();
        let mut rests = false;
        let mut chain = from.clone();
        let inputs: Arc<[StorePath]> = units[unit]
            .inputs
            .iter()
            .map(|&input| {
                let done = done[input]
                    .as_ref()
                    .expect("a unit starts once its inputs are done");
                rests |= done.rests;
                done.produced.output.clone()
            })
            .collect();
        chain.join_all(units[unit].inputs.iter().map(|&input| {
            &done[input]
                .as_ref()
                .expect("a unit starts once its inputs are done")
                .chain
        }));
        // an input that gave other bytes than the index named makes this a different action.
        let walked = unstarted.walked[unit].take();
        let mut walked = walked.and_then(|walked| walked.kept(&inputs));
        let end = unstarted.ends[unit].take();
        let ready = Ready {
            inputs,
            rests,
            chain,
        };
        // a unit whose first act is admission is asked for here, as it's found ready, and given
        // its task at its grant. docs/architecture/scheduling.md ("Admission") says which units
        // those are, and why.
        let started = StartedBy {
            started_in,
            gathering,
            asked: None,
        };
        if end.is_none()
            && let Some(run) = FirstRun::taken(&mut walked)
        {
            let priority = shared.priority(unit);
            shared.trace.height(&shared.names[unit], priority.height);
            let asked = shared.trace.now();
            shared.core.admission.ask_for(priority, unit, &granting);
            unstarted.pending.ask(
                unit,
                AskedFirst {
                    ready,
                    run,
                    asked,
                    started,
                },
            );
            return;
        }
        let (owner, adds) = (shared.clone(), adds.clone());
        let work = async move { owner.decide(unit, ready, walked, end, &adds).await };
        spawn_unit(shared, unit, started, work, tasks);
    };
    // starts a unit the run finds ready, or holds it back where it waits for a batch that hasn't
    // `landed`.
    let ready = |unit: usize,
                 landed: &Option<Chain>,
                 done: &[Option<Done>],
                 unstarted: &mut Unstarted,
                 tasks: &mut UnitTasks| {
        let found = unstarted.found();
        match landed {
            None if listing.waits[unit] => unstarted.held_back.push((unit, found)),
            landed => {
                let from = landed.as_ref().unwrap_or(held);
                start(unit, found, from, done, unstarted, tasks);
            }
        }
    };
    for unit in 0..units.len() {
        if done[unit].is_none() && waiting[unit] == 0 {
            ready(unit, &landed, &done, &mut unstarted, &mut tasks);
        }
    }
    if landed.is_none() && listed_left == 0 {
        let sources = sources.take().expect("the batch is asked for once");
        asked = Some(ask_batch(shared, &listing.units, &done, sources, held).await);
    }
    #[cfg(test)]
    {
        let found = (0..units.len())
            .filter(|&unit| done[unit].is_none() && waiting[unit] == 0)
            .count();
        shared
            .core
            .probe
            .first_polled(found, shared.core.admission.waiting());
    }
    let mut interrupt = shared.interrupt.clone();
    let interrupted = async {
        match interrupt.as_mut() {
            Some(interrupt) => drop(interrupt.wait_for(|asked| *asked).await),
            None => std::future::pending().await,
        }
    };
    tokio::pin!(interrupted);
    loop {
        let idle = tasks.is_empty() && unstarted.pending.outstanding == 0;
        if idle && unstarted.held_back.is_empty() && readers.is_empty() {
            break;
        }
        // with nothing else to run, what's fetched with no compiler running can be.
        shared
            .idle
            .send_if_modified(|was| std::mem::replace(was, idle) != idle);
        let joined = tokio::select! {
            Some(joined) = tasks.join_next() => joined,
            told = async {
                match asked.as_mut() {
                    Some(asked) => asked.await,
                    None => std::future::pending().await,
                }
            }, if asked.is_some() => {
                asked = None;
                // the gatherer drops what tells this only as the build fails, and that failure is
                // the build's.
                let Ok(from) = told else {
                    drop_asks(&mut grants, &shared.core.admission);
                    drain(&mut tasks).await;
                    return Err(Halt::Stopped);
                };
                shared.staging.read_from_store(
                    listing
                        .units
                        .iter()
                        .map(|&unit| {
                            done[unit]
                                .as_ref()
                                .expect("the batch landed once every listed unit was done")
                                .produced
                                .output
                                .clone()
                        })
                        .collect(),
                );
                for (unit, found) in std::mem::take(&mut unstarted.held_back) {
                    start(unit, found, &from, &done, &mut unstarted, &mut tasks);
                }
                landed = Some(from);
                continue;
            }
            Some(path) = unfetched.landing.recv() => {
                for reader in readers.remove(&path).unwrap_or_default() {
                    waiting[reader] -= 1;
                    if waiting[reader] == 0 {
                        ready(reader, &landed, &done, &mut unstarted, &mut tasks);
                    }
                }
                continue;
            }
            Some((unit, permit)) = grants.recv() => {
                let granted = shared.trace.now();
                let asked = unstarted
                    .pending
                    .take(unit)
                    .expect("a grant names a unit this task asked for and hasn't given a task");
                let started = StartedBy {
                    asked: Some((asked.asked.ns(), granted.ns())),
                    ..asked.started
                };
                let (owner, adds) = (shared.clone(), adds.clone());
                let work = async move { owner.granted(unit, asked, (permit, granted), &adds).await };
                spawn_unit(shared, unit, started, work, &mut tasks);
                continue;
            }
            // the answer holds the watch's read lock, which can't be held across an await on a
            // runtime whose tasks move between workers, so it goes before the drain (tokio
            // 1.54.1, sync/watch.rs, `Ref`, a std `RwLockReadGuard`, which isn't `Send`).
            () = async { drop(stopping.wait_for(|stop| *stop).await) } => {
                drop_asks(&mut grants, &shared.core.admission);
                drain(&mut tasks).await;
                return Err(Halt::Stopped);
            }
            () = &mut interrupted => {
                // the compilers stop at once. with the units gone, the gatherer saves what they
                // finished.
                drop_asks(&mut grants, &shared.core.admission);
                drain(&mut tasks).await;
                return Err(Halt::Interrupted);
            }
        };
        let (unit, result) = match joined {
            Ok(finished) => finished,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                unreachable!("a build's tasks are aborted only when it's dropped: {error}")
            }
        };
        let finished = match result {
            Ok(finished) => finished,
            Err(error) => {
                // every other unit is stopped and waited for, so what each held, warm state
                // included, is back with the build before the failure returns.
                drop_asks(&mut grants, &shared.core.admission);
                drain(&mut tasks).await;
                return Err(Halt::Failed(error));
            }
        };
        shared
            .trace
            .unit(&shared.names[unit], finished.produced.outcome);
        done[unit] = Some(finished);
        if is_listed[unit] {
            listed_left -= 1;
            if listed_left == 0 && landed.is_none() && waits_left(&done) {
                let sources = sources.take().expect("the batch is asked for once");
                asked = Some(ask_batch(shared, &listing.units, &done, sources, held).await);
            }
        }
        for &dependent in &graph.dependents[unit] {
            waiting[dependent] -= 1;
            if waiting[dependent] == 0 && done[dependent].is_none() {
                ready(dependent, &landed, &done, &mut unstarted, &mut tasks);
            }
        }
    }
    drop(adds);
    if let Some((start, end)) = pool_at_start.zip(shikumi_parallel::blocking_threads())
        && let (Ok(threads_at_start), Ok(threads_at_end)) =
            (u32::try_from(start), u32::try_from(end))
    {
        shared.trace.blocking_pool(shikumi_trace::BlockingPool {
            threads_at_start,
            threads_at_end,
        });
    }
    let threads_at_end = shikumi_parallel::thread::counts();
    shared.trace.threads(shikumi_trace::Threads {
        started: threads_at_end.started - threads_at_start.started,
        live_at_start: threads_at_start.live,
        live_at_end: threads_at_end.live,
    });
    Ok(done
        .into_iter()
        .map(|done| done.expect("every unit of a checked plan runs"))
        .collect())
}

/// the most blocking jobs the build's units have in flight at once, which the engine's queues bound
/// whatever the plan's size. each of these starts one job at a time:
///
/// - an admitted unit, until its slot's grant gives its admission back;
/// - a unit holding a place for unit work, as a node's write does.
///
/// a unit holding a slot has two. one is its program's run, whose slot starts jobs of its own. the
/// other is the hand-over of the output its program releases part way (crate::owned, the run
/// joined with `hand`).
fn jobs_in_flight<T>(core: &crate::Core<T>) -> usize {
    core.admission
        .count()
        .saturating_add(core.units.count())
        .saturating_add(core.slots.count().saturating_mul(2))
}

impl<T, P> Build<T, P>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    /// hands back what unit `unit`'s program printed for the user, for the build to show.
    fn show(&self, unit: usize, printed: String) {
        if !printed.trim().is_empty() {
            self.printed
                .lock()
                .expect("no panic holds what the build's programs printed")
                .push((unit, printed));
        }
    }

    /// says `warning` once the build ends, beside its result or its error.
    fn warn(&self, warning: String) {
        self.warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .push(warning);
    }

    /// whether `error`, unit `name`'s in memory, failed for want of room there, as
    /// [`Staging::ran_out`] reads it. if so, every run that starts from now goes to disk, and the
    /// unit's trace line says it ran out.
    fn ran_out(&self, error: &EngineError, name: &UnitName) -> bool {
        let Some(why) = self.staging.ran_out(error) else {
            return false;
        };
        self.staging.fill();
        self.trace.ran_out(name, why);
        true
    }

    /// the unit reused on `found`, whose output the store or the cache still has.
    fn reused(&self, found: Found, rests: bool, chain: Chain) -> Done {
        let output = found.output().clone();
        let by_reads = match found {
            Found::SourceReads { key, output, due } => {
                // the refresh is bookkeeping nothing reads, written once with the build's others
                // when it ends.
                if due {
                    self.bookkeeping
                        .lock()
                        .expect("no panic holds the build's bookkeeping")
                        .refreshed
                        .push((key, output));
                }
                true
            }
            Found::Action(_) | Found::Written(_) => false,
        };
        Done {
            produced: Produced {
                output,
                outcome: Outcome::Reused,
                sent: 0,
            },
            rests: rests || by_reads,
            chain,
        }
    }

    /// one unit: its action and derivation, then the output a lookup finds for it if the store
    /// still has it, and otherwise a run in the build's executor. `walked` is the walk's lookup of
    /// the unit from these same inputs, if it made one, and `rests` says whether an input rests on
    /// a source-reads hit. a paired unit's lookup is [`decision`]'s. `chain` is what released the
    /// unit: its inputs' outputs and the build's hold.
    async fn decide(
        self: Arc<Self>,
        unit: usize,
        ready: Ready,
        walked: Option<Kept>,
        end: Option<End>,
        adds: &mpsc::Sender<Adding>,
    ) -> Result<Done, EngineError> {
        let Ready {
            inputs,
            rests,
            mut chain,
        } = ready;
        let core = &self.core;
        let name = &self.names[unit];
        let (recipe, key, found) = match walked {
            Some(walked) => {
                chain.join(&walked.chain);
                (walked.recipe, walked.key, walked.found)
            }
            None => {
                // making the action and its key is CPU work, which on a worker would hold every
                // step queued behind it there. the unit's decision, its lookups included, goes to
                // the pool as one job, so it hands back to a worker once. each job ends in a wake
                // a worker has to be scheduled for.
                let (plan, names, dir, trace, owned, database) = (
                    self.plan.clone(),
                    self.names.clone(),
                    core.dir.clone(),
                    self.trace.clone(),
                    Arc::clone(&inputs),
                    core.cache.database.clone(),
                );
                let alone = self.partner[unit].is_none();
                let asked = self.trace.now();
                let (decided, released) = shikumi_parallel::run(move || {
                    let granted = monotonic_ns();
                    chain.queued(Resource::Core, asked, granted);
                    let name = &names[unit];
                    let decided = decision(
                        &*plan,
                        &database,
                        (name, &dir, &trace),
                        unit,
                        &owned,
                        alone,
                        &mut chain,
                    );
                    trace.hold(name, Resource::Core, granted, monotonic_ns());
                    (decided, chain)
                })
                .await;
                chain = released;
                decided?
            }
        };
        // behind an `Arc`, so a job off the runtime's workers takes the action without copying it.
        let (action, drv) = match recipe {
            Recipe::Run(ran) => (Arc::new(ran.action), ran.drv),
            Recipe::Write(written) => {
                return Box::pin(self.written(unit, written, rests, adds, chain)).await;
            }
        };
        // the output the lookup found, if it's still usable here.
        let mut reusable = None;
        if let Some(found) = found {
            let output = found.output().clone();
            // its home decides, as at the walk. where the cache is home to it, that's a copy that
            // holds, leased for the rest of the build. otherwise it's the hold, which units that
            // find hits at once grow together, as one request.
            let mut homes = self
                .trace
                .time_step(
                    &mut chain,
                    Step::State,
                    Some(name),
                    homes(core, self.staging.leasing(), vec![output.clone()]),
                )
                .await?;
            let at = homes.at.remove(&output);
            let usable = match at.expect("every path asked about has a home") {
                At::Cache(row) => {
                    self.take_cached(HashMap::from([(output.clone(), row)]));
                    true
                }
                At::Open(file) => {
                    self.stored
                        .lock()
                        .expect("no panic holds the build's open outputs")
                        .push(file);
                    true
                }
                At::Store if core.owned.is_none() => self
                    .trace
                    .time_step(
                        &mut chain,
                        Step::Hold,
                        Some(name),
                        core.store.hold(&self.hold, std::slice::from_ref(&output)),
                    )
                    .await?
                    .contains(&output),
                At::Lost | At::Store => false,
            };
            if usable {
                reusable = Some(found);
            } else {
                // the entry names an output the store has lost, so it says nothing about what
                // the unit gives now. forgotten, it leaves room for whatever this run records,
                // which an output recorded as built would otherwise keep from it.
                let mut bookkeeping = self
                    .bookkeeping
                    .lock()
                    .expect("no panic holds the build's bookkeeping");
                match found {
                    Found::Action(output) => {
                        bookkeeping.lost.insert(drv.path().clone(), output);
                    }
                    Found::SourceReads { key, output, .. } => bookkeeping.gone.push((key, output)),
                    Found::Written(_) => {}
                }
            }
        }
        // a pair is reused only whole, from one compile, as the walk reuses it. the metadata unit
        // offers what it found, and the codegen unit decides for both, by the partner its own
        // output's compile recorded. so neither is reused beside a partner that runs, and a pair
        // that runs decides as one, and runs as one process in the owned sandbox.
        let mut releasing = None;
        match end {
            Some(End::Metadata {
                wanted,
                mut handoff,
            }) => {
                let offered = reusable.as_ref().map(|found| found.output().clone());
                let _ = wanted.send((offered, chain.clone()));
                // a pair whose process failed in memory for want of room, or was stopped there
                // near the reserve, runs again on disk as one process, which releases again. the
                // metadata unit waits for that release, so no pair is built by two processes.
                loop {
                    match handoff.recv().await {
                        Some(Handoff::Reused { said }) => {
                            chain.join(&said);
                            let found =
                                reusable.expect("the pair is reused only on what was offered");
                            return Ok(self.reused(found, rests, chain));
                        }
                        Some(Handoff::Released { number, dir, said }) => {
                            if let Some(said) = said {
                                chain = Chain::after(said);
                            }
                            let made = Made {
                                unit,
                                action: &action,
                                drv: &drv,
                                key,
                            };
                            let adopted =
                                Box::pin(self.adopt(made, (number, dir), adds, &mut chain)).await;
                            if adopted.is_err() {
                                self.trace.unit(
                                    name,
                                    Outcome::Failed {
                                        executor: core.executor(),
                                    },
                                );
                            }
                            return adopted.map(|produced| Done {
                                produced,
                                rests,
                                chain,
                            });
                        }
                        Some(Handoff::Alone) => break,
                        Some(Handoff::Failed(why)) => {
                            let failed = EngineError::Unreleased {
                                unit: name.to_string(),
                                why,
                            };
                            if !self.ran_out(&failed, name) {
                                return Err(failed);
                            }
                        }
                        None => {
                            return Err(EngineError::Unit {
                                unit: name.to_string(),
                                detail: "its codegen unit's process ended without releasing it"
                                    .to_owned(),
                            });
                        }
                    }
                }
            }
            Some(End::Codegen {
                wanted,
                handoff,
                line,
                files,
            }) => {
                // a metadata unit that ended before saying, failing, runs nothing to fuse with.
                if let Ok((offered, said)) = wanted.await {
                    chain.join(&said);
                    let whole = match (&offered, &reusable) {
                        (Some(metadata), Some(found)) => {
                            let outputs = vec![(metadata.clone(), found.output().clone())];
                            let whole = self
                                .trace
                                .time_step(
                                    &mut chain,
                                    Step::State,
                                    Some(name),
                                    one_compile(&core.cache.database, outputs),
                                )
                                .await?;
                            whole[0]
                        }
                        _ => false,
                    };
                    if whole {
                        let _ = handoff.try_send(Handoff::Reused {
                            said: chain.clone(),
                        });
                        let found = reusable.expect("a whole pair was found");
                        return Ok(self.reused(found, rests, chain));
                    }
                    // only the owned sandbox runs a pair as one process. under derivations each
                    // unit builds its own.
                    if core.owned.is_some() {
                        releasing = Some((line, files, handoff));
                    } else {
                        let _ = handoff.try_send(Handoff::Alone);
                    }
                }
            }
            None => {
                if let Some(found) = reusable {
                    return Ok(self.reused(found, rests, chain));
                }
            }
        }
        // the unit is admitted first. then its work around its process takes room in the
        // engine's bound for it, and the process a build slot of its own, each in the same order.
        // a fused pair's one process is the codegen unit's, whose task owns it.
        let admission = self.admit(unit, &mut chain).await;
        let release = releasing.map(|(line, files, to)| Release {
            line,
            files,
            to: Some(to),
            handed: Arc::default(),
        });
        let made = Made {
            unit,
            action: &action,
            drv: &drv,
            key,
        };
        let ready = Ready {
            inputs,
            rests,
            chain,
        };
        self.from_admission(made, ready, release, admission, adds)
            .await
    }

    /// a unit its run asked admission for, from its grant: the admission it was granted, then its
    /// place for unit work as `admit` takes it, then its work as `decide`'s from there.
    async fn granted(
        self: Arc<Self>,
        unit: usize,
        asked: AskedFirst,
        (permit, granted): (crate::queue::Permit, Moment),
        adds: &mpsc::Sender<Adding>,
    ) -> Result<Done, EngineError> {
        let AskedFirst {
            ready:
                Ready {
                    inputs,
                    rests,
                    mut chain,
                },
            run:
                FirstRun {
                    ran,
                    key,
                    chain: ran_chain,
                },
            asked,
            ..
        } = asked;
        chain.join(&ran_chain);
        let action = Arc::new(ran.action);
        let claim = crate::queue::Claim {
            queue: &self.core.admission,
            priority: self.priority(unit),
        };
        let admission = crate::queue::Taken::granted(
            claim,
            Resource::Admission,
            (permit, asked, granted),
            &mut chain,
            self.holder(unit),
        );
        let place = Box::pin(self.place(unit, &mut chain)).await;
        let made = Made {
            unit,
            action: &action,
            drv: &ran.drv,
            key,
        };
        let ready = Ready {
            inputs,
            rests,
            chain,
        };
        self.from_admission(made, ready, None, Admitted { admission, place }, adds)
            .await
    }

    /// a unit's work from its admission on, wherever it was admitted: at the end of `decide`, or
    /// in the task its run made at its grant.
    async fn from_admission(
        self: &Arc<Self>,
        made: Made<'_>,
        ready: Ready,
        release: Option<Release>,
        Admitted {
            mut admission,
            mut place,
        }: Admitted<'_>,
        adds: &mpsc::Sender<Adding>,
    ) -> Result<Done, EngineError> {
        let Ready {
            ref inputs,
            rests,
            mut chain,
        } = ready;
        let (core, unit) = (&self.core, made.unit);
        let name = &self.names[unit];
        #[cfg(test)]
        if core.probe.fails(unit) {
            return Err(EngineError::Unit {
                unit: name.to_string(),
                detail: "a test planted its failure".to_owned(),
            });
        }
        let to = Queuing::placed(adds, &mut place);
        // boxed, as the written and adopted paths are, so the future a ready unit's task is
        // issued with holds only its decision and its ask. a ready set's futures are moved into
        // fresh memory one after another before the last of them asks. the state of the steps
        // past the ask is allocated as each unit reaches them.
        let ran = Box::pin(self.execute(
            made,
            inputs,
            rests,
            (to, &mut admission),
            release,
            &mut chain,
        ))
        .await;
        if ran.is_err() {
            self.trace.unit(
                name,
                Outcome::Failed {
                    executor: core.executor(),
                },
            );
        }
        ran.map(|produced| Done {
            produced,
            rests,
            chain,
        })
    }

    /// the one way a cached row enters the build, at its walk or since. its references are known
    /// from the row, so a run's closure never asks the store for what one names. its copy is where
    /// dependents bind it from and the build's result names it, kept by the build's lease.
    fn take_cached(&self, rows: HashMap<StorePath, shikumi_cache::Cached>) {
        for (path, row) in &rows {
            self.core
                .closures
                .insert(path.clone(), &row.references.iter().cloned().collect());
        }
        self.staging.cache(rows);
    }

    /// a node, written. in the owned sandbox it's staged, as a run's output is, for its dependents
    /// to bind, and handed to the cache with no record, since no action made it. asking the store
    /// would hold its dependents for an answer writing doesn't need.
    ///
    /// a derivation's build reads its inputs from the store, so there it's held first, as every
    /// publish holds what it adds. so no collection takes it between its add and its readers. held
    /// valid, it's reused, and otherwise it's added before it's done.
    async fn written(
        &self,
        unit: usize,
        written: Written,
        rests: bool,
        adds: &mpsc::Sender<Adding>,
        mut chain: Chain,
    ) -> Result<Done, EngineError> {
        let core = &self.core;
        let name = &self.names[unit];
        let output = written.address.path().clone();
        {
            let mut nodes = self.nodes.lock().expect("no panic holds the build's nodes");
            if !nodes.contains_key(&output) {
                let reach = Reach::of(&output, written.node.clone(), &nodes)?;
                nodes.insert(output.clone(), reach);
            }
        }
        let produced = |outcome, sent| Produced {
            output: output.clone(),
            outcome,
            sent,
        };
        if core.owned.is_none() {
            let valid = self
                .trace
                .time_step(
                    &mut chain,
                    Step::Hold,
                    Some(name),
                    core.store.hold(&self.hold, std::slice::from_ref(&output)),
                )
                .await?;
            if valid.contains(&output) {
                return Ok(Done {
                    produced: produced(Outcome::Reused, 0),
                    rests,
                    chain,
                });
            }
        }
        let sent = match &core.owned {
            Some(owned) => {
                // a node's output is written as a run's work is done, in a place for unit work.
                // it runs no process, so it needs no admission, and this is its first claim.
                self.trace.height(name, self.heights[unit]);
                let mut place = self.place(unit, &mut chain).await;
                let start = self.trace.now();
                let staged = core.write_node(owned, &self.staging, &written).await;
                let end = self.trace.now();
                self.trace
                    .step(&mut chain, Step::OutputAdd, Some(name), start, end);
                let to = Queuing::placed(adds, &mut place);
                self.queue(staged?, None, None, to, &mut chain).await;
                0
            }
            None => {
                let nar_size = written.nar.bytes.len() as u64;
                let nar = written.nar.clone();
                let source = SourceNar {
                    address: written.address.clone(),
                    nar_size,
                    nar: shikumi_transport::produced(move |mut out| {
                        std::io::Write::write_all(&mut out, &nar.bytes)
                    }),
                };
                self.trace
                    .time_step(
                        &mut chain,
                        Step::OutputAdd,
                        Some(name),
                        core.store.add_sources(vec![source]),
                    )
                    .await?;
                crate::added(&self.trace, &core.dir, std::slice::from_ref(&output));
                nar_size
            }
        };
        Ok(Done {
            produced: produced(Outcome::Written, sent),
            rests,
            chain,
        })
    }

    /// waits, for each input the action reads that the build is still adding or building, until
    /// the store has it, and adds what released each to `chain`.
    async fn placed(&self, action: &Action, chain: &mut Chain) -> Result<(), EngineError> {
        self.placed.wait(action.inputs(), chain).await
    }

    /// puts each of `inputs` the store may lack there, which a daemon's build reads them from, and
    /// adds what released that to `chain`.
    async fn export(&self, inputs: &BTreeSet<StorePath>, chain: &mut Chain) {
        let want = self.staging.unexported(inputs);
        if want.is_empty() {
            return;
        }
        let (told, landed) = oneshot::channel();
        let ask = Ask {
            want,
            chain: chain.clone(),
        };
        let _ = self.needs.send(Need::Inputs { ask, told }).await;
        match landed.await {
            Ok(landed) => *chain = landed,
            // the gatherer drops what tells this only as the build fails, which ends this unit.
            Err(_) => std::future::pending().await,
        }
    }

    /// runs the unit in the build's executor. with `release`, it runs as a fused pair's codegen
    /// unit.
    /// with a source-reads key, what the run read is recorded beside its output. a derivation
    /// whose inputs `rests` on a source-reads hit gives an asserted output. its steps are
    /// `chain`'s sequence. its output goes through `to`, and its admission goes back as its
    /// process is given its slot, or before its derivation's build asks for one.
    async fn execute<'t>(
        self: &Arc<Self>,
        made: Made<'_>,
        inputs: &Arc<[StorePath]>,
        rests: bool,
        (mut to, admitted): (Queuing<'_, 't>, &mut crate::queue::Admission<'t>),
        release: Option<Release>,
        chain: &mut Chain,
    ) -> Result<Produced, EngineError> {
        let Made {
            unit, action, drv, ..
        } = made;
        let core = &self.core;
        let name = &self.names[unit];
        let build_slot = crate::queue::Claim {
            queue: &core.slots,
            priority: self.priority(unit),
        };
        // the owned sandbox makes a program's output as a directory, on disk, so an action that
        // writes a file is built as its own derivation, as it would be with the sandbox off.
        let sandboxed = match action.writes() {
            Writes::Directory => true,
            Writes::File => false,
        };
        match core.owned.as_ref().filter(|_| sandboxed) {
            Some(owned) => {
                // whether the pair's metadata and this unit's output come from two runs of its
                // tool. a run that released and then failed before its tool finished runs it
                // again.
                let mut split = false;
                // the warm directory a run that failed after its tool finished kept, for its run
                // again, which places that work.
                let mut finished_work: Option<crate::warm::WarmDir> = None;
                let (staged, seeded) = loop {
                    let placement = self.staging.placement().await;
                    let build_slot = crate::queue::Claim {
                        queue: &core.slots,
                        priority: build_slot.priority,
                    };
                    // a pair releases once. a run again after a run that released hands nothing
                    // over, and its program's line still leaves its log.
                    let again_release = release.clone().map(|release| {
                        if release.handed.load(std::sync::atomic::Ordering::Acquire) {
                            Release {
                                to: None,
                                ..release
                            }
                        } else {
                            release
                        }
                    });
                    let claimed = (
                        again_release,
                        build_slot,
                        to.place.as_deref_mut(),
                        &mut *admitted,
                    );
                    // a run that writes in memory is counted against the machine's reserve while
                    // its process runs. the reserve stops it, newest first, once a reading nears
                    // the reserve. it fails as a run that ran out of room there, and runs again
                    // on disk.
                    let counted = self
                        .staging
                        .reserve()
                        .filter(|_| self.staging.writes_in_memory(placement))
                        .map(crate::reserve::Reserve::enter);
                    let running = self.owned_run(
                        owned,
                        made,
                        inputs,
                        claimed,
                        (placement, counted.as_ref(), finished_work.take()),
                        chain,
                    );
                    let attempt = match &counted {
                        Some(counted) => tokio::select! {
                            attempt = running => attempt,
                            () = counted.stop().stopped() => Err(Box::<Tried>::from(EngineError::Unit {
                                unit: name.to_string(),
                                detail: "stopped in memory as the machine's available memory \
                                         neared its reserve"
                                    .to_owned(),
                            })),
                        },
                        None => running.await,
                    };
                    // a run the reserve stopped gives its memory back now.
                    if self.staging.drained() {
                        self.staging.free_ended().await;
                    }
                    match attempt {
                        // a run in memory that failed for want of room there runs again on disk,
                        // once, as docs/architecture/memory-root.md, "A filesystem that fills",
                        // says. it places what its tool finished where it kept that work, and
                        // otherwise starts from the start it had.
                        Err(tried)
                            if placement == crate::owned::Placement::Work
                                && self.ran_out(&tried.failed.error, name) =>
                        {
                            let Tried { failed, warm } = *tried;
                            let finished = failed.finished;
                            match warm {
                                Some(warm) if finished && warm.warm.work.is_some() => {
                                    finished_work = Some(warm);
                                }
                                // a run made again gives back the session it took, which is still
                                // the worktree's latest unless its tool finished another, and is
                                // seeded again from whatever the worktree then has.
                                Some(warm) => {
                                    core.give_back(&self.warm_context(owned, name), warm).await;
                                }
                                None => {}
                            }
                            let how = match finished_work {
                                Some(_) => shikumi_trace::Again::Placed,
                                None => shikumi_trace::Again::Ran,
                            };
                            split |= finished_work.is_none()
                                && release.as_ref().is_some_and(|release| {
                                    release.handed.load(std::sync::atomic::Ordering::Acquire)
                                });
                            self.trace.again(name, how);
                        }
                        Err(tried) => {
                            if let Some(warm) = tried.warm {
                                core.give_back(&self.warm_context(owned, name), warm).await;
                            }
                            return Err(tried.failed.error);
                        }
                        Ok(attempt) => break attempt,
                    }
                };
                let path = staged.address.path().clone();
                let on_disk = self.staging.located([&path], &self.core.dir).of(&path);
                let references = staged.address.references().clone();
                let queuing = async {
                    let reads = self.reads(made, on_disk, references, chain).await;
                    self.queue(staged, Some((action, drv)), reads, to, chain)
                        .await
                };
                let output = queuing.await;
                Ok(Produced {
                    output,
                    outcome: Outcome::Ran {
                        run: Run::OwnedSandbox {
                            fused: release.is_some() && !split,
                            seeded,
                        },
                        provenance: Provenance::Asserted,
                    },
                    sent: 0,
                })
            }
            None => {
                if core.owned.is_some() {
                    self.warn(format!(
                        "{name}: built as its own derivation, which is slower, since its \
                             action writes a file as its output and the owned sandbox runs only \
                             one that writes a directory"
                    ));
                }
                self.placed(action, chain).await?;
                self.export(action.inputs(), chain).await;
                let _compiling = self.gaps.compiling().await;
                // the index's entry this unit found lost goes in the commit its own takes.
                let lost = self
                    .bookkeeping
                    .lock()
                    .expect("no panic holds the build's bookkeeping")
                    .lost
                    .remove_entry(drv.path());
                // a derivation's build sets nothing up on this machine before its slot, so it
                // waits for the slot holding no admission.
                admitted.give_back();
                let (derived, ()) = core
                    .run_derivation(
                        crate::derive::Deriving {
                            unit: name,
                            action,
                            drv,
                            rests,
                            build_slot,
                            place: to.place.as_deref_mut(),
                            tokens: None,
                            listed: self.listed(action),
                            again: false,
                        },
                        &self.hold,
                        &self.trace,
                        chain,
                        move |write, _| write.forget_actions(lost.as_slice()),
                    )
                    .await?;
                // a derivation runs a pair's two units apart, and its codegen unit's program says
                // its release line all the same. a builder on another machine reads another clock,
                // so when its tool ran is left out of the trace.
                let released = self
                    .plan
                    .pairs()
                    .iter()
                    .find(|pair| pair.codegen == unit)
                    .map(|pair| pair.line.as_str());
                let (said, dropped) = &derived.printed;
                let mut printed = crate::owned::for_the_user(said, released, &*self.plan, |_| {});
                if *dropped > 0 {
                    printed.push_str(&format!(
                        "{dropped} more lines weren't kept, past the {} KiB a build keeps of each \
                         unit's log\n",
                        shikumi_transport::LOG_BYTES >> 10
                    ));
                }
                self.show(unit, printed);
                if let Some(why) = derived.unvouched {
                    self.unvouched
                        .lock()
                        .expect("no panic holds why the build's outputs aren't vouched for")
                        .push((unit, why));
                }
                let output = derived.readdressed.address.path().clone();
                // a store reached over ssh-ng isn't on this machine's disk, and its outputs say
                // nothing here.
                let on_disk = PathBuf::from(core.dir.display(&output));
                // what a dependent reads is the output, which the record isn't part of.
                let mut written = chain.clone();
                let reads = self
                    .reads(
                        made,
                        on_disk,
                        derived.readdressed.address.references().clone(),
                        &mut written,
                    )
                    .await;
                if let Some((key, reads)) = reads {
                    let record = SourceReads {
                        reads,
                        output: output.clone(),
                    };
                    self.bookkeeping
                        .lock()
                        .expect("no panic holds the build's bookkeeping")
                        .reads
                        .push((key, record));
                }
                Ok(Produced {
                    output,
                    outcome: Outcome::Ran {
                        run: Run::Derivation,
                        provenance: derived.built.facts.provenance,
                    },
                    sent: derived.readdressed.sent,
                })
            }
        }
    }
}

impl<T, P> Build<T, P>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    fn running<'a>(
        &'a self,
        unit: usize,
        action: &'a Action,
        drv: &'a StoreDerivation,
    ) -> Running<'a> {
        let out = self.out(drv);
        let env = self.core.owned_env(action, &out);
        self.running_in(unit, action, drv, (out, env))
    }

    /// the program's output path, as its run shows it.
    fn out(&self, drv: &StoreDerivation) -> String {
        self.core.dir.display(
            drv.output(shikumi_action::OUTPUT)
                .expect("an action's derivation has its one output"),
        )
    }

    /// a run of `action` whose output path and environment are `out` and `env`.
    fn running_in<'a>(
        &'a self,
        unit: usize,
        action: &'a Action,
        drv: &'a StoreDerivation,
        (out, env): (String, BTreeMap<String, String>),
    ) -> Running<'a> {
        Running {
            unit: &self.names[unit],
            action,
            named: BTreeMap::new(),
            drv,
            warm: None,
            out,
            env,
            tool: &*self.plan,
        }
    }

    /// every output the nodes `action` reads list, through the nodes those name in turn.
    fn listed(&self, action: &Action) -> Vec<StorePath> {
        let mut listed = Vec::new();
        let mut walking = self.direct_nodes(action);
        let mut seen: HashSet<*const Reach> = HashSet::new();
        while let Some(reach) = walking.pop() {
            if seen.insert(Arc::as_ptr(&reach)) {
                listed.extend(reach.node.references());
                walking.extend(reach.below.iter().cloned());
            }
        }
        listed
    }

    /// the nodes the build has that `action` reads directly, which [`reached`] walks from.
    fn direct_nodes(&self, action: &Action) -> Vec<Arc<Reach>> {
        let nodes = self.nodes.lock().expect("no panic holds the build's nodes");
        action
            .inputs()
            .iter()
            .filter_map(|input| nodes.get(input).cloned())
            .collect()
    }

    /// one run of an owned unit, placed where `placement` says. a run that writes in memory is
    /// `counted` against the machine's reserve while its process runs. it takes:
    ///
    /// - a fused pair's `release`;
    /// - its claim on a build slot;
    /// - its place for unit work and its admission;
    /// - for a run again that places, the failed run's warm directory.
    ///
    /// it returns what it staged and whether it was seeded. a run that fails hands its warm
    /// directory to the caller in [`Tried`].
    async fn owned_run<'p>(
        self: &Arc<Self>,
        owned: &crate::owned::Owned,
        made: Made<'_>,
        inputs: &Arc<[StorePath]>,
        (release, build_slot, mut place, admitted): (
            Option<Release>,
            crate::queue::Claim<'_>,
            Option<&mut Place<'p>>,
            &mut crate::queue::Admission<'p>,
        ),
        (placement, counted, finished_work): (
            crate::owned::Placement,
            Option<&crate::reserve::InMemory<'_>>,
            Option<crate::warm::WarmDir>,
        ),
        chain: &mut Chain,
    ) -> Result<(crate::owned::Staged, bool), Box<Tried>> {
        let Made {
            unit, action, drv, ..
        } = made;
        // a run again, after one that failed past its process, is admitted again and sets up again
        // holding its place. the place goes back while it asks. a unit admitted first always asks
        // for its place after its admission, and one asking the other way round could hold the
        // places every admitted unit waits for. a fused pair's metadata unit runs no process, so
        // it holds no admission and never comes here.
        if !admitted.is_held() {
            if let Some(place) = place.as_deref_mut() {
                place.give_back();
            }
            admitted
                .take_again(crate::queue::Stage::Starting, chain)
                .await;
        }
        if let Some(place) = place.as_deref_mut() {
            place.take_again(crate::queue::Stage::Starting, chain).await;
        }
        // the unit's incremental state is its work from here. what the backend says it is comes
        // first, so the step that seeds it starts now rather than once that's known.
        let seeding = self.trace.now();
        let core = &self.core;
        let name = &self.names[unit];
        let out = self.out(drv);
        // the program's environment, what it sees at named paths through every node it reaches,
        // and its warm state each grow with its action and its inputs. so they're worked out off
        // the runtime's workers. the backend may read the inputs to say what its warm state is,
        // and the run binds them, each staged one from its run directory. where they are and
        // their nodes are a lookup each, taken here, since the job takes only what it reads,
        // never the build. a build that stops aborts the unit's task but not a job already
        // running, and the build's end takes the build apart once its tasks have ended.
        let (env, wanted, named) = {
            let on_disk = self.staging.located(inputs.iter(), &core.dir);
            let direct = self.direct_nodes(action);
            let (core, plan, action, inputs, out) = (
                Arc::clone(core),
                Arc::clone(&self.plan),
                Arc::clone(action),
                Arc::clone(inputs),
                out.clone(),
            );
            shikumi_parallel::blocking(move || {
                let env = core.owned_env(&action, &out);
                // a program that reads its nodes from one file links what they name itself,
                // so nothing is bound at a named path.
                let named = reached(action.named_inputs(), &direct);
                let wanted = plan.warm(unit, &inputs, &action, &env, &|path| on_disk.of(path));
                (env, wanted, named)
            })
            .await
        };
        // a run again that places what the failed run's tool finished is told so, and has that
        // run's warm directory rather than a seed.
        let mut env = env;
        if let Some(work) = finished_work
            .as_ref()
            .and_then(|dir| dir.warm.work.as_ref())
        {
            env.insert(work.place.clone(), String::new());
        }
        let mut running = self.running_in(unit, action, drv, (out, env));
        running.named = named?;
        // seeding reads no input the build adds, so it runs while they're added.
        let warm = match (finished_work, wanted) {
            (Some(warm), _) => Some(warm),
            (None, Some(warm)) => {
                let context = self.warm_context(owned, name);
                core.seed(&context, warm, placement, chain, seeding).await
            }
            (None, None) => None,
        };
        running.warm = warm.as_ref();
        let seeded = warm
            .as_ref()
            .is_some_and(|warm| warm.seed != shikumi_trace::Seed::Empty);
        let ran = match self.placed(action, chain).await {
            Ok(()) => {
                let _compiling = self.gaps.compiling().await;
                core.run_owned(
                    owned,
                    crate::owned::Lending {
                        staging: &self.staging,
                        placement,
                        slots: &self.slots,
                        jobserver: self
                            .jobserver
                            .as_ref()
                            .expect("a build in the owned sandbox has its pool"),
                        build_slot,
                        place,
                        admitted,
                        counted,
                    },
                    running,
                    release,
                    &self.trace,
                    chain,
                )
                .await
            }
            Err(error) => Err(crate::owned::Failed::from(error)),
        };
        let ran = ran.map(|(staged, printed)| {
            self.show(unit, String::from_utf8_lossy(&printed).into_owned());
            staged
        });
        let staged = match (ran, warm) {
            (Ok(staged), Some(warm)) => {
                // the keep is marked in flight now, as its run's own work, so the build's end
                // hands it over without waiting on it.
                let (warm, unmarked) = self
                    .trace
                    .time_step(chain, Step::KeepMark, Some(name), crate::warm::mark(warm))
                    .await;
                if let Some(warning) = unmarked {
                    self.warn(warning);
                }
                self.warm_later(unit, warm, action.name().clone(), chain.clone());
                staged
            }
            (Ok(staged), None) => staged,
            // the warm directory goes to the attempt's caller, which gives it back or keeps it for
            // a run again that places what this run's tool finished.
            (Err(failed), warm) => {
                return Err(Box::new(Tried { failed, warm }));
            }
        };
        Ok((staged, seeded))
    }

    /// what the owned sandbox's warm state works with for `unit` in this build.
    fn warm_context<'a>(
        &'a self,
        owned: &'a crate::owned::Owned,
        unit: &'a UnitName,
    ) -> crate::warm::Context<'a, P> {
        crate::warm::Context {
            store: &owned.warm,
            plan: &self.plan,
            unit,
            trace: &self.trace,
            warnings: &self.warnings,
            leftovers: &self.leftovers,
            counts: &self.counts,
        }
    }

    /// sets what a finished run left warm aside, released by `chain`, the run's, for the build to
    /// keep once every unit is done. it queues for the build's quiet from now.
    fn warm_later(&self, unit: usize, warm: crate::warm::WarmDir, name: StoreName, chain: Chain) {
        let asked = self.trace.now();
        self.warm_left
            .lock()
            .expect("no panic holds what the build's runs left warm")
            .push(LeftWarm {
                unit,
                warm,
                name,
                chain,
                asked,
            });
    }

    /// keeps what a finished run left warm, in a task of the build's warming, which the build
    /// joins before it returns.
    fn finish_warm(self: &Arc<Self>, unit: usize, warm: crate::warm::WarmDir, chain: Chain) {
        let build = self.clone();
        self.warming
            .lock()
            .expect("no panic holds the build's warming")
            .spawn(self.trace.watched(async move {
                let owned = build
                    .core
                    .owned
                    .as_ref()
                    .expect("only the owned sandbox runs with warm state");
                let context = build.warm_context(owned, &build.names[unit]);
                let mut chain = chain;
                build.core.finish(&context, warm, &mut chain).await;
                chain
            }));
    }

    /// a fused pair's metadata unit, taking what its codegen unit's process released, as its
    /// run directory `number` at `dir`. it runs no process of its own, so it holds no admission,
    /// and its work is bounded by its codegen unit's slot.
    async fn adopt(
        &self,
        made: Made<'_>,
        (number, dir): (u64, PathBuf),
        adds: &mpsc::Sender<Adding>,
        chain: &mut Chain,
    ) -> Result<Produced, EngineError> {
        let Made {
            unit, action, drv, ..
        } = made;
        let staged = self
            .core
            .adopt(
                &self.staging,
                self.running(unit, action, drv),
                number,
                dir,
                &self.trace,
                chain,
            )
            .await?;
        let path = staged.address.path().clone();
        let on_disk = self.staging.located([&path], &self.core.dir).of(&path);
        let reads = self
            .reads(made, on_disk, staged.address.references().clone(), chain)
            .await;
        let output = self
            .queue(
                staged,
                Some((action, drv)),
                reads,
                Queuing::unplaced(adds),
                chain,
            )
            .await;
        Ok(Produced {
            output,
            outcome: Outcome::Ran {
                run: Run::OwnedSandbox {
                    fused: true,
                    seeded: false,
                },
                provenance: Provenance::Asserted,
            },
            sent: 0,
        })
    }

    /// what a run of the unit read of its source, under its key, from its output where it is on
    /// disk, if it's there. reading it is a state step of `chain`'s sequence, since the record
    /// it's written into waits for it.
    async fn reads(
        &self,
        made: Made<'_>,
        on_disk: PathBuf,
        references: std::collections::BTreeSet<StorePath>,
        chain: &mut Chain,
    ) -> Option<(Sha256, String)> {
        let key = made.key?;
        let (plan, action, unit) = (self.plan.clone(), made.action.clone(), made.unit);
        let reading = shikumi_parallel::blocking(move || {
            plan.source_reads_of(unit, &action, &on_disk, &references)
                .map(|reads| (key, reads))
        });
        self.trace
            .time_step(chain, Step::State, Some(&self.names[unit]), reading)
            .await
    }

    /// `unit`'s claim on the engine's bounds, by its build and its height.
    fn priority(&self, unit: usize) -> crate::queue::Priority {
        crate::queue::Priority {
            build: self.started,
            stage: crate::queue::Stage::Starting,
            height: self.heights[unit],
            unit: u32::try_from(unit).unwrap_or(u32::MAX),
        }
    }

    /// `unit` as the holder of what it takes, in the build's trace.
    fn holder(&self, unit: usize) -> crate::queue::Holder<'_> {
        crate::queue::Holder {
            trace: &self.trace,
            unit: &self.names[unit],
        }
    }

    /// admits `unit`, then takes its place for unit work, holding the admission until its slot.
    async fn admit(&self, unit: usize, chain: &mut Chain) -> Admitted<'_> {
        let (priority, holder) = (self.priority(unit), self.holder(unit));
        // a unit's claims all go by one height, so its line takes it from the first.
        self.trace.height(holder.unit, priority.height);
        let claim = crate::queue::Claim {
            queue: &self.core.admission,
            priority,
        };
        let admission = crate::queue::Taken::take(claim, Resource::Admission, chain, holder).await;
        // boxed, so the future a ready unit is issued with holds only its ask, as `decide`'s
        // callers need. the wait for the place is allocated as the unit reaches it.
        let place = Box::pin(self.place(unit, chain)).await;
        Admitted { admission, place }
    }

    async fn place(&self, unit: usize, chain: &mut Chain) -> Place<'_> {
        let claim = crate::queue::Claim {
            queue: &self.core.units,
            priority: self.priority(unit),
        };
        Place::take(claim, Resource::UnitWork, chain, self.holder(unit)).await
    }

    /// sends an owned output to the gatherer, through `to`, and returns its address.
    async fn queue(
        &self,
        staged: Staged,
        record: Option<(&Action, &StoreDerivation)>,
        reads: Option<(Sha256, String)>,
        to: Queuing<'_, '_>,
        chain: &mut Chain,
    ) -> StorePath {
        let output = staged.address.path().clone();
        // the gatherer is gone only once the build failed, and that failure is the build's.
        let _ = to
            .adds
            .send(Adding {
                record: record.map(|(action, drv)| (drv.path().clone(), action.family().clone())),
                staged,
                reads,
                chain: chain.clone(),
                sent: self.trace.now(),
            })
            .await;
        output
    }
}

/// where a unit's owned output goes: the gatherer, with the unit's place for unit work, if it has
/// one. its run gives the place back while it waits for a build slot and while its process runs.
/// a fused pair's metadata unit holds none, since its codegen unit's place covers the pair's one
/// process.
struct Queuing<'a, 't> {
    adds: &'a mpsc::Sender<Adding>,
    place: Option<&'a mut Place<'t>>,
}

impl<'a, 't> Queuing<'a, 't> {
    fn placed(adds: &'a mpsc::Sender<Adding>, place: &'a mut Place<'t>) -> Self {
        Self {
            adds,
            place: Some(place),
        }
    }

    fn unplaced(adds: &'a mpsc::Sender<Adding>) -> Self {
        Self { adds, place: None }
    }
}

/// a unit's ask of the gatherer: what it wants, and its chain.
struct Ask<T> {
    want: T,
    chain: Chain,
}

/// what the gatherer is asked to put in the store.
enum Need {
    /// the inputs a unit built as a derivation reads, since the daemon's build reads them from
    /// the store. `told` hears what released the add once the store has them.
    Inputs {
        ask: Ask<Vec<StorePath>>,
        told: oneshot::Sender<Chain>,
    },
    /// the batch before the first compile: the listed units' outputs it asks for, with the
    /// listed inputs the store lacked at the hold, `sources`, in one add. `told` hears what
    /// released the add once the store has them all.
    Listed {
        ask: Ask<Vec<StorePath>>,
        sources: Vec<SourceNar>,
        told: oneshot::Sender<Chain>,
    },
}

/// what the gatherer kept.
struct Gathered {
    /// every owned output the units made, for the hand-over.
    made: Vec<Adding>,
    /// the NAR bytes publishes sent for each output they put in the store.
    sent: HashMap<StorePath, u64>,
    /// the NAR bytes of the listed inputs the batch added.
    listed_sent: u64,
    /// what released the last publish.
    chain: Chain,
}

/// holds the owned outputs the units make until they're all done, so nothing is recorded, held or
/// added beside a running compiler. before then it publishes what's needed in the store:
///
/// - the batch of listed sources, before any compile starts;
/// - what a unit built as a derivation asks for, since the daemon's build reads its inputs from
///   the store.
async fn gather<T, P>(
    shared: &Arc<Build<T, P>>,
    mut made: mpsc::Receiver<Adding>,
    mut needed: mpsc::Receiver<Need>,
) -> Result<Gathered, Halt>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let trace = &shared.trace;
    let mut stopping = shared.stopping.subscribe();
    let mut kept: Vec<Adding> = Vec::new();
    let mut at: HashMap<StorePath, usize> = HashMap::new();
    let mut gathered = Gathered {
        made: Vec::new(),
        sent: HashMap::new(),
        listed_sent: 0,
        chain: Chain::of(Vec::new()),
    };
    let mut batch = Vec::new();
    loop {
        tokio::select! {
            // a need names outputs whose units sent them here before they were done, which is
            // before anything could ask for them, so what has arrived is taken first. otherwise a
            // need could be answered before an output it names had arrived, and skip it.
            biased;
            received = made.recv_many(&mut batch, usize::MAX) => {
                if received == 0 {
                    trace.wake(WakeSource::GathererDone);
                    break;
                }
                trace.wake(WakeSource::GathererArrival);
                for adding in batch.drain(..) {
                    at.insert(adding.staged.address.path().clone(), kept.len());
                    kept.push(adding);
                }
            }
            Some(need) = needed.recv() => {
                trace.wake(WakeSource::GathererNeed);
                let kept = (&mut kept[..], &at);
                match need {
                    // the add is a write of the build's own, so it waits for a gap.
                    Need::Inputs { mut ask, told } => {
                        let asked = trace.now();
                        let _gap = shared.gaps.gap().await;
                        ask.chain.queued(Resource::Quiet, asked, trace.now());
                        let landed = publish(shared, kept, (ask, Vec::new(), Step::OutputAdd), &mut gathered)
                            .await?;
                        let _ = told.send(landed);
                    }
                    Need::Listed { ask, sources, told } => {
                        let landed = publish(shared, kept, (ask, sources, Step::SourceAdd), &mut gathered)
                            .await?;
                        // the run is gone only once the build failed, and that failure is the
                        // build's.
                        let _ = told.send(landed);
                    }
                }
            }
            // the answer holds the watch's read lock, and `select!` keeps every arm's answer in one
            // value while another arm's body awaits (tokio 1.54.1, macros/select.rs, the `Out`
            // enum), so it goes before it's answered.
            () = async { drop(stopping.wait_for(|stop| *stop).await) } => {
                trace.wake(WakeSource::GathererStop);
                return Err(Halt::Stopped);
            }
        }
    }
    gathered.made = kept;
    Ok(gathered)
}

/// publishes what `ask` wants in the store, with what it refers to that only this build or the
/// cache has:
///
/// - this build's outputs, from their run directories, recorded first as every producer records
///   them;
/// - outputs an earlier build cached and what this one downloaded, from their copies;
/// - sources the plan keeps on disk, from their trees.
///
/// it's one hold and one add, each path after those it refers to, beside `beside`, the inputs the
/// hold found missing, timed as `step`. an output's home stays the cache, and its store copy is an
/// export. returns what released the add.
async fn publish<T, P>(
    shared: &Arc<Build<T, P>>,
    (kept, at): (&mut [Adding], &HashMap<StorePath, usize>),
    (ask, beside, step): (Ask<Vec<StorePath>>, Vec<SourceNar>, Step),
    gathered: &mut Gathered,
) -> Result<Chain, Halt>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let (core, trace) = (&shared.core, &shared.trace);
    let mut chain = ask.chain;
    // what the ask reaches through the references of what only this build or the cache has.
    let mut wanted: Vec<StorePath> = ask.want;
    let mut seen: HashSet<StorePath> = HashSet::new();
    let mut publishing: Vec<shikumi_cache::Publishing> = Vec::new();
    let mut made: Vec<usize> = Vec::new();
    while let Some(path) = wanted.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let from = if let Some(&index) = at.get(&path) {
            if shared.staging.is_exported(&path) {
                continue;
            }
            made.push(index);
            let staged = &kept[index].staged;
            let written = staged.written.clone();
            shikumi_cache::Publishing::Nar(SourceNar {
                address: staged.address.clone(),
                nar_size: staged.nar_size,
                nar: shikumi_transport::produced(move |mut out| {
                    shikumi_derivation::dump_into(&written, &mut out)
                }),
            })
        } else {
            match shared.staging.to_export(&path) {
                Some(HeldBy::Found(row) | HeldBy::Downloaded(row)) => {
                    shikumi_cache::Publishing::Copy(row)
                }
                Some(HeldBy::Tree { input, .. }) => shikumi_cache::Publishing::Nar(
                    crate::inputs::nar_of(&shared.plan.inputs()[input])
                        .expect("only an added input is shown from its tree"),
                ),
                // a run's output reaches the gatherer before anything can ask for it.
                Some(HeldBy::Run(_)) | None => continue,
            }
        };
        wanted.extend(from.references());
        publishing.push(from);
    }
    if publishing.is_empty() && beside.is_empty() {
        return Ok(chain);
    }
    let mut records = Records::default();
    for &index in &made {
        records.extend(Records::of(
            std::slice::from_mut(&mut kept[index]),
            shikumi_state::Home::Cache,
        ));
    }
    if !records.is_empty() {
        let now = core.cache.database.now_ms();
        trace
            .time_step(
                &mut chain,
                Step::State,
                None,
                core.cache
                    .database
                    .write_blocking(move |write| records.write(write, now)),
            )
            .await
            .map_err(EngineError::from)?;
    }
    let paths: Vec<StorePath> = publishing.iter().map(|one| one.path().clone()).collect();
    let valid = if paths.is_empty() {
        BTreeSet::new()
    } else {
        trace
            .time_step(
                &mut chain,
                Step::Hold,
                None,
                core.store.hold(&shared.hold, &paths),
            )
            .await
            .map_err(EngineError::from)?
    };
    publishing.retain(|one| !valid.contains(one.path()));
    let exported = shikumi_cache::sources(publishing, &core.cache.dir, &core.dir)
        .await
        .map_err(|error| Halt::Failed(error.into()))?;
    for index in made {
        let staged = &kept[index].staged;
        if !valid.contains(staged.address.path()) {
            gathered
                .sent
                .insert(staged.address.path().clone(), staged.nar_size);
        }
    }
    gathered.listed_sent += beside.iter().map(|source| source.nar_size).sum::<u64>();
    // the inputs beside refer to nothing a build makes, so they go first.
    let mut sources = beside;
    sources.extend(exported);
    let sending: Vec<StorePath> = sources
        .iter()
        .map(|source| source.address.path().clone())
        .collect();
    if !sources.is_empty() {
        trace
            .time_step(&mut chain, step, None, core.store.add_sources(sources))
            .await
            .map_err(EngineError::from)?;
        crate::added(trace, &core.dir, &sending);
    }
    shared.staging.export(paths);
    gathered.chain.join(&chain);
    Ok(chain)
}

/// puts each of `wanted`, outputs a build of derivations found in the cache, in the store under
/// `hold`, with what each refers to. returns those the store now has.
async fn export_found<T>(
    core: &Core<T>,
    hold: &T::Hold,
    wanted: Vec<StorePath>,
    mut steps: Steps<'_>,
) -> Result<Vec<StorePath>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
{
    if wanted.is_empty() {
        return Ok(wanted);
    }
    let publishing =
        shikumi_cache::publish(&*core.store, (&core.cache, &core.dir), hold, wanted.clone());
    let shikumi_cache::Published { added, missing } =
        steps.time(Step::OutputAdd, publishing).await?;
    crate::added(steps.trace, &core.dir, &added);
    Ok(wanted
        .into_iter()
        .filter(|path| !missing.contains(path))
        .collect())
}

/// whether a build that's done hands what's left to its worktree's owner. it does if it hands
/// over and wasn't asked to stop, since a build asked to stop returns without a generation and
/// leaves nothing for one.
fn hands_at_end<T, P>(shared: &Build<T, P>) -> bool
where
    T: StoreTransport,
{
    shared.handing.is_some()
        && !shared
            .interrupt
            .as_ref()
            .is_some_and(|interrupt| *interrupt.borrow())
}

/// says on the line of each unit that ran, and whose derivation is marked as giving different
/// bytes from one build to the next, why it got no cutoff or cache hit. it's read once the
/// build's records are written, so a mark this build's own rebuild set is among them. it's one
/// lookup per unit that ran.
async fn irreproducible<T: StoreTransport + Send + Sync + 'static>(
    core: &Core<T>,
    trace: &Trace,
    names: &[UnitName],
    done: &[Produced],
) -> Result<Vec<(usize, shikumi_state::Evidence)>, EngineError> {
    let ran: Vec<(usize, StorePath)> = done
        .iter()
        .enumerate()
        .filter(|(_, produced)| matches!(produced.outcome, Outcome::Ran { .. }))
        .map(|(unit, produced)| (unit, produced.output.clone()))
        .collect();
    if ran.is_empty() {
        return Ok(Vec::new());
    }
    let mut marked = core
        .cache
        .database
        .read_blocking(move |read| {
            let gave = read.derivations_of(ran.iter().map(|(_, output)| output))?;
            let known = read.reproducibility(gave.iter().map(|(_, drv)| drv))?;
            let unit_of: std::collections::HashMap<&StorePath, usize> =
                ran.iter().map(|(unit, output)| (output, *unit)).collect();
            Ok(gave
                .iter()
                .filter_map(|(output, drv)| match known.get(drv) {
                    Some(shikumi_state::Reproducibility::Irreproducible(evidence)) => {
                        Some((unit_of[output], *evidence))
                    }
                    Some(shikumi_state::Reproducibility::Reproducible) | None => None,
                })
                .collect::<Vec<_>>())
        })
        .await?;
    marked.sort_by_key(|(unit, _)| *unit);
    for &(unit, evidence) in &marked {
        // the state database doesn't know the trace's contract, so its evidence is named again.
        let why = match evidence {
            shikumi_state::Evidence::Rebuilt => shikumi_trace::Irreproducible::Rebuilt,
            shikumi_state::Evidence::Checked => shikumi_trace::Irreproducible::Checked,
        };
        trace.irreproducible(&names[unit], why);
    }
    Ok(marked)
}

/// records the partner of each pair this build ran as one compile, as (codegen output, metadata
/// output). a pair ran as one compile when it was either of these:
///
/// - fused in the owned sandbox, where the codegen unit's process released the metadata unit's
///   files and its output comes from that run of its tool;
/// - each unit built as a derivation, from an empty start, which gives the bytes a fused run from
///   one does (the conformance checks' `rust-executor-identity` holds that).
///
/// a pair with any other outcome records none, so it runs as one at its next build. a row is a
/// fact about its codegen output, so it needn't share a transaction with the outputs' records.
/// one written without them names nothing a lookup finds.
async fn record_partners<T, P>(
    core: &Core<T>,
    plan: &P,
    done: &[Produced],
) -> Result<(), EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let one_compile = |metadata: &Outcome, codegen: &Outcome| {
        matches!(
            (metadata, codegen),
            (
                Outcome::Ran {
                    run: Run::OwnedSandbox { fused: true, .. },
                    ..
                },
                Outcome::Ran {
                    run: Run::OwnedSandbox { fused: true, .. },
                    ..
                },
            ) | (
                Outcome::Ran {
                    run: Run::Derivation,
                    ..
                },
                Outcome::Ran {
                    run: Run::Derivation,
                    ..
                },
            )
        )
    };
    let partners: Vec<(StorePath, StorePath)> = plan
        .pairs()
        .iter()
        .filter(|pair| one_compile(&done[pair.metadata].outcome, &done[pair.codegen].outcome))
        .map(|pair| {
            (
                done[pair.codegen].output.clone(),
                done[pair.metadata].output.clone(),
            )
        })
        .collect();
    if partners.is_empty() {
        return Ok(());
    }
    core.cache
        .database
        .write_blocking(move |write| write.record_partners(&partners))
        .await?;
    Ok(())
}

/// what outputs are recorded with before anything reads them as the build's.
#[derive(Debug, Default)]
struct Records {
    /// each output's provenance, homed where the recorder puts it.
    outputs: Vec<OutputRecord>,
    /// each output's binding to its derivation.
    actions: Vec<shikumi_state::Binding>,
    /// what each output's run read.
    reads: Vec<(Sha256, SourceReads)>,
}

impl Records {
    /// the records of `batch`, each output's reads taken out of it, homed at `home`.
    fn of(batch: &mut [Adding], home: shikumi_state::Home) -> Self {
        let mut records = Self::default();
        for adding in batch {
            let path = adding.staged.address.path().clone();
            if let Some((derivation, family)) = &adding.record {
                records.outputs.push(OutputRecord {
                    path: path.clone(),
                    facts: Facts {
                        provenance: Provenance::Asserted,
                        nar_hash: adding.staged.nar_hash,
                        redistribution: Redistribution::Allowed,
                        family: Some(family.clone()),
                        home,
                    },
                });
                records.actions.push(shikumi_state::Binding {
                    derivation: derivation.clone(),
                    output: path.clone(),
                    origin: shikumi_state::Origin::Asserted,
                });
            }
            if let Some((key, reads)) = adding.reads.take() {
                records.reads.push((
                    key,
                    SourceReads {
                        reads,
                        output: path,
                    },
                ));
            }
        }
        records
    }

    fn extend(&mut self, other: Records) {
        self.outputs.extend(other.outputs);
        self.actions.extend(other.actions);
        self.reads.extend(other.reads);
    }

    fn is_empty(&self) -> bool {
        self.outputs.is_empty() && self.actions.is_empty() && self.reads.is_empty()
    }

    fn write(
        &self,
        write: &shikumi_state::Write<'_>,
        now_ms: i64,
    ) -> Result<(), shikumi_state::StateError> {
        write.record_outputs(&self.outputs)?;
        write.record_actions(&self.actions)?;
        write.record_source_reads(&self.reads, now_ms)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    /// a plan of `costs.len()` units, each reading the units `inputs` lists, that weighs each as
    /// `costs` says. nothing asks it for an action.
    struct Weighed {
        units: Vec<crate::Unit>,
        costs: Vec<NonZeroU32>,
    }

    impl Plan for Weighed {
        fn units(&self) -> &[crate::Unit] {
            &self.units
        }

        fn cost(&self, unit: usize) -> NonZeroU32 {
            self.costs[unit]
        }

        fn action(&self, _unit: usize, _inputs: &[StorePath]) -> Result<Action, String> {
            Err("a plan laid out is never asked for an action".to_owned())
        }
    }

    // the heights a build's units claim its slots by are its plan's costs summed. a unit costing
    // eight that nothing reads stands above a cheap one with another behind it.
    #[test]
    fn a_build_s_heights_weigh_its_plan_s_costs() {
        let unit = |name: &str, inputs: &[usize]| crate::Unit {
            name: name.to_owned(),
            inputs: inputs.to_vec(),
        };
        let cost = |cost| NonZeroU32::new(cost).unwrap();
        let plan = Weighed {
            units: vec![unit("a", &[]), unit("b", &[]), unit("c", &[1])],
            costs: vec![cost(8), cost(1), cost(1)],
        };
        let (graph, ..) = checked(&plan).unwrap();
        assert_eq!(
            graph.heights,
            [8, 2, 1],
            "the build's heights didn't weigh its plan's costs"
        );
    }

    use std::num::NonZeroUsize;

    use shikumi_action::{Family, Program, Template, Work, Writes};
    use shikumi_derivation::StoreName;
    use shikumi_testing::runtime;
    use shikumi_trace::{Chain, Step, Trace};

    use crate::{Choice, Engine, Unit};

    use crate::common;

    /// one unit, writing a file and reading nothing. with `listed`, its output is a source a
    /// program may list, and a second unit compiles reading it.
    struct One {
        units: Vec<Unit>,
        store: common::Store,
        listed: bool,
    }

    impl Plan for One {
        fn units(&self) -> &[Unit] {
            &self.units
        }

        fn listed(&self) -> crate::Listed {
            crate::Listed {
                inputs: Vec::new(),
                units: if self.listed { vec![0] } else { Vec::new() },
            }
        }

        fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
            let script = format!("{} echo lib > $out", self.store.busybox_program());
            let action = Action::new(
                StoreName::new(self.units[unit].name.clone()).map_err(|e| e.to_string())?,
                Family::new("test").map_err(|e| e.to_string())?,
                Work::Compile,
                Writes::Directory,
                "x86_64-linux",
                Program {
                    package: self.store.busybox.clone(),
                    path: "bin/busybox".to_owned(),
                },
                self.store.busybox.clone(),
            )
            .arg("sh")
            .arg("-c")
            .arg(Template::text(self.store.in_directory(&script)));
            Ok(inputs
                .iter()
                .fold(action, |action, input| action.input(input.clone())))
        }
    }

    /// a [`One`] plan built twice by one engine, each build traced. the first runs its units, and
    /// the second's walk reuses them. `plant` is given the engine's test probe before each build,
    /// with the build's number, and once more after both, with 2. the plan lists its first unit if
    /// `listed` says so.
    fn built_twice(
        listed: bool,
        plant: impl Fn(&crate::Probe, usize),
    ) -> [shikumi_trace::Finished; 2] {
        let directory = tempfile::tempdir().unwrap();
        let store = common::Store::new();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let reader = listed.then(|| Unit {
            name: "unit-1".to_owned(),
            inputs: vec![0],
        });
        let plan = Arc::new(One {
            units: std::iter::once(Unit {
                name: "unit-0".to_owned(),
                inputs: Vec::new(),
            })
            .chain(reader)
            .collect(),
            store: store.clone(),
            listed,
        });
        runtime().block_on(async {
            let (engine, fallback) = Engine::new(
                store.shared(),
                database,
                crate::config::config(
                    store.dir().clone(),
                    directory.path(),
                    NonZeroUsize::new(2).unwrap(),
                    Choice::Edit,
                ),
            )
            .await
            .unwrap();
            assert_eq!(fallback, None, "the owned sandbox can't start here");
            let mut traced = Vec::new();
            for build in 0..2 {
                plant(engine.probe(), build);
                let trace = Arc::new(Trace::start());
                {
                    let _waking = trace.waking();
                    engine
                        .build(plan.clone(), &trace, Chain::start())
                        .await
                        .unwrap();
                }
                traced.push(Arc::into_inner(trace).unwrap().finish().unwrap());
            }
            plant(engine.probe(), 2);
            traced.try_into().unwrap()
        })
    }

    /// the second of two builds, its end work and any run set-up held until its set-aside's job has
    /// started. a set-aside that waited on either never starts, and the test hangs to its deadline.
    fn built_holding_for_the_set_aside() -> shikumi_trace::Finished {
        let [_, finished] = built_twice(false, |probe, build| {
            probe
                .hold_for_set_aside
                .store(build == 1, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(
            finished
                .spans
                .iter()
                .any(|span| span.step() == Step::SetAside),
            "the build made something, so it set nothing aside"
        );
        finished
    }

    // looking for a build's sources on disk is file work, so it's the blocking pool's. with that
    // pool's one thread held, the look can't have ended.
    #[test]
    fn a_source_is_looked_for_off_the_runtime_s_workers() {
        let store = tempfile::tempdir().unwrap();
        let path = shikumi_cache::testing::path("source");
        std::fs::write(store.path().join(path.base_name()), "").unwrap();
        let local = shikumi_transport::LocalRoots::new(store.path(), store.path());
        let sources = [shikumi_outputs::NamedSource {
            path: path.clone(),
            tree: PathBuf::new(),
            lock: PathBuf::new(),
        }];
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (hold, held) = std::sync::mpsc::channel::<()>();
            let holding = shikumi_parallel::start_blocking(move || held.recv().is_err());
            let mut looking = std::pin::pin!(on_disk(local, &sources));
            let waits = std::future::poll_fn(|context| {
                std::task::Poll::Ready(looking.as_mut().poll(context).is_pending())
            })
            .await;
            drop(hold);
            assert!(waits, "a runtime worker did the look itself");
            assert!(holding.await.unwrap());
            assert_eq!(looking.await, BTreeSet::from([path]));
        });
    }

    // a build that made nothing sets its run directories aside once its units are done, which is
    // all its release names, never after its end work. its end work waits here until the
    // set-aside has started, whatever either takes.
    #[test]
    fn a_no_op_build_s_set_aside_starts_once_its_units_are_done_whatever_its_end_work_takes() {
        built_holding_for_the_set_aside();
    }

    // a build whose walk reused every unit has no run to set up, and sets aside without waiting for
    // one. a set-up, were there one, would wait for the set-aside's start. the build records no
    // RunSetup.
    #[test]
    fn a_build_whose_walk_reused_every_unit_sets_aside_without_setting_up_a_run() {
        let finished = built_holding_for_the_set_aside();
        assert!(
            finished
                .spans
                .iter()
                .all(|span| span.step() != Step::RunSetup),
            "a build with no unit to run recorded a run set-up"
        );
    }

    /// `short` units reading nothing and nothing reading them, then a chain of `tall` units, the
    /// chain's first reading nothing. all are ready together but the chain's later units, and the
    /// chain's first is taller than every short unit. each writes its own name.
    struct Wave {
        units: Vec<Unit>,
        store: common::Store,
    }

    impl Wave {
        fn new(store: &common::Store, short: usize, tall: usize) -> Self {
            let shorts = (0..short).map(|i| Unit {
                name: format!("s{i}"),
                inputs: Vec::new(),
            });
            let chain = (0..tall).map(|i| Unit {
                name: format!("t{i}"),
                inputs: if i == 0 {
                    Vec::new()
                } else {
                    vec![short + i - 1]
                },
            });
            Self {
                units: shorts.chain(chain).collect(),
                store: store.clone(),
            }
        }
    }

    impl Plan for Wave {
        fn units(&self) -> &[Unit] {
            &self.units
        }

        fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String> {
            let name = &self.units[unit].name;
            let script = format!("{} echo {name} > $out", self.store.busybox_program());
            let package = self.store.busybox.clone();
            let mut action = Action::new(
                StoreName::new(name.clone()).map_err(|e| e.to_string())?,
                Family::new("test").map_err(|e| e.to_string())?,
                Work::Compile,
                Writes::File,
                "x86_64-linux",
                Program {
                    package: package.clone(),
                    path: "bin/busybox".to_owned(),
                },
                package,
            )
            .arg("sh")
            .arg("-c")
            .arg(Template::text(self.store.in_directory(&script)));
            for input in inputs {
                action = action.input(input.clone());
            }
            Ok(action)
        }
    }

    // every unit of a wave whose first act is admission is in admission's queue by the end of the
    // run's poll that found it ready, before any unit's task runs. on a runtime of one thread, no
    // task is polled until that poll ends, so an ask a unit's task makes can't be there yet.
    // grants past the first places then go by priority. the wave's tallest unit, listed last, is
    // admitted ahead of every short unit that wasn't admitted at once.
    #[test]
    fn every_ready_unit_is_queued_by_the_run_s_poll_and_granted_by_priority() {
        const SHORT: usize = 24;
        const TALL: usize = 4;
        // two slots give admission two open places and two lead places.
        const PLACES: usize = 4;
        let directory = tempfile::tempdir().unwrap();
        let store = common::Store::new();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let plan = Arc::new(Wave::new(&store, SHORT, TALL));
        let (finished, first_poll) = runtime().block_on(async {
            let (engine, fallback) = Engine::new(
                store.shared(),
                database,
                crate::config::config(
                    store.dir().clone(),
                    directory.path(),
                    NonZeroUsize::new(2).unwrap(),
                    Choice::Edit,
                ),
            )
            .await
            .unwrap();
            assert_eq!(fallback, None, "the owned sandbox can't start here");
            let trace = Arc::new(Trace::start());
            {
                let _waking = trace.waking();
                engine.build(plan, &trace, Chain::start()).await.unwrap();
            }
            let first_poll = *engine.probe().first_poll.lock().unwrap();
            (
                Arc::into_inner(trace).unwrap().finish().unwrap(),
                first_poll,
            )
        });
        let (found, queued) = first_poll.expect("the run recorded its first poll");
        assert_eq!(found, SHORT + 1, "the run found {found} units ready");
        assert!(
            queued + PLACES >= found,
            "{queued} of the {found} units the run found ready waited in admission's queue as its \
         poll ended"
        );
        // each unit's admission grant, from the first span it released.
        let mut granted: Vec<(u64, String)> = finished
            .units
            .iter()
            .filter_map(|line| {
                let name = line.unit.as_str();
                finished.spans.iter().find_map(|span| {
                    (span.unit().map(|unit| unit.as_str()) == Some(name))
                        .then(|| {
                            span.released().iter().find_map(|release| match *release {
                                shikumi_trace::Release::Queued {
                                    resource: shikumi_trace::Resource::Admission,
                                    granted_ns,
                                    ..
                                } => Some((granted_ns, name.to_owned())),
                                _ => None,
                            })
                        })
                        .flatten()
                })
            })
            .collect();
        granted.sort();
        let order: Vec<&str> = granted.iter().map(|(_, unit)| unit.as_str()).collect();
        let tall_at = order.iter().position(|unit| *unit == "t0");
        assert!(
            tall_at.is_some_and(|at| at < PLACES),
            "the tallest unit wasn't among the first {PLACES} admitted: {order:?}"
        );
    }

    shikumi_closed::closed_set! {
        /// how a guarded build is halted once its run has asked for its first wave.
        enum Halting {
            /// the first unit admitted fails.
            Failure,
            /// the build is asked to stop, as a first Ctrl-C asks it.
            Interrupt,
            /// another part of the build fails, which stops the run.
            Stop,
        }
    }

    /// a wave of short units built on one slot and halted as `how` says while most of the wave
    /// waits for admission. returns the asks left in admission's queue, and its free places
    /// against all of them.
    fn halted(how: Halting) -> (usize, usize, usize) {
        const SHORT: usize = 24;
        let directory = tempfile::tempdir().unwrap();
        let store = common::Store::new();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let plan = Arc::new(Wave::new(&store, SHORT, 1));
        runtime().block_on(async {
            let (engine, fallback) = Engine::new(
                store.shared(),
                database,
                crate::config::config(
                    store.dir().clone(),
                    directory.path(),
                    NonZeroUsize::MIN,
                    Choice::Edit,
                ),
            )
            .await
            .unwrap();
            assert_eq!(fallback, None, "the owned sandbox can't start here");
            match how {
                Halting::Stop => engine
                    .probe()
                    .stop_after_first_poll
                    .store(true, std::sync::atomic::Ordering::Relaxed),
                // the first short unit, admitted at once, fails as its work begins.
                Halting::Failure => *engine.probe().failing.lock().unwrap() = Some(0),
                Halting::Interrupt => {}
            }
            let (ask, asked) = tokio::sync::watch::channel(false);
            let rooting = crate::Rooting {
                generations: shikumi_outputs::Generations::for_worktree(
                    &directory.path().join("worktree"),
                    NonZeroUsize::new(2).unwrap(),
                ),
                cached: false,
                interrupt: Some(asked),
                owner: false,
                registered: crate::Registered::done(),
            };
            let trace = Arc::new(Trace::start());
            // on a runtime of one thread, this runs only as the build yields, so it asks once the
            // run's first poll has asked for the wave and ended.
            let interrupting = async {
                if !matches!(how, Halting::Interrupt) {
                    return;
                }
                engine.probe().first_poll().await;
                ask.send_replace(true);
            };
            let (built, ()) = tokio::join!(
                async {
                    let _waking = trace.waking();
                    engine
                        .build_rooted(plan, &trace, Chain::start(), &rooting)
                        .await
                },
                interrupting
            );
            let halted = built.is_err();
            drop(built);
            let outcomes: Vec<(String, String)> = Arc::into_inner(trace)
                .unwrap()
                .finish()
                .unwrap()
                .units
                .iter()
                .map(|line| (line.unit.to_string(), format!("{:?}", line.outcome)))
                .collect();
            let first_poll = *engine.probe().first_poll.lock().unwrap();
            assert!(
                first_poll.is_some_and(|(_, waiting)| waiting > 0),
                "no ask waited in admission's queue as the run first asked: {first_poll:?}"
            );
            assert!(
                halted,
                "a build halted by {how:?} returned as if whole: {outcomes:?}"
            );
            let admission = &engine.core.admission;
            (admission.waiting(), admission.free(), admission.count())
        })
    }

    // a lifecycle guard, not a fail-first test. a stop, an interrupt and a failure each leave no
    // ask in admission's queue and every place free, a unit asked for and not yet granted
    // included, since the run gives up its asks as it halts.
    #[test]
    fn a_halted_run_leaves_no_ask_in_admission_s_queue_and_every_place_free() {
        for &how in Halting::ALL {
            let (waiting, free, places) = halted(how);
            assert_eq!(
                (waiting, free),
                (0, places),
                "after {how:?}, {waiting} asks waited in admission's queue and {free} of {places} \
             places were free"
            );
        }
    }

    // a build with a unit to run still sets its run up, the held set-up inside its RunSetup step.
    #[test]
    fn a_build_with_a_unit_to_run_still_sets_up_its_run() {
        const HELD_NS: u64 = 100_000_000;
        let [first, _] = built_twice(false, |probe, _| {
            probe
                .set_up_delay_ns
                .store(HELD_NS, std::sync::atomic::Ordering::Relaxed);
        });
        let set_up: Vec<u64> = first
            .spans
            .iter()
            .filter(|span| span.step() == Step::RunSetup)
            .map(|span| span.end_ns() - span.start_ns())
            .collect();
        assert!(
            set_up.len() == 1 && set_up[0] >= HELD_NS,
            "the build that ran its unit set up as {set_up:?}"
        );
    }

    // a build whose listed units are all reused compiles nothing that waits for the listed
    // sources, so it asks for no batch, while the build that made them asked for one.
    #[test]
    fn a_build_whose_listed_units_are_all_reused_asks_for_no_batch() {
        use std::sync::atomic::Ordering;
        let asked = std::sync::Mutex::new(Vec::new());
        built_twice(true, |probe, _| {
            asked
                .lock()
                .unwrap()
                .push(probe.batches.swap(0, Ordering::Relaxed));
        });
        assert_eq!(
            asked.into_inner().unwrap(),
            [0, 1, 0],
            "the batches asked before either build, by the first and by the second"
        );
    }
}
