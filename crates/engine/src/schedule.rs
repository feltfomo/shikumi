//! the dataflow schedule of one build: the walk, the run and the adder, and the shutdown every
//! part of a build ends through. what each part does and why, and what it costs, is in
//! docs/explanation/architecture.md, under Early cutoff, Execution, Provenance and Scale.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    Chain, Moment, Outcome, Resource, Run, SpanId, Step, Trace, UnitName, WakeSource, monotonic_ns,
};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::jobserver::Jobserver;
use crate::owned::{Handoff, Release, Running, Staged, Staging};
use crate::plan::{Graph, Pair};
use crate::queue::Place;
use crate::{
    Asked, Built, Core, EngineError, Input, Node, Plan, Produced, RootedBy, Rooting, Seeds, Spent,
};

/// an owned unit's output on its way to the store.
struct Adding {
    /// the action index's entry the output is recorded under, with the output's family: none for
    /// a node, which no action made, so nothing records it and nothing confirms it.
    record: Option<(StorePath, Family)>,
    staged: Staged,
    /// what the run read of its source, under its unit's source-reads key, to record beside the
    /// output.
    reads: Option<(Sha256, String)>,
    /// the output's share of the build's room, given back once the store has it, or once nothing
    /// is left to compile, when the build's quiet takes it whole ([`Held::free_room`]).
    room: Option<OwnedSemaphorePermit>,
    /// what released the output: its run's last step, and the room it queued for.
    chain: Chain,
    /// when it was sent to the adder, which then queues it behind the adder's last write.
    sent: Moment,
}

/// the inputs a build adds or builds before units that read them can run, once the store has
/// them, with what released them.
#[derive(Clone)]
struct Placed {
    chain: Chain,
}

/// what a unit is made into from its inputs' outputs: an action to run, with its derivation, or a
/// node the engine writes.
enum Recipe {
    Run(Box<Ran>),
    Write(Written),
}

/// an action to run, with its derivation.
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
/// reaches is walked without the build's map or its lock, away from the runtime's thread.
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

/// what a unit's task takes of what the walk made of it: its recipe, its key, what its lookup
/// found and what released that.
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
    /// a run under the unit's source-reads key whose reads still hold.
    /// with whether the run's record is due for a refresh, which reusing it then writes.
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
        due: record.due(now_ms()),
    })
}

/// what a lookup finds: each derivation's output in the action index, and each source-reads key's
/// runs.
type Looked = (
    HashMap<StorePath, StorePath>,
    HashMap<Sha256, Vec<Recorded>>,
);

/// [`looked_up`] in a read of its own on the blocking pool, for a caller on the runtime's thread.
async fn look_up<T: StoreTransport>(
    core: &Core<T>,
    wanted: Vec<(StorePath, Option<Sha256>)>,
) -> Result<Looked, EngineError> {
    Ok(core
        .database
        .read_blocking(move |read| looked_up(read, &wanted))
        .await?)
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

/// the time now, as the source-reads index records it.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// a unit's end of a pair that runs as one process, which its task alone holds. each side holds
/// only what it may use, so neither can send the other's message.
enum End {
    Metadata {
        /// says whether the metadata unit has to run, having found no output to reuse, with what
        /// released its answer.
        wanted: oneshot::Sender<(bool, Chain)>,
        /// the released output, or that the metadata unit runs alone.
        handoff: oneshot::Receiver<Handoff>,
    },
    Codegen {
        wanted: oneshot::Receiver<(bool, Chain)>,
        handoff: oneshot::Sender<Handoff>,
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
    /// where the build stands among the engine's builds and confirmations, and each unit's
    /// height, which together order its units' claims on the engine's build slots.
    started: u64,
    heights: Arc<[u32]>,
    /// a permit per byte of owned outputs the build may keep waiting for the store.
    room: Arc<Semaphore>,
    /// the bytes of the build's outputs waiting for room, under which, up to the room's size, its
    /// units are granted unit-work places.
    parked: crate::queue::Gate,
    /// the units of the run that may still start a process.
    unsettled: Unsettled,
    /// the owned sandbox's pool of tokens, the engine's, which the build holds while it runs.
    jobserver: Option<Arc<Jobserver>>,
    /// whether each unit is a pair's metadata unit, whose program run alone stops part way and
    /// leaves no warm state to keep.
    metadata: Arc<[bool]>,
    /// each paired unit's partner. a paired unit's own lookup takes only the action index: the
    /// walk decides a pair's source-reads hits for both units at once.
    partner: Arc<[Option<usize>]>,
    /// what finished runs left warm, each with what released it, kept and published only once
    /// every unit is done: a keep's renames and stats and a publish's NAR and add are file work
    /// of Shikumi's own, which never runs beside a compiler.
    warm_left: Mutex<Vec<LeftWarm>>,
    /// keeping and publishing those, joined before the build returns. it holds a task per unit
    /// that ran with warm state at most, and each waits for the warm store's room to publish.
    warming: Mutex<JoinSet<(Option<StorePath>, Chain)>>,
    /// what went wrong with warm state, reported with the build rather than failing it.
    warnings: Mutex<Vec<String>>,
    /// warm directories runs couldn't finish where they stood, given back before the build returns.
    leftovers: Arc<crate::warm::Leftovers>,
    /// what the build's runs were seeded from, and what they reused.
    counts: crate::warm::Counts,
    /// the paths the build adds or builds for its plan's inputs, which a unit reading one of them
    /// waits for before it runs, and nothing else does.
    placing: BTreeSet<StorePath>,
    /// the plan's inputs kept on disk that the store lacked, by their place in the plan's inputs:
    /// the adder adds one once an output that refers to it is added.
    unadded: HashMap<StorePath, usize>,
    /// the inputs' placing, once it's done.
    placed: watch::Receiver<Option<Placed>>,
    /// what each unit's program printed when it succeeded, by unit.
    printed: Mutex<Vec<(usize, String)>>,
    /// the source-reads records units reused that are due for a refresh, written together once
    /// the units are done.
    refreshes: Mutex<Vec<(Sha256, StorePath)>>,
    /// every node the build has made, by its path, whose named inputs a run reading it is shown.
    nodes: Mutex<HashMap<StorePath, Arc<Reach>>>,
    /// set once a part of the build fails, which stops the others: each ends its tasks and
    /// waits for them before it returns, so nothing still holds the build when it's taken apart.
    stopping: watch::Sender<bool>,
    /// outputs a unit built as a derivation reads, which the daemon's build reads from the store,
    /// with the unit's chain: the adder adds these as they're asked for, as a batch the need
    /// released.
    needs: mpsc::Sender<Ask<Vec<StorePath>>>,
    /// set once the build is asked to stop, from its rooting.
    interrupt: Option<watch::Receiver<bool>>,
    /// the bytes a unit's output needs that the room doesn't have: the adder makes room by adding
    /// the oldest outputs it holds and removing their directories, as it does once what it holds
    /// passes the room's high mark ([`room_marks`]). it's the room's exception to the rule against file
    /// work beside a compiler, since a build waiting on nothing would never finish. each ask
    /// carries the asking unit's chain, which the batch it forms waits for.
    room_asks: mpsc::Sender<Ask<u64>>,
    /// where the build hands its worktree what hasn't landed when its units are done: a build
    /// that roots in a worktree, runs in the owned sandbox and was given a place for it.
    handing: Option<crate::ingest::Handing>,
    /// the generations of the worktree the build roots in, whose pending paths it reads once
    /// they're added.
    pending: Option<shikumi_outputs::Generations>,
}

/// the units of a build's run that may still start a process, which a wait for the build's room
/// is for: each is settled once, as its output goes to the adder or as its task ends, whichever
/// comes first, and a unit reused before the run starts never counts.
struct Unsettled {
    left: AtomicUsize,
    settled: Box<[AtomicBool]>,
}

impl Unsettled {
    fn new(done: &[Option<Done>]) -> Self {
        Self {
            left: AtomicUsize::new(done.iter().filter(|done| done.is_none()).count()),
            settled: done
                .iter()
                .map(|done| AtomicBool::new(done.is_some()))
                .collect(),
        }
    }

    fn settle(&self, unit: usize) {
        if !self.settled[unit].swap(true, Ordering::AcqRel) {
            self.left.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// whether every unit of the run is settled: nothing compiles from here.
    fn none_left(&self) -> bool {
        self.left.load(Ordering::Acquire) == 0
    }
}

/// why a part of a build ended before its work did.
enum Halt {
    /// it failed.
    Failed(EngineError),
    /// another part failed first, and this one stopped.
    Stopped,
    /// the build was asked to stop: the units were stopped, and the rest saves what they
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

/// what a build learned before it asks the store: that the guards held and every unit is
/// reused, or what the walk found, why the store is asked, and the generations' manifests and
/// snapshots with what released them.
enum Decided {
    Reused {
        walked: Vec<Option<Walked>>,
        chain: Chain,
        generation: shikumi_outputs::Generation,
    },
    Ask {
        walked: Vec<Option<Walked>>,
        chain: Chain,
        found: Vec<Option<StorePath>>,
        asked: Asked,
        roots: Roots,
    },
}

/// what the worktree's generations root, read for a build that asks the store: the paths the
/// newest generation names, the snapshots the kept ones had, and what released the read.
struct Roots {
    rooted: Vec<StorePath>,
    had: BTreeSet<StorePath>,
    read: Chain,
}

/// a unit whose inputs are done: their outputs, whether any rests on a source-reads hit, and what
/// released them.
struct Ready {
    inputs: Arc<[StorePath]>,
    rests: bool,
    chain: Chain,
}

/// a unit's output, and whether it rests on an output a lookup found through the source-reads
/// index in this build: such an output stands for an action no sandbox ran, so whatever is built
/// on it is asserted until a derivation of that action confirms it.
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

struct Done {
    produced: Produced,
    rests: bool,
    /// what released the output, which releases the units that read it. none for a unit reused
    /// from the hold's answer: every unit's start rests on what released that answer already.
    chain: Chain,
}

/// the most owned outputs waiting for the adder at once, however small.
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
    // checking the plan walks every edge, which on the runtime's one thread would hold every
    // other step there, so it's the pool's, as a step of its own.
    let mut released = released;
    let (graph, names) = {
        let plan = plan.clone();
        trace
            .time_step(
                &mut released,
                Step::Planning,
                None,
                shikumi_parallel::run(move || checked(&*plan)),
            )
            .await?
    };
    let mut partner = vec![None; units.len()];
    for pair in plan.pairs() {
        partner[pair.metadata] = Some(pair.codegen);
        partner[pair.codegen] = Some(pair.metadata);
    }
    let partner: Arc<[Option<usize>]> = partner.into();
    // what settling a worktree's pending paths discarded, and the hold that keeps what it added
    // until the build holds what it reads.
    let settled = Mutex::new(Vec::new());
    let settling = T::Hold::default();
    // the store is opened as soon as anything says the build will ask it: at once for a build
    // whose guards can't hold, and otherwise at the walk's first unit the index doesn't know,
    // while the walk goes on.
    let (miss, missed) = oneshot::channel::<Chain>();
    let guarded =
        rooting.is_some_and(|rooting| rooting.cached) && core.store.local_roots().is_some();
    let miss = if guarded {
        Some(miss)
    } else {
        let _ = miss.send(released.clone());
        None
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
    // the walk, the guards and, where they fail, the generations' manifests and the newest one's
    // snapshots, read so they go out with the query, all go on while the store opens.
    let deciding = async {
        let (walked, mut chain) = walk(core, &plan, &names, &graph, trace, &released, miss).await?;
        // what the walk found, by unit, and as the set the guards hold to the newest generation:
        // a pass over every unit, so it's the pool's, as a state step of its own.
        let guarded = rooting.is_some();
        let (walked, found, outputs, snapshot_names) = trace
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
                    let (outputs, names) = if guarded {
                        let outputs: Option<BTreeSet<StorePath>> = found.iter().cloned().collect();
                        let names = crate::warm::snapshot_names(found.iter().flatten());
                        (outputs, names)
                    } else {
                        (None, Default::default())
                    };
                    (walked, found, outputs, names)
                }),
            )
            .await;
        // an output the walk found that an earlier build in the worktree returned before it
        // landed is added now, so the guards and the store see it; nothing else pending is
        // waited for. an input pending there needs no wait, since the build adds what the store
        // lacks of its inputs itself.
        if let Some(rooting) = rooting {
            let wanted: BTreeSet<StorePath> = found.iter().flatten().cloned().collect();
            let added = crate::ingest::settle(
                &*core.store,
                &core.database,
                &core.dir,
                &rooting.generations,
                (&wanted, &settling),
                (trace, &mut chain),
            )
            .await?;
            settled
                .lock()
                .expect("no panic holds what settling discarded")
                .extend(added.discarded.iter().map(ToString::to_string));
        }
        let Some(rooting) = rooting else {
            let roots = Roots {
                rooted: Vec::new(),
                had: BTreeSet::new(),
                read: chain.clone(),
            };
            return Ok::<_, EngineError>(Decided::Ask {
                walked,
                chain,
                found,
                asked: Asked::Store(None),
                roots,
            });
        };
        let local = core.store.local_roots();
        let guarding = rooting.generations.rooted(
            &core.dir,
            local,
            rooting.cached,
            outputs,
            &snapshot_names,
            trace.lock_waits().on_wait(),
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
                shikumi_parallel::blocking(move || {
                    (generations.rooting(&dir), generations.snapshots())
                }),
            )
            .await;
        Ok(Decided::Ask {
            walked,
            chain,
            found,
            asked: Asked::Store(Some(guard)),
            roots: Roots {
                rooted: rooted.0,
                had: rooted.1,
                read,
            },
        })
    };
    let (decided, connected) = tokio::join!(deciding, connecting);
    let settled = settled
        .into_inner()
        .expect("no panic holds what settling discarded");
    let (
        walked,
        mut chain,
        found,
        asked,
        Roots {
            rooted: rooted_before,
            had,
            read,
        },
    ) = match decided? {
        Decided::Reused {
            walked,
            chain,
            generation,
        } => {
            let mut built = reuse(core, &names, &graph, (walked, generation), trace, chain).await?;
            built.spent.keep(graph);
            built.warnings.splice(0..0, settled);
            return Ok(built);
        }
        Decided::Ask {
            walked,
            chain,
            found,
            asked,
            roots,
        } => (walked, chain, found, asked, roots),
    };
    chain.join(&read);
    match connected? {
        Some(connected) => chain.join(&connected),
        None => {
            trace
                .time_step(&mut chain, Step::Connect, None, core.store.open())
                .await?;
        }
    }
    let hold = Arc::new(T::Hold::default());
    let named: Vec<StorePath> = {
        let mut named: Vec<StorePath> = found
            .iter()
            .flatten()
            .chain(crate::inputs::held(plan.inputs()))
            .chain(&rooted_before)
            .chain(&had)
            .cloned()
            .collect();
        named.sort();
        named.dedup();
        named
    };
    let valid = trace
        .time_step(&mut chain, Step::Hold, None, core.store.hold(&hold, &named))
        .await?;
    // what the hold's answer makes of every unit and input is a pass over each, so it's the
    // pool's, as a state step of its own: on the runtime's one thread it would hold every step
    // there, with nothing recorded.
    let Reusing {
        graph,
        valid,
        walked,
        on_disk,
        placing,
        unadded,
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
    // held from the run's setup until its units are done, so the worktree's owner adds nothing
    // beside them: past one chunk of its adds, if it's adding, which the run's setup waited for.
    let compiling = match rooting {
        Some(rooting) => {
            let asked = trace.now();
            let held = crate::ingest::compiling(&rooting.generations).await?;
            chain.queued(Resource::Ingest, asked, trace.now());
            Some(held)
        }
        None => None,
    };
    // the reused records' refresh and the lost ones' forgetting are bookkeeping no unit reads, so
    // they're written beside the run.
    let bookkeeping = refresh(core, trace, &chain, refreshed, gone);
    // setting up the run, from here until its units start, is a step of the build's own: no unit
    // can start before it ends, and nothing else names the time it takes.
    let setting_up = trace.now();
    // only the owned sandbox runs a pair as one process, and only when neither unit was reused.
    let mut ends: Vec<Option<End>> = (0..units.len()).map(|_| None).collect();
    if core.owned.is_some() {
        for pair in plan.pairs() {
            if done[pair.metadata].is_none() && done[pair.codegen].is_none() {
                let (wanted, told) = oneshot::channel();
                let (handoff, handed) = oneshot::channel();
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
    }
    // what's waiting is bounded by the room's bytes; the channel's own bound only caps how many
    // small outputs wait at once.
    let (adds, pending) = mpsc::channel(ADDS);
    let (needs, needed) = mpsc::channel(ADDS);
    let (room_asks, asked_room) = mpsc::channel(ADDS);
    let jobserver = match &core.owned {
        Some(owned) => Some(owned.pool()?),
        None => None,
    };
    let mut metadata = vec![false; units.len()];
    for pair in plan.pairs() {
        metadata[pair.metadata] = true;
    }
    let (place, placed) = watch::channel(None);
    let shared = Arc::new(Build {
        started: core
            .started
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        heights: graph.heights.as_slice().into(),
        core: core.clone(),
        metadata: metadata.into(),
        partner,
        warm_left: Mutex::new(Vec::new()),
        warming: Mutex::new(JoinSet::new()),
        warnings: Mutex::new(settled),
        leftovers: crate::warm::Leftovers::new(),
        counts: crate::warm::Counts::default(),
        plan,
        names,
        trace: trace.clone(),
        hold,
        staging: Staging::new(
            core.owned.as_ref(),
            Arc::clone(&on_disk),
            u64::from(core.queued),
        ),
        slots: crate::owned::Slots::default(),
        room: Arc::new(Semaphore::new(core.queued as usize)),
        parked: crate::queue::Gate::new(&core.units, u64::from(core.queued)),
        unsettled: Unsettled::new(&done),
        jobserver,
        placing,
        unadded,
        placed,
        printed: Mutex::new(Vec::new()),
        refreshes: Mutex::new(Vec::new()),
        nodes: Mutex::new(nodes),
        stopping: watch::channel(false).0,
        interrupt: rooting.and_then(|rooting| rooting.interrupt.clone()),
        needs,
        room_asks,
        pending: rooting.map(|rooting| rooting.generations.clone()),
        handing: match (rooting, &core.owned) {
            (
                Some(Rooting {
                    late: Some(late),
                    generations,
                    ..
                }),
                Some(_),
            ) => Some(crate::ingest::Handing::new(late, generations.clone())),
            _ => None,
        },
    });
    // the inputs the store lacks are added or built beside the units, which wait only where they
    // read one of them, so a unit's seeding overlaps the add.
    let placing = async {
        let mut placed = chain.clone();
        let sent = crate::inputs::place(
            &*core.store,
            shared.plan.inputs(),
            &valid,
            &shared.staging.on_disk(),
            trace,
            &mut placed,
        )
        .await?;
        crate::added(trace, &core.dir, &shared.placing);
        let _ = place.send(Some(Placed { chain: placed }));
        Ok::<_, EngineError>(sent)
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
    // from here until every unit is done, the build's quiet is held.
    let units_from = trace.now();
    let mut ready = chain.clone();
    let set_up = trace.step(&mut ready, Step::RunSetup, None, setting_up, units_from);
    let (ran, added, placed, booked) = tokio::join!(
        async {
            run(&shared, &graph, done, walked, ends, adds, &ready)
                .await
                .map_err(failing(0))
        },
        async {
            add(&shared, pending, (needed, asked_room))
                .await
                .map_err(failing(1))
        },
        async {
            placing
                .await
                .map_err(|error| failing(2)(Halt::Failed(error)))
        },
        async {
            bookkeeping
                .await
                .map_err(|error| failing(3)(Halt::Failed(error)))
        },
    );
    drop(compiling);
    let filled = shared.staging.filled();
    // a build asked to stop saved what its units finished: the adder added it, and the warm
    // work below keeps what their runs left, before the build says it was interrupted.
    let built = match (ran, added, placed, booked) {
        (Ok(ran), Ok(added), Ok(placed), Ok(booked)) => Ok((ran, added, placed, booked)),
        (Err(Halt::Interrupted), Ok(_), Ok(_), Ok(_)) => Err(EngineError::Interrupted),
        (ran, added, placed, booked) => {
            let mut halts = [ran.err(), added.err(), placed.err(), booked.err()];
            let part = *first
                .get()
                .expect("a part stops only once another has failed");
            match halts[part].take() {
                Some(Halt::Failed(error)) => Err(error),
                _ => unreachable!("the first part to fail recorded its failure"),
            }
        }
    };
    // every unit is done, so what their runs left warm is kept and published now, and joined,
    // and what it left given back, however the units ended: a failed build's keeps and publishes
    // finish before it returns, and its warnings go with its error.
    let left = std::mem::take(
        &mut *shared
            .warm_left
            .lock()
            .expect("no panic holds what the build's runs left warm"),
    );
    let quiet = trace.now();
    // a build that hands over hands each run's keep and publish to the worktree's owner with its
    // key's lock, so the build returns without them; the owner does them once it holds what the
    // build handed it, in its lane off the worktree's compilers.
    let mut keeps = Vec::new();
    let hands_keeps =
        built.is_ok() && hands_at_end(&shared) && left.iter().any(|left| left.warm.in_slot());
    // a wait for the worktree's ingest lock, which another build's owner may hold, holds up
    // everything after it here: the warm work, the hand-over and the build's end, which each
    // name it.
    let mut begun = Chain::of(Vec::new());
    if hands_keeps
        && let Some(handing) = &shared.handing
        && let Err(error) = handing.begin((&shared.trace, &mut begun)).await
    {
        shared
            .warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .push(format!("handing the runs' sessions to the owner: {error}"));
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
        if handed_begun && let Some(keep) = warm.hand(&name) {
            keeps.push(keep);
            handed_warm.push(warm);
            continue;
        }
        chain.queued(Resource::Quiet, asked, quiet);
        chain.join(&begun);
        shared.finish_warm(unit, warm, name, chain);
    }
    if !keeps.is_empty()
        && let Some(handing) = &shared.handing
    {
        handing.hand_keeps();
    }
    // what's left of each handed warm directory grows with its unit's session, the files it was
    // seeded with among them, so it's freed on the data-parallel pool, starting now, beside the
    // adder's last batches and the warm work: freed on the runtime's thread, a build's worth would
    // hold those behind it. the leftovers go back only once it's freed, so one still placed goes
    // to them as its drop says, while the build lives.
    let freeing = shikumi_parallel::free(handed_warm);
    let mut warming = std::mem::take(
        &mut *shared
            .warming
            .lock()
            .expect("no panic holds the build's warming"),
    );
    let mut snapshots = BTreeSet::new();
    // what rooting names includes the snapshots the warm work published.
    let mut warmed = Chain::of(Vec::new());
    while let Some(joined) = warming.join_next().await {
        match joined {
            Ok((published, chain)) => {
                snapshots.extend(published);
                warmed.join(&chain);
            }
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                unreachable!("warming is aborted only when the build is dropped: {error}")
            }
        }
    }
    // the leftovers go back once the handed warm directories are freed, since one still placed
    // goes to them as it's dropped. neither touches what the hand-over reads, so both run beside
    // it, and both have ended before the build is taken apart.
    let giving_back = async {
        freeing.await;
        shared.leftovers.give_back(&shared.warnings).await;
    };
    // what the adder hadn't landed when the units were done goes to the worktree's owner, each
    // output out of its run directory before the staging takes the directories away.
    // it's a step of the build's records, which the tidy and the rooting wait for, after the
    // adder's last records and the warm work.
    let handing_over = async {
        match built {
            Ok((done, mut added, source_bytes, booked)) if !added.unlanded.is_empty() => {
                let handing = shared
                    .handing
                    .as_ref()
                    .expect("only a build that hands over leaves adds unlanded");
                let mut released = added.chain.clone();
                released.join_all([&warmed, &begun]);
                // the hand-over starts once it holds the worktree's ingest lock, so a wait for
                // another build's hold on it releases the hand-over's span.
                if let Err(error) = handing.begin((trace, &mut released)).await {
                    return (Err(error), None);
                }
                let (unlanded, records) = (
                    std::mem::take(&mut added.unlanded),
                    std::mem::take(&mut added.records),
                );
                let (handed, span) = trace
                    .time_async(
                        Step::State,
                        None,
                        released.released(),
                        hand_over(&shared, unlanded, records, &mut spent),
                    )
                    .await;
                (
                    handed.map(|()| (done, added, source_bytes, booked)),
                    Some(span),
                )
            }
            other => (other, None),
        }
    };
    let ((), (built, handed)) = tokio::join!(giving_back, handing_over);
    chain.join(&begun);
    if let Some(span) = handed {
        chain.wait_for(span);
    }
    let handed_over = handed.is_some() && built.is_ok();
    // the run directories go aside whole, off every unit's path, for the worktree's ingest owner
    // to remove, unless the handover took them; a failed build's go with its staging.
    if let Ok((done, added, ..)) = &built
        && !handed_over
    {
        let set_aside = {
            let shared = shared.clone();
            // it waits for the units to be done and their outputs added, which the build's own
            // chain names only further on.
            let mut aside = chain.clone();
            aside
                .join_all(std::iter::once(&added.chain).chain(done.iter().map(|done| &done.chain)));
            let (set_aside, span) = trace
                .time_async(
                    Step::SetAside,
                    None,
                    aside.released(),
                    shikumi_parallel::blocking(move || shared.staging.set_aside()),
                )
                .await;
            chain.wait_for(span);
            set_aside
        };
        if let Err(error) = set_aside {
            shared
                .warnings
                .lock()
                .expect("no panic holds the build's warnings")
                .push(format!(
                    "setting the build's run directories aside: {error}"
                ));
        }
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
        refreshes,
        nodes,
        unadded,
        placing,
        handing,
        ..
    } = Arc::into_inner(shared).expect("every task of the build has finished");
    // a pass over every unit to free, which the runtime's thread would pay before rooting.
    spent.keep((nodes, unadded, placing));
    let refreshes = refreshes
        .into_inner()
        .expect("no panic holds the build's refreshes");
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
    let (done, sent, source_bytes) = match built {
        Ok((done, added, source_bytes, ())) => {
            let Added {
                sent,
                chain: added,
                inputs_sent,
                ..
            } = added;
            chain.join_all(std::iter::once(&added).chain(done.iter().map(|done| &done.chain)));
            (done, sent, source_bytes + inputs_sent)
        }
        Err(error) => {
            // the tidy bounds the sessions the warm work kept, as a build that succeeded does,
            // and waits for every unit to end, which a build that didn't finish its units has no
            // output of each to say.
            chain.join(&warmed);
            chain.wait_for(set_up);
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
    let mut done: Vec<Produced> = done.into_iter().map(|done| done.produced).collect();
    // only an output a unit ran for was sent.
    for produced in done.iter_mut() {
        if matches!(produced.outcome, Outcome::Ran { .. })
            && let Some(sent) = sent.get(&produced.output)
        {
            produced.sent = *sent;
        }
    }
    // the sessions are tidied while the outputs are rooted, since neither reads the other.
    // the tidy bounds the sessions the warm work kept.
    chain.join(&warmed);
    trace.step(&mut chain, Step::Results, None, ending, trace.now());
    let tidied_after = chain.clone();
    let tidying = tidy(core, trace, &tidied_after, ran);
    // a build that handed paths over names the whole set for the worktree's owner to write once
    // the rest is in, and writes no generation itself: what it roots is the owner's to write,
    // which holds the paths it names as it does. one that didn't writes the whole set here.
    let handed = handing.as_ref().filter(|handing| handing.handed());
    // what the rooting names grows with the build's outputs and what the worktree held, so it's
    // worked out on the pool, inside the rooting's own step; the units and the snapshots come
    // back for the build's result.
    let rooting = async {
        let Some(rooting) = rooting else {
            return Ok::<_, EngineError>((done, snapshots, None));
        };
        let naming = shikumi_parallel::run(move || {
            let outputs: BTreeSet<StorePath> = done
                .iter()
                .map(|produced| produced.output.clone())
                .collect();
            let snapshot_names = crate::warm::snapshot_names(&outputs);
            let had: BTreeSet<StorePath> = had
                .into_iter()
                .filter(|path| valid.contains(path))
                .collect();
            let live =
                shikumi_outputs::Rooted::new(outputs, snapshots.clone(), &had, &snapshot_names);
            let found: BTreeSet<StorePath> = rooted_before
                .into_iter()
                .filter(|path| valid.contains(path))
                .collect();
            (done, snapshots, live, found)
        });
        let mut rooted = chain.clone();
        if let Some(handing) = handed {
            // the build holds the worktree's ingest lock already.
            let (done, snapshots) = trace
                .time_step(&mut rooted, Step::Rooting, None, async {
                    let (done, snapshots, live, _) = naming.await;
                    handing.root(live).await?;
                    Ok::<_, EngineError>((done, snapshots))
                })
                .await?;
            return Ok((done, snapshots, Some((None, rooted))));
        }
        let (done, snapshots, live, found) = trace
            .time_step(&mut rooted, Step::Rooting, None, naming)
            .await;
        // a build whose handing began holds the worktree's ingest lock already, through another
        // open file, which a second take of the lock would wait on forever.
        let locked = match &handing {
            Some(handing) if handing.begun() => None,
            _ => {
                Some(crate::ingest::ingest_lock(&rooting.generations, (trace, &mut rooted)).await?)
            }
        };
        let generation = crate::ingest::write_generation(
            &*core.store,
            &core.dir,
            &rooting.generations,
            (live, &found),
            &hold,
            (trace, &mut rooted),
        )
        .await?;
        crate::ingest::supersede(&core.database, &rooting.generations).await?;
        drop(locked);
        spent.keep(found);
        Ok((done, snapshots, Some((Some(generation), rooted))))
    };
    let refreshing = refresh(core, trace, &tidied_after, refreshes, Vec::new());
    // the rooting is polled first, so its work is on the pool before the tidy's job is started:
    // a start finding no blocking thread idle makes one under the pool's lock, on this thread.
    let (rooted, tidied, refreshed) = tokio::join!(rooting, tidying, refreshing);
    refreshed?;
    warnings.extend(tidied.warning);
    let (done, snapshots, generation) = rooted?;
    let rooted_by = match generation {
        None => RootedBy::Nothing,
        Some((written, rooted)) => {
            chain = rooted;
            match written {
                Some(generation) => RootedBy::Generation(generation),
                // only a build that hands over hands its runs' keeps, and it writes none.
                None => RootedBy::Owner { keeps },
            }
        }
    };
    // the build returns once both the rooting and the tidy are done, so what follows it waits on
    // both.
    if let Some(span) = tidied.span {
        chain.wait_for(span);
    }
    Ok(Built {
        units: done,
        snapshots,
        asked,
        source_bytes,
        rooted_by,
        pending: handing
            .map(|handing| handing.recorded())
            .unwrap_or_default(),
        warnings,
        filled,
        seeds: Seeds {
            own: counts.own.into_inner(),
            own_copy: counts.own_copy.into_inner(),
            snapshot: counts.snapshot.into_inner(),
        },
        reused: counts.reused.into_inner(),
        unwatched,
        printed,
        chain,
        hold: Arc::into_inner(hold).expect("every task that held paths has finished"),
        spent: {
            spent.keep(graph);
            spent
        },
    })
}

/// hands the worktree's owner what the adder hadn't landed: each output, in its run directory,
/// which goes to the build's handing whole with every other run directory, and each input kept on
/// disk, read from its kept tree. the outputs the adder handed over unrecorded are recorded with
/// the pending rows, in one transaction, before any bytes move. [`crate::ingest::Handing::begin`]
/// comes first. what it reads and builds that grows with the paths goes to `spent`.
async fn hand_over<T, P>(
    shared: &Arc<Build<T, P>>,
    unlanded: Vec<(StorePath, Unlanded)>,
    records: Records,
    spent: &mut Spent,
) -> Result<(), EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let handing = shared
        .handing
        .as_ref()
        .expect("only a build that hands over leaves adds unlanded");
    // the owner adds each path once what it refers to is in; ordering them grows with the paths
    // and what they refer to.
    let unlanded = shikumi_parallel::run(move || refers_first(unlanded)).await;
    let outputs: Vec<StorePath> = unlanded
        .iter()
        .filter(|(_, claim)| claim.input.is_none())
        .map(|(path, _)| path.clone())
        .collect();
    if shared.staging.has_disk_dir() {
        handing.begin_on_disk(&shared.trace).await?;
    }
    let runs = handing.runs();
    let handed = shared.staging.handable(&outputs, &runs);
    let claims: HashMap<&StorePath, &Unlanded> =
        unlanded.iter().map(|(path, claim)| (path, claim)).collect();
    let pending = |path: StorePath, claim: &Unlanded, staged| shikumi_state::Pending {
        path,
        nar_hash: *claim.address.nar_hash(),
        nar_size: claim.nar_size,
        references: claim.address.references().iter().cloned().collect(),
        staged,
        held: claim.held,
    };
    let mut pending_rows = Vec::with_capacity(unlanded.len());
    for (path, at) in &handed {
        let claim = claims[path];
        pending_rows.push(pending(
            path.clone(),
            claim,
            shikumi_state::Staged::Output(at.clone()),
        ));
    }
    for (path, claim) in &unlanded {
        let Some(at) = claim.input else {
            continue;
        };
        // only an input with a tree is ever left for an output to add.
        if let Input::Added {
            tree: Some(tree), ..
        } = &shared.plan.inputs()[at]
        {
            let staged = shikumi_state::Staged::Source {
                tree: tree.path().to_owned(),
                lock: tree.lock().to_owned(),
            };
            pending_rows.push(pending(path.clone(), claim, staged));
        }
    }
    drop(claims);
    spent.keep((unlanded, outputs, handed));
    handing
        .record(&shared.core.database, pending_rows, move |write| {
            records.write(write)
        })
        .await?;
    let shared = shared.clone();
    shikumi_parallel::blocking(move || shared.staging.hand_over(&runs))
        .await
        .map_err(|(path, source)| EngineError::Io { path, source })
}

/// a build whose guards all held: every unit reuses what the walk found, which the worktree's
/// newest generation roots and the disk holds, so nothing runs and the store isn't asked. the
/// source-reads records it took are refreshed, as any reuse refreshes them, and what the walk
/// made goes to the caller as spent.
async fn reuse<T>(
    core: &Arc<Core<T>>,
    names: &[UnitName],
    graph: &Graph,
    (walked, generation): (Vec<Option<Walked>>, shikumi_outputs::Generation),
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
            refresh(core, trace, &taken, refreshed, Vec::new()).await?;
            Ok::<_, EngineError>((units, walked, taken))
        }
    };
    let tidying = tidy(core, trace, &chain, false);
    let (taken, tidied) = tokio::join!(taking, tidying);
    let (units, walked, chain) = taken?;
    let warnings: Vec<String> = tidied.warning.into_iter().collect();
    Ok(Built {
        units,
        snapshots: BTreeSet::new(),
        asked: Asked::Guards,
        source_bytes: 0,
        rooted_by: RootedBy::Generation(generation),
        pending: BTreeMap::new(),
        seeds: Seeds::default(),
        filled: false,
        reused: 0,
        warnings,
        unwatched: None,
        printed: Vec::new(),
        chain,
        hold: T::Hold::default(),
        spent: {
            let mut spent = Spent::default();
            spent.keep(walked);
            spent
        },
    })
}

/// `plan`'s units checked and laid out, with each one's name as its spans and outcome name it.
fn checked<P: Plan>(plan: &P) -> Result<(Graph, Arc<[UnitName]>), EngineError> {
    let units = plan.units();
    let graph = Graph::new(units, plan.pairs(), |unit| plan.cost(unit))?;
    let names = units
        .iter()
        .map(|unit| {
            UnitName::new(unit.name.as_str())
                .map_err(|error| EngineError::Plan(format!("a unit's name: {error}")))
        })
        .collect::<Result<_, _>>()?;
    Ok((graph, names))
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

/// keeps a pair's source-reads hit only where its partner has a hit too, in this group or one
/// the walk has already taken, and the files the metadata unit's output holds are the same in the
/// codegen unit's: then the two outputs came from one compile and name one crate hash. any other
/// source-reads hit of a pair is dropped, so the pair runs, as one, from this build's actions;
/// an index hit stays, since it's for this build's own action. it looks only at the pairs of the
/// group's own units.
async fn paired_hits<T, P>(core: &Core<T>, plan: &P, taken: &Taken, hits: &mut [Hit])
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
    // each pair once, with the outputs to compare, when either side's hit is through its reads.
    let mut checks = Vec::new();
    let mut dropped = Vec::new();
    for pair in pairs.into_iter().map(|at| &plan.pairs()[at]) {
        let (metadata, codegen) = (found(pair.metadata), found(pair.codegen));
        let by_reads = |found: Option<&Found>| matches!(found, Some(Found::SourceReads { .. }));
        if !(by_reads(metadata) || by_reads(codegen)) {
            continue;
        }
        match (metadata, codegen) {
            (Some(metadata), Some(codegen)) => checks.push((
                pair.clone(),
                PathBuf::from(core.dir.display(metadata.output())),
                PathBuf::from(core.dir.display(codegen.output())),
            )),
            _ => dropped.push(pair.clone()),
        }
    }
    // most groups have no pair to compare, and wake no pool thread for it.
    let disagree: Vec<Pair> = if checks.is_empty() {
        Vec::new()
    } else {
        shikumi_parallel::run(move || {
            checks
                .into_par_iter()
                .filter(|(pair, metadata, codegen)| {
                    !pair
                        .files
                        .iter()
                        .all(|file| same_file(&metadata.join(file), &codegen.join(file)))
                })
                .map(|(pair, _, _)| pair)
                .collect()
        })
        .await
    };
    for pair in dropped.into_iter().chain(disagree) {
        for unit in [pair.metadata, pair.codegen] {
            if let Some(&at) = here.get(&unit)
                && matches!(hits[at].found, Some(Found::SourceReads { .. }))
            {
                hits[at].found = None;
            }
        }
    }
}

/// writes the source-reads records due for a refresh and forgets the ones whose output the store
/// lost, as one write, released by `chain`; bookkeeping no unit reads.
async fn refresh<T: StoreTransport>(
    core: &Core<T>,
    trace: &Trace,
    chain: &Chain,
    refreshed: Vec<(Sha256, StorePath)>,
    gone: Vec<(Sha256, StorePath)>,
) -> Result<(), EngineError> {
    if refreshed.is_empty() && gone.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let mut written = chain.clone();
    trace
        .time_step(
            &mut written,
            Step::State,
            None,
            core.database.write_blocking(move |write| {
                write.refresh_source_reads(&refreshed, now)?;
                write.forget_source_reads(&gone)
            }),
        )
        .await?;
    Ok(())
}

/// whether the files at `a` and `b` hold the same bytes, read through a fixed buffer each; a file
/// that can't be read is no match.
fn same_file(a: &std::path::Path, b: &std::path::Path) -> bool {
    use std::io::Read;
    let (Ok(mut a), Ok(mut b)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    match (a.metadata(), b.metadata()) {
        (Ok(x), Ok(y)) if x.len() == y.len() => {}
        _ => return false,
    }
    let (mut left, mut right) = (vec![0; 64 << 10], vec![0; 64 << 10]);
    loop {
        let Ok(read) = a.read(&mut left) else {
            return false;
        };
        if read == 0 {
            return b.read(&mut right).is_ok_and(|more| more == 0);
        }
        if b.read_exact(&mut right[..read]).is_err() || left[..read] != right[..read] {
            return false;
        }
    }
}

/// tidies the worktree's sessions once a build is done with them, as warm-state bookkeeping
/// released by `chain`; `ran` says whether the build ran a unit. what goes wrong comes back as
/// a warning, beside the tidy's span.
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
        span: Some(span),
    }
}

/// what tidying a build's sessions said, and its span, for what waits on it.
#[derive(Debug, Default)]
struct Tidied {
    warning: Option<String>,
    span: Option<SpanId>,
}

/// each unit whose inputs the index knows, made into its action and derivation and looked up. a
/// unit starts as soon as the lookup that found its last input answers, with whatever else that
/// answer released: those are made side by side on the data-parallel pool and looked up together,
/// as a group, while other groups go on. `released` releases the first group, the units with no
/// inputs, and each group's lookup the groups it releases. the first lookup with a unit the index
/// doesn't know says so through `miss`, since the build will then ask the store. returns what
/// released the walk's last answer beside what it found.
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
    // a later group reads its units' inputs from what the walk took on the pool: a unit names
    // every library below it, so its inputs are copied there, not on the runtime's one thread
    // every other step needs.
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
    // the lookup waits for the group's last unit to be made.
    let last = made
        .iter()
        .map(|(.., made)| *made)
        .max_by_key(|&(_, end)| end)
        .map(|(span, _)| span)
        .expect("a group holds one unit at least");
    let wanted: Vec<_> = made
        .iter()
        .filter_map(|(_, _, recipe, _, _)| match recipe {
            Recipe::Run(ran) => Some((ran.drv.path().clone(), None)),
            Recipe::Write(_) => None,
        })
        .collect();
    let mut looked = Chain::after(last);
    // a group of nodes alone asks the index nothing.
    let mut actions = HashMap::new();
    if !wanted.is_empty() {
        (actions, _) = trace
            .time_step(&mut looked, Step::State, None, look_up(&core, wanted))
            .await?;
    }
    let missed = |recipe: &Recipe, actions: &HashMap<StorePath, StorePath>| match recipe {
        Recipe::Run(ran) => !actions.contains_key(ran.drv.path()),
        Recipe::Write(_) => false,
    };
    // only the units the index missed need their source-reads keys, made side by side and looked
    // up in one more read.
    let mut reads = HashMap::new();
    let mut made = made;
    if made
        .iter()
        .any(|(_, _, recipe, _, _)| missed(recipe, &actions))
    {
        let (plan, tracing, released, indexed) =
            (plan.clone(), trace.clone(), looked.clone(), actions.clone());
        let asked = tracing.now();
        let keyed_at;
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
            (_, reads) = trace
                .time_step(&mut looked, Step::State, None, look_up(&core, wanted))
                .await?;
        }
    }
    // finding each unit in the lookup's answer, and comparing a pair's outputs, which reads them
    // as an answer does, is a state step of the group's own, which the units it releases wait
    // for, and no other group does.
    let checking = trace.now();
    let mut hits: Vec<Hit> = made
        .into_iter()
        .map(|(unit, inputs, recipe, key, _)| {
            let found = match &recipe {
                Recipe::Run(ran) => {
                    find(&*plan, unit, &ran.drv, key.as_ref(), &mut actions, &reads)
                }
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
    paired_hits(&*core, &*plan, &taken, &mut hits).await;
    trace.step(&mut looked, Step::State, None, checking, trace.now());
    // a found unit's action and derivation go on the pool, where they were made, so the walk
    // keeps one group's at a time, not the build's. a node stays: reuse reads what it names.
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
type Derived = (Recipe, Option<Sha256>, (SpanId, u64));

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
    on_disk: Arc<HashMap<StorePath, PathBuf>>,
    placing: BTreeSet<StorePath>,
    unadded: HashMap<StorePath, usize>,
    /// each unit reused here.
    done: Vec<Option<Done>>,
    refreshed: Vec<(Sha256, StorePath)>,
    gone: Vec<(Sha256, StorePath)>,
    nodes: HashMap<StorePath, Arc<Reach>>,
    spent: Spent,
}

/// every unit the walk found whose output the hold says is valid, and whose inputs are reused
/// too, reused; the inputs kept on disk and the ones the store lacks; and the nodes the walk made,
/// each with what it reaches.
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
    let on_disk = Arc::new(crate::inputs::on_disk(plan.inputs(), core.owned.is_some()));
    for path in on_disk.keys() {
        core.closures.insert(path.clone(), &BTreeSet::new());
    }
    let placing = crate::inputs::placing(plan.inputs(), &valid, &on_disk);
    let unadded: HashMap<StorePath, usize> = plan
        .inputs()
        .iter()
        .enumerate()
        .filter_map(|(at, input)| match input {
            Input::Added { address, .. }
                if on_disk.contains_key(address.path()) && !valid.contains(address.path()) =>
            {
                Some((address.path().clone(), at))
            }
            _ => None,
        })
        .collect();
    let mut usable: Vec<bool> = found
        .iter()
        .map(|found| found.as_ref().is_some_and(|output| valid.contains(output)))
        .collect();
    // a pair's source-reads hit is reused only beside its partner's output, which the walk
    // checked it agrees with: without it, the partner runs from this build's action while the
    // hit stands for another one's.
    for (unit, partner) in partner.iter().enumerate() {
        if let Some(partner) = *partner
            && !usable[partner]
            && let Some(Found::SourceReads { .. }) =
                walked[unit].as_ref().and_then(|w| w.found.as_ref())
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
    // a paired unit not reused here never takes a source-reads hit later; one whose output the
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
    // the rest the build spent: freed where `run` ends, it would hold the adder, which shares the
    // runtime's thread, for as long.
    let mut spent = Spent::default();
    spent.keep(
        walked
            .iter_mut()
            .zip(&done)
            .filter(|(_, done)| done.is_some())
            .filter_map(|(walked, _)| walked.take())
            .collect::<Vec<_>>(),
    );
    Ok(Reusing {
        graph,
        valid,
        walked,
        on_disk,
        placing,
        unadded,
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
/// reads it; a step of `chain`'s sequence.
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

/// a unit the walk didn't look up, decided on a thread of the pool: its recipe, then for an action
/// the index's output for it, and once the index misses it, its source-reads key and that key's
/// runs, each a step of `chain`'s sequence. the lookups are reads of a few rows, made in place
/// rather than on the blocking pool, whose wake back would be one more hand-back. a paired unit
/// (`alone` false) reads only the action index, since the walk alone sees both units of a pair at
/// once.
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
        trace.step(chain, Step::State, Some(name), start, monotonic_ns());
        looked
    };
    let (mut actions, _) = looking(&[(ran.drv.path().clone(), None)], chain)?;
    // the key's made only once the index misses, as the walk makes it: it hashes every argument
    // and input of the action.
    let key = match actions.contains_key(ran.drv.path()) {
        true => None,
        false => keyed(plan, name, unit, inputs, &ran.action, trace, chain),
    };
    let looked = key.filter(|_| alone);
    let reads = match looked {
        Some(looked) => looking(&[(ran.drv.path().clone(), Some(looked))], chain)?.1,
        None => HashMap::new(),
    };
    let found = find(plan, unit, &ran.drv, looked.as_ref(), &mut actions, &reads);
    Ok((Recipe::Run(ran), key, found))
}

/// every unit not reused yet, each started as its own task once its inputs are done, with what
/// the walk made of it and `held`, what released the build's hold, whose answer each unit's
/// start rests on. the first failure returns at once, and dropping the set aborts every other
/// unit's task. `adds` goes to each task, and the adder ends once the last one is dropped, with
/// this call.
async fn run<T, P>(
    shared: &Arc<Build<T, P>>,
    graph: &Graph,
    mut done: Vec<Option<Done>>,
    mut walked: Vec<Option<Walked>>,
    mut ends: Vec<Option<End>>,
    adds: mpsc::Sender<Adding>,
    held: &Chain,
) -> Result<Vec<Done>, Halt>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = shared.plan.units();
    let mut stopping = shared.stopping.subscribe();
    let mut waiting: Vec<usize> = units
        .iter()
        .map(|unit| unit.inputs.iter().filter(|&&i| done[i].is_none()).count())
        .collect();
    let mut tasks = JoinSet::new();
    let start = |unit: usize,
                 done: &[Option<Done>],
                 walked: &mut [Option<Walked>],
                 ends: &mut [Option<End>],
                 tasks: &mut JoinSet<_>| {
        let mut rests = false;
        let mut chain = held.clone();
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
        let walked = walked[unit].take().and_then(|walked| walked.kept(&inputs));
        let trace = &shared.trace;
        let (shared, adds) = (shared.clone(), adds.clone());
        let end = ends[unit].take();
        let ready = Ready {
            inputs,
            rests,
            chain,
        };
        // the unit's task holds the build's quiet until it ends, which a step queued for the
        // quiet waits behind.
        tasks.spawn(trace.watched(async move {
            let started = monotonic_ns();
            let decided = Arc::clone(&shared)
                .decide(unit, ready, walked, end, &adds)
                .await;
            shared.unsettled.settle(unit);
            let name = &shared.names[unit];
            shared
                .trace
                .hold(name, Resource::Quiet, started, monotonic_ns());
            (unit, decided)
        }));
    };
    for unit in 0..units.len() {
        if done[unit].is_none() && waiting[unit] == 0 {
            start(unit, &done, &mut walked, &mut ends, &mut tasks);
        }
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
        let joined = tokio::select! {
            joined = tasks.join_next() => match joined {
                Some(joined) => joined,
                None => break,
            },
            _ = stopping.wait_for(|stop| *stop) => {
                drain(&mut tasks).await;
                return Err(Halt::Stopped);
            }
            () = &mut interrupted => {
                // the compilers stop at once; with the units gone, the adder saves what they
                // finished.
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
                drain(&mut tasks).await;
                return Err(Halt::Failed(error));
            }
        };
        shared
            .trace
            .unit(&shared.names[unit], finished.produced.outcome);
        done[unit] = Some(finished);
        for &dependent in &graph.dependents[unit] {
            waiting[dependent] -= 1;
            if waiting[dependent] == 0 && done[dependent].is_none() {
                start(dependent, &done, &mut walked, &mut ends, &mut tasks);
            }
        }
    }
    drop(adds);
    Ok(done
        .into_iter()
        .map(|done| done.expect("every unit of a checked plan runs"))
        .collect())
}

impl<T, P> Build<T, P>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    /// whether `error`, unit `name`'s in memory, failed for want of room there, as
    /// [`Staging::ran_out`] reads it: if so, every run that starts from now goes to disk, and the
    /// unit's trace line says it ran out.
    fn ran_out(&self, error: &EngineError, name: &UnitName) -> bool {
        let Some(why) = self.staging.ran_out(error) else {
            return false;
        };
        self.staging.fill();
        self.trace.ran_out(name, why);
        true
    }

    /// one unit: its action and derivation, then the output a lookup finds for it if the store
    /// still has it, and otherwise a run in the build's executor. `walked` is the walk's lookup
    /// of the unit from these same inputs, if it made one, and `rests` says whether an input rests
    /// on a source-reads hit. a paired unit's lookup here takes only the action index, since the
    /// walk alone sees both units of a pair at once. `chain` is what released the unit: its
    /// inputs' outputs and the build's hold.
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
                // making the action and its key is CPU work, which on the build's one runtime
                // thread would hold every other unit's step behind it. the unit's decision, its
                // lookups included, goes to the pool as one job, so it hands back to the runtime's
                // thread once: each job ends in a wake that thread has to be scheduled for.
                let (plan, names, dir, trace, owned, database) = (
                    self.plan.clone(),
                    self.names.clone(),
                    core.dir.clone(),
                    self.trace.clone(),
                    Arc::clone(&inputs),
                    core.database.clone(),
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
        // behind an `Arc`, so a job off the runtime's thread takes the action without copying it.
        let (action, drv) = match recipe {
            Recipe::Run(ran) => (Arc::new(ran.action), ran.drv),
            Recipe::Write(written) => {
                return self.written(unit, written, rests, adds, chain).await;
            }
        };
        if let Some(found) = found {
            let output = found.output().clone();
            // units that find hits at once grow the build's hold together, as one request.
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
                // a partner that has stopped waiting has nothing left to hear.
                match end {
                    Some(End::Metadata { wanted, .. }) => drop(wanted.send((false, chain.clone()))),
                    Some(End::Codegen { handoff, .. }) => drop(handoff.send(Handoff::Alone)),
                    None => {}
                }
                let by_reads = match found {
                    Found::SourceReads { key, output, due } => {
                        // the refresh is bookkeeping nothing reads, written once with the
                        // build's others when it ends.
                        if due {
                            self.refreshes
                                .lock()
                                .expect("no panic holds the build's refreshes")
                                .push((key, output));
                        }
                        true
                    }
                    Found::Action(_) | Found::Written(_) => false,
                };
                return Ok(Done {
                    produced: Produced {
                        output,
                        outcome: Outcome::Reused,
                        sent: 0,
                    },
                    rests: rests || by_reads,
                    chain,
                });
            }
            // the entry names an output the store has lost, so it says nothing about what the
            // unit gives now; forgotten, it leaves room for whatever this run records, which an
            // output recorded as built would otherwise keep from it.
            let derivation = drv.path().clone();
            self.trace
                .time_step(
                    &mut chain,
                    Step::State,
                    Some(name),
                    core.database.write_blocking(move |write| match found {
                        Found::Action(output) => write.forget_actions(&[(derivation, output)]),
                        Found::SourceReads { key, output, .. } => {
                            write.forget_source_reads(&[(key, output)])
                        }
                        Found::Written(_) => Ok(()),
                    }),
                )
                .await?;
        }
        let mut releasing = None;
        match end {
            Some(End::Metadata { wanted, handoff }) => {
                // a codegen unit that has stopped waiting runs alone, and says so below.
                let _ = wanted.send((true, chain.clone()));
                match handoff.await {
                    Ok(Handoff::Released {
                        number,
                        dir,
                        said,
                        admitted,
                    }) => {
                        chain = Chain::after(said);
                        // the admission its codegen unit took for it, in the same grant as its own,
                        // held until its output is named and addressed.
                        let admitted = admitted.held(self.holder(unit));
                        let made = Made {
                            unit,
                            action: &action,
                            drv: &drv,
                            key,
                        };
                        let adopted = self
                            .adopt(made, (number, dir), admitted, adds, &mut chain)
                            .await;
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
                    Ok(Handoff::Alone) => {}
                    Ok(Handoff::Failed(why)) => {
                        let failed = EngineError::Unreleased {
                            unit: name.to_string(),
                            why,
                        };
                        // a process that failed in memory for want of room there released
                        // nothing; the metadata unit runs alone, on disk, as its codegen unit
                        // runs again there.
                        if !self.ran_out(&failed, name) {
                            return Err(failed);
                        }
                    }
                    Err(_) => {
                        return Err(EngineError::Unit {
                            unit: name.to_string(),
                            detail: "its codegen unit's process ended without releasing it"
                                .to_owned(),
                        });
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
                if let Ok((true, said)) = wanted.await {
                    chain.join(&said);
                    releasing = Some((line, files, handoff));
                }
            }
            None => {}
        }
        // the unit's work around its process takes room in the engine's bound for it, and the
        // process a build slot of its own, each in the same order; a fused pair's one process is
        // the codegen unit's, whose task owns it. before either, the unit is admitted, a fused
        // pair once for each of its units, the metadata unit's handed over with its files.
        let (mut admitted, pair, mut place) =
            self.admit(unit, releasing.is_some(), &mut chain).await;
        let release = releasing
            .zip(pair)
            .map(|((line, files, to), admitted)| Release {
                line,
                files,
                to,
                admitted,
            });
        let made = Made {
            unit,
            action: &action,
            drv: &drv,
            key,
        };
        let to = Queuing::placed(adds, &mut place, unit);
        let ran = self
            .execute(
                made,
                &inputs,
                rests,
                (to, &mut admitted),
                release,
                &mut chain,
            )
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

    /// a node, written. in the owned sandbox it's staged, as a run's output is, for its dependents
    /// to bind while the adder adds it if the store lacks it, with no record, since no action
    /// made it: asking the store first would hold its dependents for an answer writing doesn't
    /// need. a derivation's build reads its inputs from the store, so there it's held first, as
    /// the adder holds a batch, so no collection takes it between its add and its readers: held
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
                // a node's output waits for room as a run's does, so it's admitted and placed as
                // one is, and its admission goes back once it's written, as a run's does once its
                // process exits.
                let (admitted, _, mut place) = self.admit(unit, false, &mut chain).await;
                let start = self.trace.now();
                let staged = core.write_node(owned, &self.staging, &written).await;
                let end = self.trace.now();
                self.trace
                    .step(&mut chain, Step::OutputAdd, Some(name), start, end);
                drop(admitted);
                let to = Queuing::placed(adds, &mut place, unit);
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

    /// waits, if the action reads an input the build is still adding or building, until the
    /// store has it, and adds what released that to `chain`.
    async fn placed(&self, action: &Action, chain: &mut Chain) -> Result<(), EngineError> {
        if !action
            .inputs()
            .iter()
            .any(|input| self.placing.contains(input))
        {
            return Ok(());
        }
        let mut placed = self.placed.clone();
        let placed = placed
            .wait_for(Option::is_some)
            .await
            .map_err(|_| EngineError::Plan("the build's inputs were never placed".to_owned()))?;
        chain.join(&placed.as_ref().expect("waited for until placed").chain);
        Ok(())
    }

    /// runs the unit in the build's executor; with `release`, as a fused pair's codegen unit.
    /// with a source-reads key, what the run read is recorded beside its output. a derivation
    /// whose inputs `rests` on a source-reads hit gives an asserted output. its steps are
    /// `chain`'s sequence. its output goes through `to`, and its admission goes back as its
    /// process, or its derivation's build, ends.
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
                let fused = release.is_some();
                let mut release = release;
                let (staged, seeded) = loop {
                    let placement = self.staging.placement();
                    let build_slot = crate::queue::Claim {
                        queue: &core.slots,
                        priority: build_slot.priority,
                    };
                    let claimed = (
                        release.take(),
                        build_slot,
                        to.place.as_deref_mut(),
                        &mut *admitted,
                    );
                    let attempt = self
                        .owned_run(owned, made, inputs, claimed, placement, chain)
                        .await;
                    match attempt {
                        // a run in memory that failed for want of room there runs again on disk,
                        // once: every run that starts after it goes to disk too, so the run again
                        // is on disk.
                        Err(error)
                            if placement == crate::owned::Placement::Work
                                && self.ran_out(&error, name) => {}
                        attempt => break attempt?,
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
                        run: Run::OwnedSandbox { fused, seeded },
                        provenance: Provenance::Asserted,
                    },
                    sent: 0,
                })
            }
            None => {
                if core.owned.is_some() {
                    self.warnings
                        .lock()
                        .expect("no panic holds the build's warnings")
                        .push(format!(
                            "{name}: built as its own derivation, which is slower, since its \
                             action writes a file as its output and the owned sandbox runs only \
                             one that writes a directory"
                        ));
                    // a daemon's build reads its inputs from the store, so the outputs this
                    // build staged for it are added for it now.
                    let _ = self
                        .needs
                        .send(Ask {
                            want: inputs.to_vec(),
                            chain: chain.clone(),
                            sent: self.trace.now(),
                        })
                        .await;
                    self.staging.stored(inputs).await;
                }
                self.placed(action, chain).await?;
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
                        },
                        &self.hold,
                        &self.trace,
                        chain,
                        |_, _| Ok(()),
                    )
                    .await?;
                admitted.give_back();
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
                    self.trace
                        .time_step(
                            &mut written,
                            Step::State,
                            Some(name),
                            core.database.write_blocking(move |write| {
                                write.record_source_reads(&[(key, record)], now_ms())
                            }),
                        )
                        .await?;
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

    /// the nodes the build has that `action` reads directly, which [`reached`] walks from.
    fn direct_nodes(&self, action: &Action) -> Vec<Arc<Reach>> {
        let nodes = self.nodes.lock().expect("no panic holds the build's nodes");
        action
            .inputs()
            .iter()
            .filter_map(|input| nodes.get(input).cloned())
            .collect()
    }

    /// one run of an owned unit, seeded for and placed where `placement` says, with a fused
    /// pair's `release`, its claim on a build slot, its place for unit work and its admission:
    /// what it staged and whether it was seeded. a run that fails gives back the session it took,
    /// which is still the worktree's latest.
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
        placement: crate::owned::Placement,
        chain: &mut Chain,
    ) -> Result<(crate::owned::Staged, bool), EngineError> {
        let Made {
            unit, action, drv, ..
        } = made;
        // a run again after one that failed past its process starts again, so it's admitted
        // again, and sets up again holding its place. its admission went back as that process
        // exited, so the place it holds goes back while it asks: a unit admitted first always
        // asks for its place after its admission, and one asking the other way round could hold
        // the places every admitted unit waits for.
        if !admitted.is_held() {
            if let Some(place) = place.as_deref_mut() {
                place.give_back();
            }
            admitted.take_again(chain).await;
        }
        if let Some(place) = place.as_deref_mut() {
            place.take_again(crate::queue::Stage::Starting, chain).await;
        }
        // the unit's incremental state is its work from here: what the backend says it is comes
        // first, so the step that seeds it starts now rather than once that's known.
        let seeding = self.trace.now();
        let core = &self.core;
        let name = &self.names[unit];
        let out = self.out(drv);
        // the program's environment, what it sees at named paths through every node it reaches,
        // and its warm state each grow with its action and its inputs, so they're worked out off
        // the runtime's thread. the backend may read the inputs to say what its warm state is, and
        // the run binds them, each staged one from its run directory. where they are and their
        // nodes are a lookup each, taken here, since the job takes only what it reads, never the
        // build: a build that stops aborts the unit's task but not a job already running, and the
        // build's end takes the build apart once its tasks have ended.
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
        let mut running = self.running_in(unit, action, drv, (out, env));
        running.named = match named {
            Ok(named) => named,
            Err(error) => return Err(error),
        };
        // seeding reads no input the build adds, so it runs while they're added.
        let warm = match wanted {
            Some(warm) => {
                let context = self.warm_context(owned, name);
                core.seed(
                    &context,
                    warm,
                    (!self.metadata[unit], placement),
                    chain,
                    seeding,
                )
                .await
            }
            None => None,
        };
        running.warm = warm.as_ref();
        let seeded = warm
            .as_ref()
            .is_some_and(|warm| warm.seed != crate::warm::Seed::Empty);
        let ran = match self.placed(action, chain).await {
            Ok(()) => {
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
                    },
                    running,
                    release,
                    &self.trace,
                    chain,
                )
                .await
            }
            Err(error) => Err(error),
        };
        let ran = ran.map(|(staged, printed)| {
            let printed = String::from_utf8_lossy(&printed);
            if !printed.trim().is_empty() {
                self.printed
                    .lock()
                    .expect("no panic holds what the build's programs printed")
                    .push((unit, printed.into_owned()));
            }
            staged
        });
        let staged = match (ran, warm) {
            (Ok(staged), Some(warm)) => {
                self.warm_later(unit, warm, action.name().clone(), chain.clone());
                staged
            }
            (Ok(staged), None) => staged,
            (Err(error), warm) => {
                // a compile that failed finished no session, so the one it took is
                // still the worktree's latest.
                if let Some(warm) = warm {
                    core.give_back(&self.warm_context(owned, name), warm).await;
                }
                return Err(error);
            }
        };
        Ok((staged, seeded))
    }

    /// what the owned sandbox's warm state works with for `unit` in this build.
    fn warm_context<'a>(
        &'a self,
        owned: &'a crate::owned::Owned,
        unit: &'a UnitName,
    ) -> crate::warm::Context<'a, P, T::Hold> {
        crate::warm::Context {
            store: &owned.warm,
            plan: &*self.plan,
            hold: &*self.hold,
            unit,
            trace: &self.trace,
            warnings: &self.warnings,
            leftovers: &self.leftovers,
            counts: &self.counts,
            handing: self.handing.as_ref(),
            pending: self.pending.as_ref(),
            database: &self.core.database,
        }
    }

    /// sets what a finished run left warm aside, released by `chain`, the run's, for the build to
    /// keep and publish once every unit is done: it queues for the build's quiet from now.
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

    /// keeps and publishes what a finished run left warm, in a task of the build's warming,
    /// which the build joins before it returns.
    fn finish_warm(
        self: &Arc<Self>,
        unit: usize,
        warm: crate::warm::WarmDir,
        name: StoreName,
        chain: Chain,
    ) {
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
                let published = build.core.finish(&context, warm, &name, &mut chain).await;
                (published, chain)
            }));
    }

    /// a fused pair's metadata unit, taking what its codegen unit's process released, as its
    /// run directory `number` at `dir`. it runs nothing of its own, so it gives `admitted` back
    /// once its output is named and addressed, before that output queues.
    async fn adopt(
        &self,
        made: Made<'_>,
        (number, dir): (u64, PathBuf),
        admitted: crate::queue::Held<'_, crate::queue::Permit>,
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
        drop(admitted);
        let output = self
            .queue(
                staged,
                Some((action, drv)),
                reads,
                Queuing::unplaced(adds, unit),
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
    /// disk, if it's there: reading it is a state step of `chain`'s sequence, since the record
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

    /// admits `unit`, and when it's a fused pair's codegen unit its metadata unit in the same
    /// grant, then takes its place for unit work, granted only while the build's outputs waiting
    /// for room are under the room's size. a pair admitted one unit at a time could hold one
    /// admission while it waits for the other, and pairs doing that could hold them all.
    async fn admit(
        &self,
        unit: usize,
        pair: bool,
        chain: &mut Chain,
    ) -> (
        crate::queue::Admission<'_>,
        Option<crate::queue::Share>,
        Place<'_>,
    ) {
        let (priority, holder) = (self.priority(unit), self.holder(unit));
        let outputs = if pair { NonZeroUsize::new(2) } else { None };
        let claim = crate::queue::Claim {
            queue: &self.core.admission,
            priority,
        };
        let mut admitted = crate::queue::Admission::take(
            claim,
            outputs.unwrap_or(NonZeroUsize::MIN),
            chain,
            holder,
        )
        .await;
        let pair = outputs.map(|_| admitted.share());
        let claim = self.parked.claim(priority, Resource::OutputRoom);
        let place = crate::queue::Place::take(claim, chain, holder).await;
        (admitted, pair, place)
    }

    /// sends an owned output to the adder once the build's room has space for it, and returns
    /// its address, through `to`. the room it queued for joins `chain`, which the adder takes
    /// too. an output that has to wait for room waits parked, as [`park`] does.
    async fn queue(
        &self,
        staged: Staged,
        record: Option<(&Action, &StoreDerivation)>,
        reads: Option<(Sha256, String)>,
        to: Queuing<'_, '_>,
        chain: &mut Chain,
    ) -> StorePath {
        let Queuing { adds, place, unit } = to;
        // the unit compiles nothing from here, whether or not its output waits for room.
        self.unsettled.settle(unit);
        let unit = &self.names[unit];
        let output = staged.address.path().clone();
        // an output larger than the whole room takes all of it, so it still goes alone.
        let bytes = u32::try_from(staged.nar_size).unwrap_or(u32::MAX);
        let wanted = bytes.clamp(1, self.core.queued);
        let room = match self.room.clone().try_acquire_many_owned(wanted) {
            Ok(room) => room,
            Err(_) => {
                // the room is full of outputs held for after the compilers: the adder makes room.
                let _parked = park(&self.parked, place, staged.nar_size);
                let released = chain.released();
                let asked = self.trace.now();
                let _ = self
                    .room_asks
                    .send(Ask {
                        want: u64::from(wanted),
                        chain: chain.clone(),
                        sent: asked,
                    })
                    .await;
                let room = self
                    .room
                    .clone()
                    .acquire_many_owned(wanted)
                    .await
                    .expect("the build's room is never closed");
                let granted = self.trace.now();
                // the wait is the unit's own span, beside the chain rather than on it: what reads
                // the output waits for the adder's batch, which the wait releases.
                self.trace
                    .record(Step::OutputWait, Some(unit), released, asked, granted);
                chain.queued(Resource::OutputRoom, asked, granted);
                room
            }
        };
        // the adder is gone only once the build failed, and that failure is the build's.
        let _ = adds
            .send(Adding {
                record: record.map(|(action, drv)| (drv.path().clone(), action.family().clone())),
                staged,
                reads,
                room: Some(room),
                chain: chain.clone(),
                sent: self.trace.now(),
            })
            .await;
        output
    }
}

/// where a unit's owned output goes: the adder's queue, and the unit's place for unit work, if it
/// has one, which it gives back if the output has to wait for the build's room. a fused pair's
/// metadata unit holds none: its codegen unit's place covers the pair's one process. `unit` is
/// the output's unit, whose span a wait for room is.
struct Queuing<'a, 't> {
    adds: &'a mpsc::Sender<Adding>,
    place: Option<&'a mut Place<'t>>,
    unit: usize,
}

impl<'a, 't> Queuing<'a, 't> {
    fn placed(adds: &'a mpsc::Sender<Adding>, place: &'a mut Place<'t>, unit: usize) -> Self {
        Self {
            adds,
            place: Some(place),
            unit,
        }
    }

    fn unplaced(adds: &'a mpsc::Sender<Adding>, unit: usize) -> Self {
        Self {
            adds,
            place: None,
            unit,
        }
    }
}

/// counts `bytes` among the outputs waiting for the build's room, under `gate`, then gives
/// `place` back to the gate's queue, in that order: giving it back grants it at once, and the
/// unit it goes to has to see these bytes.
fn park<'p>(gate: &'p crate::queue::Gate, place: Option<&mut Place<'_>>, bytes: u64) -> Parked<'p> {
    gate.raise(bytes);
    let parked = Parked { gate, bytes };
    if let Some(place) = place {
        place.give_back();
    }
    parked
}

/// an output's bytes counted among those waiting for the build's room, until it's dropped: once
/// it has room, or its unit's task is gone. dropping it grants the places the bytes held back.
struct Parked<'p> {
    gate: &'p crate::queue::Gate,
    bytes: u64,
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.gate.lower(self.bytes);
    }
}

/// records and adds owned outputs as they come, a batch of everything waiting at a time: one
/// transaction recording their provenance and action entries, then one hold over their addresses
/// and one add of those that weren't valid. a batch's hold and add run beside the next batch's
/// record, as many at once as the store's connections take, so an output never waits for an
/// earlier one's bytes; each is still recorded before it's held or added. an output in the store
/// stops being staged, and its directory goes once no unit holding a slot leases it. returns the
/// NAR bytes sent for each output's address, what released the last add, and the NAR bytes the
/// plan's inputs kept on disk sent, which an output referring to one added.
async fn add<T, P>(
    shared: &Arc<Build<T, P>>,
    pending: mpsc::Receiver<Adding>,
    asks: Asks,
) -> Result<Added, Halt>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let mut adding: JoinSet<BatchAdded> = JoinSet::new();
    let added = adder(shared, pending, asks, &mut adding).await;
    if added.is_err() {
        drain(&mut adding).await;
    }
    added
}

/// what reaches the adder beside the outputs: the outputs a unit built as a derivation needs in the
/// store, and the bytes a unit's output asks the room for.
type Asks = (
    mpsc::Receiver<Ask<Vec<StorePath>>>,
    mpsc::Receiver<Ask<u64>>,
);

/// a unit's ask of the adder: what it wants, its chain, and when it sent it, which is when a batch
/// the ask forms was ready. the adder takes an ask only between its writes, so one sent while a
/// write was in flight waited for that write, and the batch names that wait from here.
struct Ask<T> {
    want: T,
    chain: Chain,
    sent: Moment,
}

/// [`add`]'s work, its batches' holds and adds started in `adding`, which [`add`] ends on a
/// failure or a stop.
async fn adder<T, P>(
    shared: &Arc<Build<T, P>>,
    mut pending: mpsc::Receiver<Adding>,
    (mut needed, mut asked_room): Asks,
    adding: &mut JoinSet<BatchAdded>,
) -> Result<Added, Halt>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let (core, trace) = (&shared.core, &shared.trace);
    let mut stopping = shared.stopping.subscribe();
    // set once the build hands its adds in flight over: each task ends at its next point that
    // leaves every connection readable, a hold it's in finishing first, since the hold's
    // connection keeps the build's temporary roots and one cut short can't be used again.
    let (stop_adds, handed) = watch::channel(false);
    let mut sent = HashMap::new();
    let mut batch = Vec::new();
    let mut added = Chain::of(Vec::new());
    // what released every batch the adder took, which a step it takes once they're all in waits
    // for.
    let mut taken = Chain::of(Vec::new());
    // the adder's last write: its span, and when it took and let go of the database's writer,
    // which a batch ready while it ran queued behind.
    let mut written: Option<(SpanId, u64, Moment)> = None;
    // each path a batch still in flight adds, with what its add released once it's done, until
    // the batch is joined: an output that refers to one of them waits for that batch, since a
    // daemon refuses a path whose references it doesn't hold, and batches add side by side.
    let mut flying: HashMap<StorePath, Landing> = HashMap::new();
    let mut batches = 0..;
    // the inputs kept on disk the adder has started adding, and the NAR bytes they sent.
    let mut inputs_added: HashSet<StorePath> = HashSet::new();
    let mut inputs_sent = 0;
    // what a pending record of each path the adder has started adding would hold, for a build
    // that hands over what hasn't landed when its units are done.
    let mut claims: HashMap<StorePath, Unlanded> = HashMap::new();
    // what was held until the units were done, for a build that hands it over unrecorded and
    // unheld, and its records.
    let mut quiet_unlanded: Vec<(StorePath, Unlanded)> = Vec::new();
    let mut unheld_records = Records::default();
    // what's arrived and waits for the units to be done: nothing is recorded or added beside a
    // running compiler, but what a derivation's build asks for and what makes room.
    let mut held = Held::new(core.queued);
    let mut done = false;
    // the room units have asked for and the adder hasn't made yet: an ask can come before the
    // outputs whose adds make it, so it's owed until they're held.
    let mut owed: u64 = 0;
    loop {
        let formed = tokio::select! {
            received = pending.recv_many(&mut batch, usize::MAX) => {
                if received == 0 {
                    trace.wake(WakeSource::AdderDone);
                    done = true;
                    let at = trace.now();
                    batch = held.take_all();
                    if batch.is_empty() {
                        break;
                    }
                    Formed::Quiet { at }
                } else {
                    trace.wake(WakeSource::AdderArrival);
                    let mut arrivals = Chain::of(Vec::new());
                    arrivals.join_all(batch.iter().map(|adding| &adding.chain));
                    let first = batch
                        .iter()
                        .map(|adding| adding.sent)
                        .min_by_key(|sent| sent.ns())
                        .expect("a receive takes one output at least");
                    held.append(&mut batch);
                    if settled(shared) {
                        held.free_room();
                        owed = 0;
                        continue;
                    }
                    // what's held past the room's high mark is made room for now, before a unit has to
                    // wait for it: the adds are the ones the room would ask for, made earlier.
                    batch = held.make_room(&mut owed);
                    if batch.is_empty() {
                        continue;
                    }
                    Formed::Asked {
                        ready: first,
                        by: arrivals,
                        asker: Asker::Arrivals,
                    }
                }
            }
            Some(ask) = needed.recv() => {
                trace.wake(WakeSource::AdderNeed);
                batch = held.needed_now(&ask.want);
                if batch.is_empty() {
                    continue;
                }
                Formed::Asked {
                    ready: ask.sent,
                    by: ask.chain,
                    asker: Asker::Need,
                }
            }
            Some(ask) = asked_room.recv() => {
                trace.wake(WakeSource::AdderRoom);
                if settled(shared) {
                    held.free_room();
                    owed = 0;
                    continue;
                }
                owed = owed.saturating_add(ask.want);
                batch = held.make_room(&mut owed);
                if batch.is_empty() {
                    continue;
                }
                Formed::Asked {
                    ready: ask.sent,
                    by: ask.chain,
                    asker: Asker::Room,
                }
            }
            Some(joined) = adding.join_next(), if !adding.is_empty() => {
                trace.wake(WakeSource::AdderJoined);
                let (chain, bytes, landed, input_bytes) = joined_add(joined)?;
                added.join(&chain);
                sent.extend(bytes);
                inputs_sent += input_bytes;
                for path in &landed {
                    flying.remove(path);
                }
                continue;
            }
            _ = stopping.wait_for(|stop| *stop) => {
                trace.wake(WakeSource::AdderStop);
                return Err(Halt::Stopped);
            }
        };
        let making_room = formed.makes_room();
        // the batch waited for the outputs it carries, for what formed it, and for the database's
        // writer, which the last batch's record held when the batch was ready.
        let mut chain = Chain::of(Vec::new());
        chain.join_all(batch.iter().map(|adding| &adding.chain));
        if let Formed::Asked { by, .. } = &formed {
            chain.join(by);
        }
        // what took the batch's outputs waited for what released it, but not for the build's
        // quiet, which is the batch's own wait.
        taken.join(&chain);
        let ready = match &formed {
            Formed::Asked { ready, .. } => *ready,
            Formed::Quiet { at } => {
                let last = batch
                    .iter()
                    .map(|adding| adding.sent)
                    .max_by_key(|sent| sent.ns())
                    .expect("a batch carries one output at least");
                chain.queued(Resource::Quiet, last, *at);
                *at
            }
        };
        // a build that hands over neither records, holds nor adds what it held until its units
        // were done: their records go in with their pending rows, in the handover's one
        // transaction, and the worktree's owner adds them once the build has returned.
        if matches!(formed, Formed::Quiet { .. }) && hands_at_quiet(shared, &batch, &sent) {
            taken.join(&chain);
            unheld_records = Records::of(&mut batch);
            for adding in batch.drain(..) {
                for reference in adding.staged.address.references() {
                    let Some(&at) = shared.unadded.get(reference) else {
                        continue;
                    };
                    if !inputs_added.insert(reference.clone()) {
                        continue;
                    }
                    let Input::Added {
                        address, nar_size, ..
                    } = &shared.plan.inputs()[at]
                    else {
                        unreachable!("only added inputs are kept on disk")
                    };
                    // the plan found the store without it as the build started.
                    let claim = Unlanded {
                        address: address.clone(),
                        nar_size: *nar_size,
                        input: Some(at),
                        held: true,
                    };
                    quiet_unlanded.push((reference.clone(), claim));
                }
                let path = adding.staged.address.path().clone();
                if sent.contains_key(&path) {
                    continue;
                }
                let claim = Unlanded {
                    address: adding.staged.address,
                    nar_size: adding.staged.nar_size,
                    input: None,
                    held: false,
                };
                quiet_unlanded.push((path, claim));
            }
            break;
        }
        if let Some((span, held_ns, let_go)) = written
            && let_go.ns() > ready.ns()
        {
            chain.queued_behind(
                Resource::WriteLock,
                (ready, let_go),
                (span, held_ns, let_go.ns()),
            );
        }
        // recorded before the daemon holds any of them, as every producer records its outputs.
        // the batch is sorted into its adds meanwhile, on the pool, since that walks every
        // reference of every output; nothing is held or added before both are done.
        let records = Records::of(&mut batch);
        let held = trace.now();
        let sorting = {
            let book = Book {
                sent,
                flying,
                inputs_added,
                claims,
                batches,
            };
            let (shared, batch) = (Arc::clone(shared), std::mem::take(&mut batch));
            shikumi_parallel::run(move || book.sort(batch, &shared.unadded, shared.plan.inputs()))
        };
        let recording = async {
            let recorded = core
                .database
                .write_blocking(move |write| records.write(write))
                .await;
            (recorded, trace.now())
        };
        let ((recorded, let_go), (book, sorted)) = tokio::join!(recording, sorting);
        Book {
            sent,
            flying,
            inputs_added,
            claims,
            batches,
        } = book;
        let span = trace.step(&mut chain, Step::State, None, held, let_go);
        recorded?;
        written = Some((span, held.ns(), let_go));
        for (path, source, landed) in sorted.inputs {
            let watching = &shared.trace;
            let (shared, mut chain) = (shared.clone(), chain.clone());
            let mut handed = handed.clone();
            adding.spawn(watching.watched(async move {
                let (core, trace) = (&shared.core, &shared.trace);
                let size = source.nar_size;
                let sending = trace.time_step(
                    &mut chain,
                    Step::SourceAdd,
                    None,
                    core.store.add_sources(vec![source]),
                );
                tokio::select! {
                    sent = sending => sent?,
                    _ = handed.wait_for(|handed| *handed) => {
                        return Ok((chain, Vec::new(), Vec::new(), 0));
                    }
                }
                crate::added(trace, &core.dir, std::slice::from_ref(&path));
                landed.send_replace(Some(chain.clone()));
                Ok((chain, Vec::new(), vec![path], size))
            }));
        }
        for part in sorted.parts {
            let Part {
                before,
                paths,
                claimed,
                claimed_paths,
                rooms,
                landed,
            } = part;
            let mut chain = chain.clone();
            let watching = &shared.trace;
            let shared = shared.clone();
            let mut handed = handed.clone();
            adding.spawn(watching.watched(async move {
                let (core, trace) = (&shared.core, &shared.trace);
                // held first, before waiting on any earlier batch, so whatever stops the batch
                // after this knows which of its paths the store had before it added anything:
                // those aren't the build's, and no trace names them.
                let valid = trace
                    .time_step(
                        &mut chain,
                        Step::Hold,
                        None,
                        core.store.hold(&shared.hold, &paths),
                    )
                    .await?;
                let present = || -> Vec<StorePath> {
                    claimed_paths
                        .iter()
                        .filter(|path| valid.contains(*path))
                        .cloned()
                        .collect()
                };
                let mut released = Vec::with_capacity(before.len());
                for mut earlier in before {
                    // a batch that failed fails the build, which then stops this one.
                    if let Ok(landed) = earlier.wait_for(Option::is_some).await {
                        released.push(landed.clone().expect("waited for until added"));
                    }
                }
                chain.join_all(&released);
                if *handed.borrow() {
                    let present = present();
                    shared.staging.added(&present);
                    return Ok((chain, Vec::new(), present, 0));
                }
                let mut bytes = Vec::new();
                let mut sources = Vec::new();
                for (address, nar_size, written) in claimed {
                    if valid.contains(address.path()) {
                        continue;
                    }
                    bytes.push((address.path().clone(), nar_size));
                    // streamed from the run directory, which the staging keeps until the store has
                    // it; the daemon holds the bytes to the address they were hashed under.
                    sources.push(SourceNar {
                        nar_size,
                        nar: shikumi_transport::produced(move |mut out| {
                            shikumi_derivation::dump_into(&written, &mut out)
                        }),
                        address,
                    });
                }
                if !sources.is_empty() {
                    let sending: Vec<StorePath> =
                        bytes.iter().map(|(path, _)| path.clone()).collect();
                    let adding = trace.time_step(
                        &mut chain,
                        Step::OutputAdd,
                        None,
                        core.store.add_sources(sources),
                    );
                    let stopped = tokio::select! {
                        added = adding => added.map(|()| false)?,
                        _ = handed.wait_for(|handed| *handed) => true,
                    };
                    if stopped {
                        let present = present();
                        shared.staging.added(&present);
                        return Ok((chain, Vec::new(), present, 0));
                    }
                    crate::added(trace, &core.dir, &sending);
                }
                // an output's share of the room is for its bytes on disk: a batch that made room
                // removes its outputs' directories, once no running unit binds them, and gives
                // the room back; any other's stay until the build returns, and so does its room.
                shared.staging.added(&paths);
                if making_room
                    && let Some((start, end)) =
                        crate::owned::evicted(trace, shared.staging.evict(&paths)).await
                {
                    trace.step(&mut chain, Step::Eviction, None, start, end);
                }
                drop(rooms);
                landed.send_replace(Some(chain.clone()));
                Ok((chain, bytes, claimed_paths, 0))
            }));
        }
        if done {
            break;
        }
    }
    // the units are done, and what they made is in batches on its way. a build's end never waits
    // on the store for adds in flight, whatever their size: the daemon runs at whatever priority
    // its host gives it. a build that can hand over stops them and returns what they carried for
    // the worktree's owner to add; one that can't, or whose handover has no room for them, adds
    // what's left itself, in one add, rather than batch after batch waiting on the ones before.
    if flying.is_empty() && quiet_unlanded.is_empty() {
        while let Some(joined) = adding.join_next().await {
            let (chain, bytes, _, input_bytes) = joined_add(joined)?;
            added.join(&chain);
            sent.extend(bytes);
            inputs_sent += input_bytes;
        }
        return Ok(Added {
            sent,
            chain: added,
            inputs_sent,
            unlanded: Vec::new(),
            records: Records::default(),
        });
    }
    let waiting: u64 = flying
        .keys()
        .filter_map(|path| claims.get(path))
        .map(|claim| claim.nar_size)
        .sum();
    // a build asked to stop returns without a generation, so it leaves nothing for an owner: it
    // adds what its units finished itself, with nothing compiling.
    let asked_to_stop = shared
        .interrupt
        .as_ref()
        .is_some_and(|interrupt| *interrupt.borrow());
    let hands = !asked_to_stop
        && shared
            .handing
            .as_ref()
            .is_some_and(|handing| handing.reserve(waiting));
    stop_adds.send_replace(true);
    // a batch that landed before it saw the stop says so; one that failed fails the build.
    while let Some(joined) = adding.join_next().await {
        let (chain, bytes, landed, input_bytes) = joined_add(joined)?;
        added.join(&chain);
        sent.extend(bytes);
        inputs_sent += input_bytes;
        for path in &landed {
            flying.remove(path);
        }
    }
    let mut unlanded: Vec<(StorePath, Unlanded)> = flying
        .into_keys()
        .filter_map(|path| claims.remove(&path).map(|claim| (path, claim)))
        .collect();
    unlanded.append(&mut quiet_unlanded);
    added.join(&taken);
    // a stopped add the store took anyway, before its batch said so, stays among what's left:
    // handed over, the owner finds it in the store and names it added; sent again, a daemon reads
    // its NAR through and keeps the path it has, and this build names it. the hand-over orders
    // what it's handed itself, inside its own step.
    if hands || unlanded.is_empty() {
        return Ok(Added {
            sent,
            chain: added,
            inputs_sent,
            unlanded,
            records: unheld_records,
        });
    }
    // a store takes a path only once what it refers to is there, and one add carries what's left.
    let unlanded = refers_first(unlanded);
    // what was held until the units were done and then found no room in the handover after all is
    // recorded here, before its add, as every output is.
    if !unheld_records.is_empty() {
        trace
            .time_step(
                &mut added,
                Step::State,
                None,
                core.database
                    .write_blocking(move |write| unheld_records.write(write)),
            )
            .await
            .map_err(EngineError::from)?;
    }
    let outputs: Vec<StorePath> = unlanded
        .iter()
        .filter(|(_, claim)| claim.input.is_none())
        .map(|(path, _)| path.clone())
        .collect();
    let on_disk = shared.staging.located(&outputs, &core.dir);
    let mut sources = Vec::with_capacity(unlanded.len());
    let mut bytes = Vec::with_capacity(outputs.len());
    for (path, claim) in &unlanded {
        let address = claim.address.clone();
        let nar = match claim.input {
            Some(at) => {
                let Input::Added { nar, .. } = &shared.plan.inputs()[at] else {
                    unreachable!("only added inputs are kept on disk")
                };
                inputs_sent += claim.nar_size;
                nar()
            }
            None => {
                bytes.push((path.clone(), claim.nar_size));
                let written = on_disk.of(path);
                shikumi_transport::produced(move |mut out| {
                    shikumi_derivation::dump_into(&written, &mut out)
                })
            }
        };
        sources.push(SourceNar {
            address,
            nar_size: claim.nar_size,
            nar,
        });
    }
    trace
        .time_step(
            &mut added,
            Step::OutputAdd,
            None,
            core.store.add_sources(sources),
        )
        .await
        .map_err(EngineError::from)?;
    let paths: Vec<StorePath> = unlanded.into_iter().map(|(path, _)| path).collect();
    crate::added(trace, &core.dir, &paths);
    shared.staging.added(&paths);
    sent.extend(bytes);
    Ok(Added {
        sent,
        chain: added,
        inputs_sent,
        unlanded: Vec::new(),
        records: Records::default(),
    })
}

/// whether a build that's done hands what's left to its worktree's owner: one that hands over
/// and wasn't asked to stop, since a build asked to stop returns without a generation and leaves
/// nothing for one.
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

/// whether nothing is left to compile in a build that hands what's left to its worktree's owner:
/// once its units are done, what the adder still holds goes into the hand-over's one write, with
/// what reaches it after, rather than into batches of their own.
fn settled<T, P>(shared: &Build<T, P>) -> bool
where
    T: StoreTransport,
{
    hands_at_end(shared) && shared.unsettled.none_left()
}

/// whether a build hands what it held until its units were done, `batch`, to its worktree's owner
/// rather than adding it: one that hands over and wasn't asked to stop does, while the handover
/// has room for what the batch carries that no earlier batch claimed.
fn hands_at_quiet<T, P>(
    shared: &Build<T, P>,
    batch: &[Adding],
    sent: &HashMap<StorePath, u64>,
) -> bool
where
    T: StoreTransport,
{
    let Some(handing) = shared.handing.as_ref().filter(|_| hands_at_end(shared)) else {
        return false;
    };
    let bytes = batch
        .iter()
        .filter(|adding| !sent.contains_key(adding.staged.address.path()))
        .map(|adding| adding.staged.nar_size)
        .sum();
    handing.reserve(bytes)
}

/// what formed one of the adder's batches, which says when the batch was ready, what released it,
/// and whether it makes room.
enum Formed {
    /// something sent at `ready` asked for the batch, and its chain `by` released it.
    Asked {
        ready: Moment,
        by: Chain,
        asker: Asker,
    },
    /// every unit was done at `at`: the batch is what was held for the build's quiet.
    Quiet { at: Moment },
}

/// what asked for one of the adder's batches.
#[derive(Clone, Copy)]
enum Asker {
    /// outputs arrived and pushed what's held past the high mark, the earliest sent at the
    /// batch's `ready`, whichever held outputs the batch carries.
    Arrivals,
    /// a unit asked for room.
    Room,
    /// a derivation's build needs held outputs in the store.
    Need,
}

impl Formed {
    /// whether the batch makes room, so its outputs' directories go once they've landed.
    fn makes_room(&self) -> bool {
        matches!(
            self,
            Self::Asked {
                asker: Asker::Arrivals | Asker::Room,
                ..
            }
        )
    }
}

/// the two ends of the adder's room making, in bytes of the build's room for outputs: past the
/// high mark it makes room before any unit has to wait for it, until what it holds is at the low
/// mark or under.
#[derive(Debug, Clone, Copy)]
struct Marks {
    high: u64,
    low: u64,
}

/// the marks of a room of `room` bytes. the high mark is half the room: a unit waits for room only
/// once its output doesn't fit, and the outputs waiting hold back every new unit's setup once they
/// pass the room's size, so making room from half leaves the other half for what arrives while
/// those adds land. the low mark is half the high one: a batch's records are one commit that waits for the
/// disk, and draining to it gives that commit several outputs rather than the one that crossed.
fn room_marks(room: u32) -> Marks {
    let high = u64::from(room) / 2;
    Marks {
        high,
        low: high / 2,
    }
}

/// the outputs the adder holds until the units are done, oldest first, kept so a take costs what
/// it takes and the held outputs they refer to, not everything held: each output's place is indexed
/// by its path, a taken one leaves its place empty until the front passes it, and the permits
/// they hold are counted as they come and go.
struct Held {
    outputs: std::collections::VecDeque<Option<Adding>>,
    /// each held output's place, counted from the first place the build ever held.
    at: HashMap<StorePath, u64>,
    /// the place of the front of `outputs`.
    front: u64,
    permits: u64,
    /// [`room_marks`] of the build's room.
    marks: Marks,
}

impl Held {
    fn new(room: u32) -> Self {
        Self {
            outputs: std::collections::VecDeque::new(),
            at: HashMap::new(),
            front: 0,
            permits: 0,
            marks: room_marks(room),
        }
    }

    fn append(&mut self, batch: &mut Vec<Adding>) {
        for adding in batch.drain(..) {
            let place = self.front + self.outputs.len() as u64;
            self.at.insert(adding.staged.address.path().clone(), place);
            self.permits += permits(&adding.room);
            self.outputs.push_back(Some(adding));
        }
    }

    /// gives back the room every held output holds, which keeps them held for the build's quiet:
    /// once nothing is left to compile, an output waiting for room waits for nothing the room
    /// guards, and a batch added to make it would be a write and an add beside the hand-over's.
    fn free_room(&mut self) {
        for adding in self.outputs.iter_mut().flatten() {
            adding.room = None;
        }
        self.permits = 0;
    }

    fn take_all(&mut self) -> Vec<Adding> {
        self.at.clear();
        self.permits = 0;
        self.front += self.outputs.len() as u64;
        self.outputs.drain(..).flatten().collect()
    }

    /// the oldest held outputs covering the larger of `owed` bytes and, once what's held passes
    /// the high mark, what's held past the low one, with every held output they refer to, what they
    /// cover taken off `owed`: none while units owe nothing and what's held is under the high mark.
    fn make_room(&mut self, owed: &mut u64) -> Vec<Adding> {
        let past = if self.permits > self.marks.high {
            self.permits - self.marks.low
        } else {
            0
        };
        let wanted = (*owed).max(past);
        let mut covered = 0u64;
        let mut oldest = Vec::new();
        for (offset, adding) in self.outputs.iter().enumerate() {
            if covered >= wanted {
                break;
            }
            if let Some(adding) = adding {
                covered = covered.saturating_add(adding.staged.nar_size);
                oldest.push(self.front + offset as u64);
            }
        }
        let taken = self.take(oldest);
        let freed: u64 = taken.iter().map(|adding| adding.staged.nar_size).sum();
        *owed = owed.saturating_sub(freed);
        taken
    }

    /// the held outputs `paths` names, and every held output they refer to, for a derivation's
    /// build to read from the store now.
    fn needed_now(&mut self, paths: &[StorePath]) -> Vec<Adding> {
        let places = paths
            .iter()
            .filter_map(|path| self.at.get(path).copied())
            .collect();
        self.take(places)
    }

    /// takes the outputs at `places` and every held output they refer to, through the references
    /// each holds, in their order, giving back the permits they held.
    fn take(&mut self, mut waiting: Vec<u64>) -> Vec<Adding> {
        let mut wanted = std::collections::BTreeSet::new();
        while let Some(place) = waiting.pop() {
            if !wanted.insert(place) {
                continue;
            }
            let adding = self.outputs[(place - self.front) as usize]
                .as_ref()
                .expect("an indexed place holds its output");
            waiting.extend(
                adding
                    .staged
                    .address
                    .references()
                    .iter()
                    .filter_map(|reference| self.at.get(reference).copied()),
            );
        }
        let mut taken = Vec::with_capacity(wanted.len());
        for place in wanted {
            let adding = self.outputs[(place - self.front) as usize]
                .take()
                .expect("an indexed place holds its output");
            self.at.remove(adding.staged.address.path());
            self.permits -= permits(&adding.room);
            taken.push(adding);
        }
        while self.outputs.front().is_some_and(Option::is_none) {
            self.outputs.pop_front();
            self.front += 1;
        }
        taken
    }
}

/// the bytes of the build's room `room` holds.
fn permits(room: &Option<OwnedSemaphorePermit>) -> u64 {
    room.as_ref().map_or(0, |room| room.num_permits() as u64)
}

/// what the adder did: the NAR bytes it sent for each output's address, what released its last
/// add, the NAR bytes the plan's inputs kept on disk sent, and the paths whose adds hadn't landed
/// when the units were done, for a build that hands them over.
struct Added {
    sent: HashMap<StorePath, u64>,
    chain: Chain,
    inputs_sent: u64,
    unlanded: Vec<(StorePath, Unlanded)>,
    /// the records of the outputs among `unlanded` that the adder handed over unrecorded, which
    /// the handover writes with their pending rows.
    records: Records,
}

/// what a pending record of a path the adder started adding holds beside where its bytes are:
/// its NAR's hash and size, its references, for an input kept on disk its place in the plan's
/// inputs, and whether the build knew the store lacked it.
struct Unlanded {
    address: SourceAddress,
    nar_size: u64,
    input: Option<usize>,
    /// whether the build held the path, or knew from the plan that the store lacked it, before
    /// it handed it over: one it didn't may be one the store had before the build, which no one
    /// may name added.
    held: bool,
}

/// what a batch of outputs is recorded with before the daemon holds any of them: each output's
/// provenance, the action index entry its derivation gives it, and what its run read.
#[derive(Debug, Default)]
struct Records {
    outputs: Vec<OutputRecord>,
    actions: Vec<(StorePath, StorePath)>,
    reads: Vec<(Sha256, SourceReads)>,
}

impl Records {
    /// the records of `batch`, each output's reads taken out of it.
    fn of(batch: &mut [Adding]) -> Self {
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
                    },
                });
                records.actions.push((derivation.clone(), path.clone()));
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

    fn is_empty(&self) -> bool {
        self.outputs.is_empty() && self.actions.is_empty() && self.reads.is_empty()
    }

    fn write(&self, write: &shikumi_state::Write<'_>) -> Result<(), shikumi_state::StateError> {
        write.record_outputs(&self.outputs)?;
        write.record_actions(&self.actions)?;
        write.record_source_reads(&self.reads, now_ms())
    }
}

/// what the adder keeps of every batch it has started, which each batch's sort takes off the
/// runtime's thread and gives back: the NAR bytes sent for each output's address, each path a
/// batch in flight adds, the inputs kept on disk an add has started for, and what a pending
/// record of each path the adder has started adding would hold.
struct Book {
    sent: HashMap<StorePath, u64>,
    flying: HashMap<StorePath, Landing>,
    inputs_added: HashSet<StorePath>,
    claims: HashMap<StorePath, Unlanded>,
    batches: std::ops::RangeFrom<u64>,
}

/// a recorded batch sorted into its adds: each input kept on disk that its outputs refer to and
/// no add has started for, with the add's source and where it says it landed, then its outputs'
/// parts.
#[derive(Default)]
struct Sorted {
    inputs: Vec<(StorePath, SourceNar, watch::Sender<Option<Chain>>)>,
    parts: Vec<Part>,
}

/// outputs of one batch that are held and added together, once the earlier adds they wait for
/// have landed.
struct Part {
    before: Vec<watch::Receiver<Option<Chain>>>,
    paths: Vec<StorePath>,
    /// the outputs no earlier batch claimed, which this part adds.
    claimed: Vec<(SourceAddress, u64, PathBuf)>,
    claimed_paths: Vec<StorePath>,
    rooms: Vec<Option<OwnedSemaphorePermit>>,
    landed: watch::Sender<Option<Chain>>,
}

impl Book {
    /// sorts `batch` into its adds, as [`adder`] starts them, against the paths in flight. it
    /// walks every reference of every output, so it runs on the pool, never on the runtime's
    /// thread, which every unit's task shares.
    fn sort(
        mut self,
        batch: Vec<Adding>,
        unadded: &HashMap<StorePath, usize>,
        inputs: &[Input],
    ) -> (Self, Sorted) {
        debug_assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "a batch was sorted on a runtime's thread"
        );
        let mut sorted = Sorted::default();
        // an input kept on disk that one of the batch's outputs refers to is added first, once,
        // apart: the store keeps the output only beside it, so the output waits for it below.
        for output in &batch {
            for reference in output.staged.address.references() {
                let Some(&at) = unadded.get(reference) else {
                    continue;
                };
                if !self.inputs_added.insert(reference.clone()) {
                    continue;
                }
                let Input::Added {
                    address,
                    nar_size,
                    nar,
                    ..
                } = &inputs[at]
                else {
                    unreachable!("only added inputs are kept on disk")
                };
                let source = SourceNar {
                    address: address.clone(),
                    nar_size: *nar_size,
                    nar: nar(),
                };
                self.claims.insert(
                    reference.clone(),
                    Unlanded {
                        address: address.clone(),
                        nar_size: *nar_size,
                        input: Some(at),
                        held: true,
                    },
                );
                let (landed, landing) = watch::channel(None);
                let batch = self.batches.next().expect("batches never run out");
                self.flying
                    .insert(reference.clone(), Landing { batch, landing });
                sorted.inputs.push((reference.clone(), source, landed));
            }
        }
        // a path an earlier batch claimed is that batch's to add; the rest are this one's. an
        // output that refers to a path still in flight waits for the batch adding it, and goes
        // apart from the batch's other outputs, which don't wait with it, unless one refers to
        // a waiting output: the store keeps a path only once what it refers to is there.
        let waits = waiting_in(&batch, |reference| self.flying.contains_key(reference));
        let (mut waiting, mut free) = (Vec::new(), Vec::new());
        for (adding, waits) in batch.into_iter().zip(waits) {
            if waits {
                waiting.push(adding);
            } else {
                free.push(adding);
            }
        }
        for part in [free, waiting] {
            if part.is_empty() {
                continue;
            }
            let before = earlier(
                part.iter()
                    .flat_map(|adding| adding.staged.address.references()),
                &self.flying,
            );
            let mut paths = Vec::with_capacity(part.len());
            let mut claimed = Vec::new();
            let mut rooms = Vec::with_capacity(part.len());
            let (landed, landing) = watch::channel(None);
            let batch = self.batches.next().expect("batches never run out");
            for adding in part {
                rooms.push(adding.room);
                let path = adding.staged.address.path().clone();
                paths.push(path.clone());
                if self.sent.contains_key(&path) {
                    continue;
                }
                self.sent.insert(path.clone(), 0);
                // the batch holds its paths before anything stops it, so the build knows which
                // of them the store had.
                self.claims.insert(
                    path.clone(),
                    Unlanded {
                        address: adding.staged.address.clone(),
                        nar_size: adding.staged.nar_size,
                        input: None,
                        held: true,
                    },
                );
                self.flying.insert(
                    path,
                    Landing {
                        batch,
                        landing: landing.clone(),
                    },
                );
                claimed.push((
                    adding.staged.address,
                    adding.staged.nar_size,
                    adding.staged.written,
                ));
            }
            let claimed_paths = claimed
                .iter()
                .map(|(address, _, _)| address.path().clone())
                .collect();
            sorted.parts.push(Part {
                before,
                paths,
                claimed,
                claimed_paths,
                rooms,
                landed,
            });
        }
        (self, sorted)
    }
}

/// a path an add still in flight carries: which add, and what it released once it landed.
struct Landing {
    batch: u64,
    landing: watch::Receiver<Option<Chain>>,
}

/// `unlanded` with each path after those among them it refers to, the rest in path order, so the
/// order doesn't depend on the order adds were in flight: Kahn's order, by a count of each path's
/// references among them and a map from each to the paths referring to it. paths in a cycle, which
/// can't be addressed, go last, for the store to refuse.
fn refers_first(mut unlanded: Vec<(StorePath, Unlanded)>) -> Vec<(StorePath, Unlanded)> {
    unlanded.sort_by(|one, other| one.0.cmp(&other.0));
    let index: HashMap<&StorePath, usize> = unlanded
        .iter()
        .enumerate()
        .map(|(at, (path, _))| (path, at))
        .collect();
    let mut waiting = vec![0usize; unlanded.len()];
    let mut above: Vec<Vec<usize>> = vec![Vec::new(); unlanded.len()];
    for (at, (_, claim)) in unlanded.iter().enumerate() {
        for reference in claim.address.references() {
            if let Some(&below) = index.get(reference)
                && below != at
            {
                waiting[at] += 1;
                above[below].push(at);
            }
        }
    }
    let mut ready: std::collections::BTreeSet<usize> =
        (0..unlanded.len()).filter(|&at| waiting[at] == 0).collect();
    let mut order = Vec::with_capacity(unlanded.len());
    while let Some(at) = ready.pop_first() {
        order.push(at);
        for &up in &above[at] {
            waiting[up] -= 1;
            if waiting[up] == 0 {
                ready.insert(up);
            }
        }
    }
    let placed: HashSet<usize> = order.iter().copied().collect();
    order.extend((0..unlanded.len()).filter(|at| !placed.contains(at)));
    let mut slots: Vec<Option<(StorePath, Unlanded)>> = unlanded.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|at| slots[at].take().expect("each path is ordered once"))
        .collect()
}

/// what a batch waits on before its hold: one landing for each earlier add that carries a path
/// `references` names.
fn earlier<'a>(
    references: impl IntoIterator<Item = &'a StorePath>,
    flying: &HashMap<StorePath, Landing>,
) -> Vec<watch::Receiver<Option<Chain>>> {
    let mut seen = HashSet::new();
    references
        .into_iter()
        .filter_map(|reference| flying.get(reference))
        .filter(|flying| seen.insert(flying.batch))
        .map(|flying| flying.landing.clone())
        .collect()
}

/// which of `batch`'s outputs wait for an earlier batch: each that refers to a path `in_flight`,
/// and each that refers to one of the batch's outputs that waits, at any depth.
fn waiting_in(batch: &[Adding], in_flight: impl Fn(&StorePath) -> bool) -> Vec<bool> {
    let outputs: Vec<(&StorePath, &BTreeSet<StorePath>)> = batch
        .iter()
        .map(|adding| {
            (
                adding.staged.address.path(),
                adding.staged.address.references(),
            )
        })
        .collect();
    waiting(&outputs, in_flight)
}

/// [`waiting_in`] over each output's path and references: what waits, and then whatever refers
/// to what waits, walked from the outputs that wait outright, each output once.
fn waiting(
    outputs: &[(&StorePath, &BTreeSet<StorePath>)],
    in_flight: impl Fn(&StorePath) -> bool,
) -> Vec<bool> {
    let at: HashMap<&StorePath, usize> = outputs
        .iter()
        .enumerate()
        .map(|(index, (path, _))| (*path, index))
        .collect();
    let mut referrers: Vec<Vec<usize>> = vec![Vec::new(); outputs.len()];
    for (index, (_, references)) in outputs.iter().enumerate() {
        for reference in references.iter() {
            if let Some(&referred) = at.get(reference) {
                referrers[referred].push(index);
            }
        }
    }
    let mut waits: Vec<bool> = outputs
        .iter()
        .map(|(_, references)| references.iter().any(&in_flight))
        .collect();
    let mut walk: Vec<usize> = (0..outputs.len()).filter(|&index| waits[index]).collect();
    while let Some(index) = walk.pop() {
        for &referrer in &referrers[index] {
            if !waits[referrer] {
                waits[referrer] = true;
                walk.push(referrer);
            }
        }
    }
    waits
}

/// what a batch's add released its next steps with, the NAR bytes it sent for each output it
/// added, the paths it claimed, which are in the store now, and the NAR bytes it sent for an
/// input kept on disk.
type BatchAdded = Result<(Chain, Vec<(StorePath, u64)>, Vec<StorePath>, u64), EngineError>;

/// what a batch's add gave back, or its failure; a panic in it is Shikumi's, so it goes on as
/// the adder's.
fn joined_add<T>(
    joined: Result<Result<T, EngineError>, tokio::task::JoinError>,
) -> Result<T, EngineError> {
    match joined {
        Ok(added) => added,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => unreachable!("an add is aborted only when the build is dropped: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("{}-{name}", "a".repeat(32))).unwrap()
    }

    // one batch holds a node waiting for its library, which an earlier batch is adding, and the
    // node above it, which names it and a library of the same batch. the one above waits too, or
    // it reaches the store before what it refers to and the store refuses it.
    #[test]
    fn what_refers_to_a_waiting_output_waits_with_it() {
        let (lib1, lib2, lib3) = (path("lib-1"), path("lib-2"), path("lib-3"));
        let (node1, node2, node3) = (path("node-1"), path("node-2"), path("node-3"));
        let other = path("other");
        let names = |paths: &[&StorePath]| -> BTreeSet<StorePath> {
            paths.iter().map(|path| (*path).clone()).collect()
        };
        let references = [
            names(&[]),
            names(&[&lib1]),
            names(&[&lib2, &node1]),
            names(&[]),
            names(&[&lib3, &node2]),
            names(&[&lib2]),
        ];
        let paths = [&lib2, &node1, &node2, &lib3, &node3, &other];
        let outputs: Vec<(&StorePath, &BTreeSet<StorePath>)> =
            paths.into_iter().zip(&references).collect();
        let waits = waiting(&outputs, |reference| *reference == lib1);
        assert_eq!(waits, [false, true, true, false, true, false]);
    }

    // every output of a large batch names the few libraries one earlier batch is still adding.
    // the batch waits on that add once, not once per output and reference, or its wait grows
    // with the square of the batch.
    #[test]
    fn a_batch_waits_once_on_each_earlier_add_whatever_it_names_of_it() {
        let (_one, landing_one) = watch::channel(None);
        let (_two, landing_two) = watch::channel(None);
        let libraries: Vec<StorePath> = (0..4).map(|n| path(&format!("lib-{n}"))).collect();
        let mut flying = HashMap::new();
        for (at, library) in libraries.iter().enumerate() {
            let (batch, landing) = if at < 3 {
                (0, landing_one.clone())
            } else {
                (1, landing_two.clone())
            };
            flying.insert(library.clone(), Landing { batch, landing });
        }
        let outputs = 3000;
        let named = (0..outputs).flat_map(|_| libraries.iter());
        let before = earlier(named, &flying);
        assert_eq!(before.len(), 2, "one wait for each of the two earlier adds");
        assert!(before[0].same_channel(&landing_one) != before[1].same_channel(&landing_one));
    }

    // an output that parks counts its bytes before it gives its unit-work place back: giving it
    // back grants it at once, so a unit waiting for a place under the parked bytes' gate would
    // otherwise start without seeing them. one place, held, and a waiter on it whose gate the
    // parking output's bytes close: the queue decides every grant under its lock, so one poll
    // after each step shows whether the waiter has its place.
    #[test]
    fn an_output_that_parks_counts_its_bytes_before_its_place_goes_back() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (trace, name) = (Arc::new(Trace::start()), UnitName::new("parking").unwrap());
            let holder = crate::queue::Holder {
                trace: &trace,
                unit: &name,
            };
            let units = crate::queue::Queue::new(1);
            let gate = crate::queue::Gate::new(&units, 10);
            let priority = |unit| crate::queue::Priority {
                build: 0,
                stage: crate::queue::Stage::Starting,
                height: 1,
                unit,
            };
            let mut place = crate::queue::Place::take(
                gate.claim(priority(0), Resource::OutputRoom),
                &mut Chain::start(),
                holder,
            )
            .await;
            let mut chain = Chain::start();
            let mut waiting = Box::pin(gate.claim(priority(1), Resource::OutputRoom).take(
                Resource::UnitWork,
                &mut chain,
                holder,
            ));
            assert!(
                crate::queue::poll_once(&mut waiting).is_none(),
                "a unit took a place another unit holds"
            );
            let parked = park(&gate, Some(&mut place), 10);
            assert!(
                crate::queue::poll_once(&mut waiting).is_none(),
                "a unit took the place the parking output gave back before its bytes were counted"
            );
            drop(parked);
            assert!(
                crate::queue::poll_once(&mut waiting).is_some(),
                "the place didn't go to the waiter once the parked bytes went"
            );
        });
    }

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

    // the heights a build's units claim its slots by are its plan's costs summed: a unit costing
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
        let (graph, _) = checked(&plan).unwrap();
        assert_eq!(
            graph.heights,
            [8, 2, 1],
            "the build's heights didn't weigh its plan's costs"
        );
    }
}
