//! the dataflow schedule of one build.
//!
//! it has three parts. the walk finds what a build can reuse without running anything, a wave of
//! units whose inputs the index already knows at a time, and reuses every unit whose output is
//! still valid and whose inputs are reused too. the run starts every other unit as a task of its
//! own once its own inputs have outputs, never by graph level: a unit the walk made from the inputs
//! it now has takes the walk's lookup, and any other looks itself up, since an input it waited for
//! may have given the bytes it had before. the adder takes the owned sandbox's outputs to the store
//! beside the run, within the build's room for waiting outputs, and what a finished run left warm
//! is kept and published beside both, so no unit waits for it. where a lookup looks, and why a
//! pair is found through its reads only as one, is in docs/explanation/architecture.md, under
//! Early cutoff, why what's built on such a hit is asserted under Provenance, and what each part
//! costs under Scale. a pair's two units in the owned sandbox are a case of the run, described
//! with the executors under Execution.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use shikumi_action::{Action, Family};
use shikumi_derivation::{Sha256, StoreDerivation, StoreDir, StoreName, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{Facts, OutputRecord, Provenance, Redistribution, SourceReads};
use shikumi_trace::{Outcome, Run, Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::jobserver::Jobserver;
use crate::owned::{Handoff, Release, Running, Staged, Staging, retire};
use crate::plan::{Graph, Pair};
use crate::{Asked, Built, Core, EngineError, Plan, Produced, Rooting, Seeds};

/// an owned unit's output on its way to the store.
struct Adding {
    derivation: StorePath,
    family: Family,
    staged: Staged,
    /// what the run read of its source, under its unit's source-reads key, to record beside the
    /// output.
    reads: Option<(Sha256, String)>,
    /// the output's share of the build's room, given back once the store has it.
    room: OwnedSemaphorePermit,
}

/// a unit the walk made into its action and derivation and looked up, with the inputs it was made
/// from: a task given the same inputs takes this rather than making and looking it up again.
struct Walked {
    inputs: Vec<StorePath>,
    action: Action,
    drv: StoreDerivation,
    /// the unit's source-reads key, if its action exposes more than it reads.
    key: Option<Sha256>,
    found: Option<Found>,
}

/// a unit made into its action and derivation, with its source-reads key if it has one.
#[derive(Clone, Copy)]
struct Made<'a> {
    unit: usize,
    action: &'a Action,
    drv: &'a StoreDerivation,
    key: Option<Sha256>,
}

/// an output a lookup found for a unit, and where.
#[derive(Debug, Clone)]
enum Found {
    /// the action index's entry for the unit's derivation.
    Action(StorePath),
    /// a run under the unit's source-reads key whose reads still hold.
    SourceReads { key: Sha256, output: StorePath },
}

impl Found {
    fn output(&self) -> &StorePath {
        match self {
            Self::Action(output) | Self::SourceReads { output, .. } => output,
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
    reads: &HashMap<Sha256, Vec<SourceReads>>,
) -> Option<Found> {
    if let Some(output) = actions.remove(drv.path()) {
        return Some(Found::Action(output));
    }
    let key = key?;
    let record = reads
        .get(key)?
        .iter()
        .find(|record| plan.source_reads_hold(unit, &record.reads))?;
    Some(Found::SourceReads {
        key: *key,
        output: record.output.clone(),
    })
}

/// looks up each derivation in the action index and, for each that's missing with a source-reads
/// key, that key's runs, in one read.
async fn look_up<T: StoreTransport>(
    core: &Core<T>,
    wanted: Vec<(StorePath, Option<Sha256>)>,
) -> Result<
    (
        HashMap<StorePath, StorePath>,
        HashMap<Sha256, Vec<SourceReads>>,
    ),
    EngineError,
> {
    Ok(core
        .database
        .read_blocking(move |read| {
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
        })
        .await?)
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
        /// says whether the metadata unit has to run, having found no output to reuse.
        wanted: oneshot::Sender<bool>,
        /// the released output, or that the metadata unit runs alone.
        handoff: oneshot::Receiver<Handoff>,
    },
    Codegen {
        wanted: oneshot::Receiver<bool>,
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
    /// a permit per byte of owned outputs the build may keep waiting for the store.
    room: Arc<Semaphore>,
    /// the owned sandbox's pool of tokens, the engine's, which the build holds while it runs.
    jobserver: Option<Arc<Jobserver>>,
    /// whether each unit is a pair's metadata unit, whose program run alone stops part way and
    /// leaves no warm state to keep.
    metadata: Arc<[bool]>,
    /// each paired unit's partner. a paired unit's own lookup takes only the action index: the
    /// walk decides a pair's source-reads hits for both units at once.
    partner: Arc<[Option<usize>]>,
    /// keeping and publishing what finished runs left warm, beside the rest of the build and
    /// joined before it returns, so no unit waits for it. it holds a task per unit that ran with
    /// warm state at most, and each waits for the warm store's room to publish.
    warming: Mutex<JoinSet<Option<StorePath>>>,
    /// what went wrong with warm state, reported with the build rather than failing it.
    warnings: Mutex<Vec<String>>,
    /// warm directories runs couldn't finish where they stood, given back before the build returns.
    leftovers: Arc<crate::warm::Leftovers>,
    /// what the build's runs were seeded from, and what they reused.
    counts: crate::warm::Counts,
}

/// a unit's output, and whether it rests on an output a lookup found through the source-reads
/// index in this build: such an output stands for an action no sandbox ran, so whatever is built
/// on it is asserted until a derivation of that action confirms it.
struct Done {
    produced: Produced,
    rests: bool,
}

/// the most owned outputs waiting for the adder at once, however small.
const ADDS: usize = 1024;

pub(crate) async fn build<T, P>(
    core: &Arc<Core<T>>,
    plan: Arc<P>,
    trace: &Arc<Trace>,
    rooting: Option<&Rooting>,
) -> Result<Built<T::Hold>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = plan.units();
    let graph = Graph::new(units, plan.pairs())?;
    let names: Arc<[UnitName]> = units
        .iter()
        .map(|unit| {
            UnitName::new(unit.name.as_str())
                .map_err(|error| EngineError::Plan(format!("a unit's name: {error}")))
        })
        .collect::<Result<_, _>>()?;
    let mut partner = vec![None; units.len()];
    for pair in plan.pairs() {
        partner[pair.metadata] = Some(pair.codegen);
        partner[pair.codegen] = Some(pair.metadata);
    }
    let partner: Arc<[Option<usize>]> = partner.into();
    let mut walked = walk(core, &plan, &names, &graph, trace).await?;
    let found: Vec<Option<StorePath>> = walked
        .iter()
        .map(|walked| {
            walked
                .as_ref()
                .and_then(|walked| walked.found.as_ref())
                .map(|found| found.output().clone())
        })
        .collect();
    let asked = match rooting {
        Some(rooting) => {
            let outputs: Option<BTreeSet<StorePath>> = found.iter().cloned().collect();
            let snapshot_names = crate::warm::snapshot_names(found.iter().flatten());
            let local = core.store.local_roots();
            match rooting
                .generations
                .rooted(&core.dir, local, rooting.cached, outputs, &snapshot_names)
                .await
            {
                Ok(generation) => {
                    return reuse(core, &plan, &names, &graph, &walked, generation, trace).await;
                }
                Err(guard) => Asked::Store(Some(guard)),
            }
        }
        None => Asked::Store(None),
    };
    trace
        .time_async(Step::Connect, None, core.store.open())
        .await?;
    let hold = Arc::new(T::Hold::default());
    // the generations' manifests and the newest one's snapshots, read before the query so they
    // go out with it: a no-op whose set is unchanged then roots without asking again.
    let (rooted, had): (Vec<StorePath>, BTreeSet<StorePath>) = match rooting {
        Some(rooting) => {
            let (generations, dir) = (rooting.generations.clone(), core.dir.clone());
            crate::blocking(move || (generations.rooting(&dir), generations.snapshots())).await
        }
        None => (Vec::new(), BTreeSet::new()),
    };
    let named: Vec<StorePath> = {
        let mut named: Vec<StorePath> = found
            .iter()
            .flatten()
            .chain(crate::inputs::held(plan.inputs()))
            .chain(&rooted)
            .chain(&had)
            .cloned()
            .collect();
        named.sort();
        named.dedup();
        named
    };
    let valid = trace
        .time_async(Step::Hold, None, core.store.hold(&hold, &named))
        .await?;
    let source_bytes = crate::inputs::place(&*core.store, plan.inputs(), &valid, trace).await?;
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
            Some(Found::SourceReads { key, .. }) => {
                refreshed.push((*key, output.clone()));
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
        });
    }
    // a paired unit not reused here never takes a source-reads hit later; one whose output the
    // store has lost is forgotten, as a unit's own lookup forgets it.
    let mut gone = Vec::new();
    for (unit, walked) in walked.iter_mut().enumerate() {
        if partner[unit].is_some()
            && done[unit].is_none()
            && let Some(walked) = walked
            && let Some(Found::SourceReads { key, output }) = &walked.found
        {
            if !valid.contains(output) {
                gone.push((*key, output.clone()));
            }
            walked.found = None;
        }
    }
    if !refreshed.is_empty() || !gone.is_empty() {
        let now = now_ms();
        core.database
            .write_blocking(move |write| {
                write.refresh_source_reads(&refreshed, now)?;
                write.forget_source_reads(&gone)
            })
            .await?;
    }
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
    let jobserver = match &core.owned {
        Some(owned) => Some(owned.pool()?),
        None => None,
    };
    let mut metadata = vec![false; units.len()];
    for pair in plan.pairs() {
        metadata[pair.metadata] = true;
    }
    let shared = Arc::new(Build {
        core: core.clone(),
        metadata: metadata.into(),
        partner,
        warming: Mutex::new(JoinSet::new()),
        warnings: Mutex::new(Vec::new()),
        leftovers: match &core.owned {
            Some(owned) => crate::warm::Leftovers::new(&owned.warm),
            None => crate::warm::Leftovers::none(),
        },
        counts: crate::warm::Counts::default(),
        plan,
        names,
        trace: trace.clone(),
        hold,
        staging: Staging::new(core.owned.as_ref()),
        slots: crate::owned::Slots::default(),
        room: Arc::new(Semaphore::new(core.queued as usize)),
        jobserver,
    });
    let built = tokio::try_join!(
        run(&shared, &graph, done, walked, ends, adds),
        add(&shared, pending)
    );
    // the build's warm work is joined, and what it left given back, however the units ended: a
    // failed build's keeps and publishes finish before it returns, and its warnings go with its
    // error.
    let mut warming = std::mem::take(
        &mut *shared
            .warming
            .lock()
            .expect("no panic holds the build's warming"),
    );
    let mut snapshots = BTreeSet::new();
    while let Some(joined) = warming.join_next().await {
        match joined {
            Ok(published) => snapshots.extend(published),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                unreachable!("warming is aborted only when the build is dropped: {error}")
            }
        }
    }
    shared.leftovers.give_back(&shared.warnings).await;
    // a failed build may have run something, whatever it returns.
    let ran = match &built {
        Ok((done, _)) => done
            .iter()
            .any(|unit| matches!(unit.outcome, Outcome::Ran { .. })),
        Err(_) => true,
    };
    if let Some(owned) = &core.owned
        && let Err(error) = owned.warm.tidy(ran).await
    {
        shared
            .warnings
            .lock()
            .expect("no panic holds the build's warnings")
            .push(format!("tidying the worktree's sessions: {error}"));
    }
    let Build {
        hold,
        warnings,
        counts,
        slots,
        ..
    } = Arc::into_inner(shared).expect("every task of the build has finished");
    let unwatched = slots.unwatched();
    drop(slots);
    let warnings = warnings
        .into_inner()
        .expect("no panic holds the build's warnings");
    let (mut done, sent) = match built {
        Ok(built) => built,
        Err(error) if warnings.is_empty() => return Err(error),
        Err(error) => {
            return Err(EngineError::Warned {
                error: Box::new(error),
                warnings,
            });
        }
    };
    for produced in done.iter_mut() {
        if let Some(sent) = sent.get(&produced.output) {
            produced.sent = *sent;
        }
    }
    let generation = match rooting {
        Some(rooting) => {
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
            let found: BTreeSet<StorePath> = rooted
                .into_iter()
                .filter(|path| valid.contains(path))
                .collect();
            let writing =
                rooting
                    .generations
                    .write_known(&*core.store, &core.dir, live, &hold, &found);
            Some(trace.time_async(Step::Rooting, None, writing).await?)
        }
        None => None,
    };
    Ok(Built {
        units: done,
        snapshots,
        asked,
        source_bytes,
        generation,
        warnings,
        seeds: Seeds {
            own: counts.own.into_inner(),
            own_copy: counts.own_copy.into_inner(),
            snapshot: counts.snapshot.into_inner(),
        },
        reused: counts.reused.into_inner(),
        unwatched,
        hold: Arc::into_inner(hold).expect("every task that held paths has finished"),
    })
}

/// a build whose guards all held: every unit reuses what the walk found, which the worktree's
/// newest generation roots and the disk holds, so nothing runs and the store isn't asked. the
/// source-reads records it took are refreshed, as any reuse refreshes them.
async fn reuse<T, P>(
    core: &Arc<Core<T>>,
    plan: &Arc<P>,
    names: &[UnitName],
    graph: &Graph,
    walked: &[Option<Walked>],
    generation: shikumi_outputs::Generation,
    trace: &Trace,
) -> Result<Built<T::Hold>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let mut units: Vec<Option<Produced>> = (0..plan.units().len()).map(|_| None).collect();
    let mut refreshed = Vec::new();
    for &unit in &graph.order {
        let found = walked[unit]
            .as_ref()
            .and_then(|walked| walked.found.as_ref())
            .expect("every unit was found when the guards hold");
        if let Found::SourceReads { key, output } = found {
            refreshed.push((*key, output.clone()));
        }
        trace.unit(&names[unit], Outcome::Reused);
        units[unit] = Some(Produced {
            output: found.output().clone(),
            outcome: Outcome::Reused,
            sent: 0,
        });
    }
    if !refreshed.is_empty() {
        let now = now_ms();
        core.database
            .write_blocking(move |write| write.refresh_source_reads(&refreshed, now))
            .await?;
    }
    let mut warnings = Vec::new();
    if let Some(owned) = &core.owned
        && let Err(error) = owned.warm.tidy(false).await
    {
        warnings.push(format!("tidying the worktree's sessions: {error}"));
    }
    Ok(Built {
        units: units
            .into_iter()
            .map(|unit| unit.expect("the order names every unit"))
            .collect(),
        snapshots: BTreeSet::new(),
        asked: Asked::Guards,
        source_bytes: 0,
        generation: Some(generation),
        seeds: Seeds::default(),
        reused: 0,
        warnings,
        unwatched: None,
        hold: T::Hold::default(),
    })
}

/// one wave's lookups, each with the unit it's for and what it was made from.
type Hit = (
    usize,
    Vec<StorePath>,
    Action,
    StoreDerivation,
    Option<Sha256>,
    Option<Found>,
);

/// keeps a pair's source-reads hit only where its partner has a hit too, in this wave or an
/// earlier one, and the files the metadata unit's output holds are the same in the codegen
/// unit's: then the two outputs came from one compile and name one crate hash. any other
/// source-reads hit of a pair is dropped, so the pair runs, as one, from this build's actions;
/// an index hit stays, since it's for this build's own action.
async fn paired_hits<T, P>(
    core: &Core<T>,
    plan: &Arc<P>,
    walked: &[Option<Walked>],
    hits: &mut [Hit],
) where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let here: HashMap<usize, usize> = hits
        .iter()
        .enumerate()
        .map(|(at, hit)| (hit.0, at))
        .collect();
    let found = |unit: usize| -> Option<&Found> {
        match here.get(&unit) {
            Some(&at) => hits[at].5.as_ref(),
            None => walked[unit]
                .as_ref()
                .and_then(|walked| walked.found.as_ref()),
        }
    };
    let pairs = plan.pairs();
    // each pair once, with the outputs to compare, when either side's hit is through its reads.
    let mut checks = Vec::new();
    let mut dropped = Vec::new();
    for pair in pairs {
        let (metadata, codegen) = (found(pair.metadata), found(pair.codegen));
        let by_reads = |found: Option<&Found>| matches!(found, Some(Found::SourceReads { .. }));
        if !(here.contains_key(&pair.metadata) || here.contains_key(&pair.codegen))
            || !(by_reads(metadata) || by_reads(codegen))
        {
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
    let disagree: Vec<Pair> = shikumi_parallel::run(move || {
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
    .await;
    for pair in dropped.into_iter().chain(disagree) {
        for unit in [pair.metadata, pair.codegen] {
            if let Some(&at) = here.get(&unit)
                && matches!(hits[at].5, Some(Found::SourceReads { .. }))
            {
                hits[at].5 = None;
            }
        }
    }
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

/// each unit whose inputs the index knows, made into its action and derivation and looked up, a
/// wave at a time: the units whose inputs the last wave found in the index, made side by side on
/// the data-parallel pool and looked up together.
async fn walk<T, P>(
    core: &Core<T>,
    plan: &Arc<P>,
    names: &Arc<[UnitName]>,
    graph: &Graph,
    trace: &Arc<Trace>,
) -> Result<Vec<Option<Walked>>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = plan.units();
    let mut walked: Vec<Option<Walked>> = (0..units.len()).map(|_| None).collect();
    // how many of each unit's inputs the index named an output for.
    let mut found = vec![0usize; units.len()];
    let mut wave: Vec<usize> = (0..units.len())
        .filter(|&unit| units[unit].inputs.is_empty())
        .collect();
    while !wave.is_empty() {
        let inputs: Vec<(usize, Vec<StorePath>)> = wave
            .iter()
            .map(|&unit| {
                let inputs = units[unit]
                    .inputs
                    .iter()
                    .map(|&input| {
                        walked[input]
                            .as_ref()
                            .and_then(|walked| walked.found.as_ref())
                            .map(|found| found.output().clone())
                            .expect("a unit joins a wave once every input has an indexed output")
                    })
                    .collect();
                (unit, inputs)
            })
            .collect();
        let made = {
            let (plan, names, dir, trace) =
                (plan.clone(), names.clone(), core.dir.clone(), trace.clone());
            shikumi_parallel::run(move || {
                inputs
                    .into_par_iter()
                    .map(|(unit, inputs)| {
                        let (action, drv) =
                            derive(&*plan, &names[unit], &dir, unit, &inputs, &trace)?;
                        let key = plan.source_reads_key(unit, &inputs, &action);
                        Ok((unit, inputs, action, drv, key))
                    })
                    .collect::<Result<Vec<_>, EngineError>>()
            })
            .await?
        };
        let wanted = made
            .iter()
            .map(|(_, _, _, drv, key)| (drv.path().clone(), *key))
            .collect();
        let start = monotonic_ns();
        let (mut actions, reads) = look_up(core, wanted).await?;
        trace.record(Step::State, None, start, monotonic_ns());
        let mut hits: Vec<_> = made
            .into_iter()
            .map(|(unit, inputs, action, drv, key)| {
                let hit = find(&**plan, unit, &drv, key.as_ref(), &mut actions, &reads);
                (unit, inputs, action, drv, key, hit)
            })
            .collect();
        paired_hits(core, plan, &walked, &mut hits).await;
        wave.clear();
        for (unit, inputs, action, drv, key, hit) in hits {
            if hit.is_some() {
                for &dependent in &graph.dependents[unit] {
                    found[dependent] += 1;
                    if found[dependent] == units[dependent].inputs.len() {
                        wave.push(dependent);
                    }
                }
            }
            walked[unit] = Some(Walked {
                inputs,
                action,
                drv,
                key,
                found: hit,
            });
        }
    }
    Ok(walked)
}

/// a unit's action and its derivation, timed as the unit's synthesis.
fn derive<P: Plan>(
    plan: &P,
    name: &UnitName,
    dir: &StoreDir,
    unit: usize,
    inputs: &[StorePath],
    trace: &Trace,
) -> Result<(Action, StoreDerivation), EngineError> {
    let start = monotonic_ns();
    let action = plan
        .action(unit, inputs)
        .map_err(|message| EngineError::Plan(format!("unit {name}: {message}")))?;
    let drv = action.derivation(dir)?;
    trace.record(Step::DrvSynthesis, Some(name), start, monotonic_ns());
    Ok((action, drv))
}

/// every unit not reused yet, each started as its own task once its inputs are done, with what
/// the walk made of it. the first failure returns at once, and dropping the set aborts every
/// other unit's task. `adds` goes to each task, and the adder ends once the last one is dropped,
/// with this call.
async fn run<T, P>(
    shared: &Arc<Build<T, P>>,
    graph: &Graph,
    mut done: Vec<Option<Done>>,
    mut walked: Vec<Option<Walked>>,
    mut ends: Vec<Option<End>>,
    adds: mpsc::Sender<Adding>,
) -> Result<Vec<Produced>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    let units = shared.plan.units();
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
        let inputs: Vec<StorePath> = units[unit]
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
        // an input that gave other bytes than the index named makes this a different action.
        let walked = walked[unit].take().filter(|walked| walked.inputs == inputs);
        let (shared, adds) = (shared.clone(), adds.clone());
        let end = ends[unit].take();
        tasks.spawn(async move {
            (
                unit,
                shared.unit(unit, inputs, rests, walked, end, adds).await,
            )
        });
    };
    for unit in 0..units.len() {
        if done[unit].is_none() && waiting[unit] == 0 {
            start(unit, &done, &mut walked, &mut ends, &mut tasks);
        }
    }
    while let Some(joined) = tasks.join_next().await {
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
                tasks.abort_all();
                while let Some(joined) = tasks.join_next().await {
                    if let Err(error) = joined
                        && error.is_panic()
                    {
                        std::panic::resume_unwind(error.into_panic());
                    }
                }
                return Err(error);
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
        .map(|done| done.expect("every unit of a checked plan runs").produced)
        .collect())
}

impl<T, P> Build<T, P>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    /// one unit: its action and derivation, then the output a lookup finds for it if the store
    /// still has it, and otherwise a run in the build's executor. `walked` is the walk's lookup
    /// of the unit from these same inputs, if it made one, and `rests` says whether an input rests
    /// on a source-reads hit.
    async fn unit(
        self: Arc<Self>,
        unit: usize,
        inputs: Vec<StorePath>,
        rests: bool,
        walked: Option<Walked>,
        end: Option<End>,
        adds: mpsc::Sender<Adding>,
    ) -> Result<Done, EngineError> {
        self.decide(unit, &inputs, rests, walked, end, &adds).await
    }

    /// the unit's output, reused or run. a paired unit's lookup here takes only the action index,
    /// since the walk alone sees both units of a pair at once.
    async fn decide(
        self: Arc<Self>,
        unit: usize,
        inputs: &[StorePath],
        rests: bool,
        walked: Option<Walked>,
        end: Option<End>,
        adds: &mpsc::Sender<Adding>,
    ) -> Result<Done, EngineError> {
        let core = &self.core;
        let name = &self.names[unit];
        let (action, drv, key, found) = match walked {
            Some(walked) => (walked.action, walked.drv, walked.key, walked.found),
            None => {
                let (action, drv) =
                    derive(&*self.plan, name, &core.dir, unit, inputs, &self.trace)?;
                let key = self.plan.source_reads_key(unit, inputs, &action);
                let looked = key.filter(|_| self.partner[unit].is_none());
                let start = monotonic_ns();
                let (mut actions, reads) =
                    look_up(core, vec![(drv.path().clone(), looked)]).await?;
                self.trace
                    .record(Step::State, Some(name), start, monotonic_ns());
                let found = find(
                    &*self.plan,
                    unit,
                    &drv,
                    looked.as_ref(),
                    &mut actions,
                    &reads,
                );
                (action, drv, key, found)
            }
        };
        if let Some(found) = found {
            let output = found.output().clone();
            // units that find hits at once grow the build's hold together, as one request.
            let valid = self
                .trace
                .time_async(
                    Step::Hold,
                    Some(name),
                    core.store.hold(&self.hold, std::slice::from_ref(&output)),
                )
                .await?;
            if valid.contains(&output) {
                // a partner that has stopped waiting has nothing left to hear.
                match end {
                    Some(End::Metadata { wanted, .. }) => drop(wanted.send(false)),
                    Some(End::Codegen { handoff, .. }) => drop(handoff.send(Handoff::Alone)),
                    None => {}
                }
                let by_reads = match found {
                    Found::SourceReads { key, output } => {
                        let now = now_ms();
                        core.database
                            .write_blocking(move |write| {
                                write.refresh_source_reads(&[(key, output)], now)
                            })
                            .await?;
                        true
                    }
                    Found::Action(_) => false,
                };
                return Ok(Done {
                    produced: Produced {
                        output,
                        outcome: Outcome::Reused,
                        sent: 0,
                    },
                    rests: rests || by_reads,
                });
            }
            // the entry names an output the store has lost, so it says nothing about what the
            // unit gives now; forgotten, it leaves room for whatever this run records, which an
            // output recorded as built would otherwise keep from it.
            let derivation = drv.path().clone();
            core.database
                .write_blocking(move |write| match found {
                    Found::Action(output) => write.forget_actions(&[(derivation, output)]),
                    Found::SourceReads { key, output } => {
                        write.forget_source_reads(&[(key, output)])
                    }
                })
                .await?;
        }
        let mut release = None;
        match end {
            Some(End::Metadata { wanted, handoff }) => {
                // a codegen unit that has stopped waiting runs alone, and says so below.
                let _ = wanted.send(true);
                match handoff.await {
                    Ok(Handoff::Released { number, dir }) => {
                        let made = Made {
                            unit,
                            action: &action,
                            drv: &drv,
                            key,
                        };
                        let adopted = self.adopt(made, number, dir, adds).await;
                        if adopted.is_err() {
                            self.trace.unit(
                                name,
                                Outcome::Failed {
                                    executor: core.executor(),
                                },
                            );
                        }
                        return adopted.map(|produced| Done { produced, rests });
                    }
                    Ok(Handoff::Alone) => {}
                    Ok(Handoff::Failed(why)) => {
                        return Err(EngineError::Unit {
                            unit: name.to_string(),
                            detail: format!(
                                "the process it shares with its codegen unit released nothing: {why}"
                            ),
                        });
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
                if wanted.await == Ok(true) {
                    release = Some(Release {
                        line,
                        files,
                        to: handoff,
                    });
                }
            }
            None => {}
        }
        // the one slot a fused pair holds is the codegen unit's: its task owns the process.
        let _slot = core
            .slots
            .acquire()
            .await
            .expect("the build-slot semaphore is never closed");
        let made = Made {
            unit,
            action: &action,
            drv: &drv,
            key,
        };
        let ran = self.execute(made, inputs, rests, adds, release).await;
        if ran.is_err() {
            self.trace.unit(
                name,
                Outcome::Failed {
                    executor: core.executor(),
                },
            );
        }
        ran.map(|produced| Done { produced, rests })
    }

    /// runs the unit in the build's executor; with `release`, as a fused pair's codegen unit.
    /// with a source-reads key, what the run read is recorded beside its output. a derivation
    /// whose inputs `rests` on a source-reads hit gives an asserted output.
    async fn execute(
        self: &Arc<Self>,
        made: Made<'_>,
        inputs: &[StorePath],
        rests: bool,
        adds: &mpsc::Sender<Adding>,
        release: Option<Release>,
    ) -> Result<Produced, EngineError> {
        let Made {
            unit, action, drv, ..
        } = made;
        let core = &self.core;
        let name = &self.names[unit];
        match &core.owned {
            Some(owned) => {
                let fused = release.is_some();
                let mut running = self.running(unit, action, drv);
                // the unit holds its slot now, and only now leases its inputs that are still
                // staged: a unit waiting for a slot keeps no run directory, so what the build
                // keeps on disk follows its slots, not how many units are ready. the backend may
                // read the inputs to say what its warm state is, and the run binds them.
                let (on_disk, inputs_held) = self.staging.lease(inputs, &core.dir);
                let wanted = {
                    let (plan, inputs, action, env) = (
                        self.plan.clone(),
                        inputs.to_vec(),
                        action.clone(),
                        running.env.clone(),
                    );
                    crate::blocking(move || {
                        plan.warm(unit, &inputs, &action, &env, &|path| on_disk.of(path))
                    })
                    .await
                };
                let warm = match wanted {
                    Some(warm) => {
                        let context = self.warm_context(owned, name);
                        core.seed(&context, warm, !self.metadata[unit]).await
                    }
                    None => None,
                };
                running.warm = warm.as_ref();
                let seeded = warm
                    .as_ref()
                    .is_some_and(|warm| warm.seed != crate::warm::Seed::Empty);
                let ran = core
                    .run_owned(
                        owned,
                        crate::owned::Lending {
                            staging: &self.staging,
                            slots: &self.slots,
                        },
                        running,
                        release,
                        self.jobserver
                            .as_ref()
                            .expect("a build in the owned sandbox has its pool"),
                        &self.trace,
                    )
                    .await;
                retire(self.staging.release(inputs_held)).await;
                let staged = match (ran, warm) {
                    (Ok(staged), Some(warm)) => {
                        self.warm_later(unit, warm, action.name().clone());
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
                let path = staged.address.path().clone();
                let on_disk = self.staging.located([&path], &self.core.dir).of(&path);
                let reads = self
                    .reads(made, on_disk, staged.address.references().clone())
                    .await;
                let output = self.queue(staged, action, drv, reads, adds).await;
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
                let (derived, ()) = core
                    .run_derivation(
                        crate::derive::Deriving {
                            unit: name,
                            action,
                            drv,
                            rests,
                        },
                        &self.hold,
                        &self.trace,
                        |_, _| Ok(()),
                    )
                    .await?;
                let output = derived.readdressed.address.path().clone();
                // a store reached over ssh-ng isn't on this machine's disk, and its outputs say
                // nothing here.
                let on_disk = PathBuf::from(core.dir.display(&output));
                let reads = self
                    .reads(
                        made,
                        on_disk,
                        derived.readdressed.address.references().clone(),
                    )
                    .await;
                if let Some((key, reads)) = reads {
                    let record = SourceReads {
                        reads,
                        output: output.clone(),
                    };
                    core.database
                        .write_blocking(move |write| {
                            write.record_source_reads(&[(key, record)], now_ms())
                        })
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
        let out = self.core.dir.display(
            drv.output(shikumi_action::OUTPUT)
                .expect("an action's derivation has its one output"),
        );
        let env = self.core.owned_env(action, &out);
        Running {
            unit: &self.names[unit],
            action,
            drv,
            warm: None,
            out,
            env,
        }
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
        }
    }

    /// keeps and publishes what a finished run left warm, beside the rest of the build. the task
    /// holds the build, which joins it before it returns.
    fn warm_later(self: &Arc<Self>, unit: usize, warm: crate::warm::WarmDir, name: StoreName) {
        let build = self.clone();
        self.warming
            .lock()
            .expect("no panic holds the build's warming")
            .spawn(async move {
                let owned = build
                    .core
                    .owned
                    .as_ref()
                    .expect("only the owned sandbox runs with warm state");
                let context = build.warm_context(owned, &build.names[unit]);
                build.core.finish(&context, warm, &name).await
            });
    }

    /// a fused pair's metadata unit, taking what its codegen unit's process released.
    async fn adopt(
        &self,
        made: Made<'_>,
        number: u64,
        dir: PathBuf,
        adds: &mpsc::Sender<Adding>,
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
            )
            .await?;
        let path = staged.address.path().clone();
        let on_disk = self.staging.located([&path], &self.core.dir).of(&path);
        let reads = self
            .reads(made, on_disk, staged.address.references().clone())
            .await;
        let output = self.queue(staged, action, drv, reads, adds).await;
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
    /// disk, if it's there.
    async fn reads(
        &self,
        made: Made<'_>,
        on_disk: PathBuf,
        references: std::collections::BTreeSet<StorePath>,
    ) -> Option<(Sha256, String)> {
        let key = made.key?;
        let (plan, action, unit) = (self.plan.clone(), made.action.clone(), made.unit);
        crate::blocking(move || {
            plan.source_reads_of(unit, &action, &on_disk, &references)
                .map(|reads| (key, reads))
        })
        .await
    }

    /// sends an owned output to the adder once the build's room has space for it, and returns
    /// its address.
    async fn queue(
        &self,
        staged: Staged,
        action: &Action,
        drv: &StoreDerivation,
        reads: Option<(Sha256, String)>,
        adds: &mpsc::Sender<Adding>,
    ) -> StorePath {
        let output = staged.address.path().clone();
        // an output larger than the whole room takes all of it, so it still goes alone.
        let bytes = u32::try_from(staged.nar_size).unwrap_or(u32::MAX);
        let room = self
            .room
            .clone()
            .acquire_many_owned(bytes.clamp(1, self.core.queued))
            .await
            .expect("the build's room is never closed");
        // the adder is gone only once the build failed, and that failure is the build's.
        let _ = adds
            .send(Adding {
                derivation: drv.path().clone(),
                family: action.family().clone(),
                staged,
                reads,
                room,
            })
            .await;
        output
    }
}

/// records and adds owned outputs as they come, a batch of everything waiting at a time: one
/// transaction recording their provenance and action entries, then one hold over their addresses
/// and one add of those that weren't valid. an output in the store stops being staged, and its
/// directory goes once no unit holding a slot leases it. returns the NAR bytes sent for each
/// address.
async fn add<T, P>(
    shared: &Build<T, P>,
    mut pending: mpsc::Receiver<Adding>,
) -> Result<HashMap<StorePath, u64>, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
{
    let (core, trace) = (&shared.core, &shared.trace);
    let mut sent = HashMap::new();
    let mut batch = Vec::new();
    while pending.recv_many(&mut batch, usize::MAX).await > 0 {
        // recorded before the daemon holds any of them, as every producer records its outputs.
        let records: Vec<OutputRecord> = batch
            .iter()
            .map(|adding| OutputRecord {
                path: adding.staged.address.path().clone(),
                facts: Facts {
                    provenance: Provenance::Asserted,
                    nar_hash: adding.staged.nar_hash,
                    redistribution: Redistribution::Allowed,
                    family: Some(adding.family.clone()),
                },
            })
            .collect();
        let entries: Vec<(StorePath, StorePath)> = batch
            .iter()
            .map(|adding| {
                (
                    adding.derivation.clone(),
                    adding.staged.address.path().clone(),
                )
            })
            .collect();
        let read: Vec<(Sha256, SourceReads)> = batch
            .iter_mut()
            .filter_map(|adding| {
                let (key, reads) = adding.reads.take()?;
                Some((
                    key,
                    SourceReads {
                        reads,
                        output: adding.staged.address.path().clone(),
                    },
                ))
            })
            .collect();
        let start = monotonic_ns();
        core.database
            .write_blocking(move |write| {
                write.record_outputs(&records)?;
                write.record_actions(&entries)?;
                write.record_source_reads(&read, now_ms())
            })
            .await?;
        trace.record(Step::State, None, start, monotonic_ns());
        let paths: Vec<StorePath> = batch
            .iter()
            .map(|adding| adding.staged.address.path().clone())
            .collect();
        let valid = trace
            .time_async(Step::Hold, None, core.store.hold(&shared.hold, &paths))
            .await?;
        let mut sources = Vec::new();
        let mut rooms = Vec::with_capacity(batch.len());
        for adding in batch.drain(..) {
            rooms.push(adding.room);
            let path = adding.staged.address.path().clone();
            if valid.contains(&path) || sent.contains_key(&path) {
                sent.entry(path).or_insert(0);
                continue;
            }
            sent.insert(path, adding.staged.nar_size);
            // streamed from the run directory, which the staging keeps until the store has it; the
            // daemon holds the bytes to the address they were hashed under.
            let written = adding.staged.written;
            sources.push(SourceNar {
                nar_size: adding.staged.nar_size,
                nar: shikumi_transport::produced(move |mut out| {
                    shikumi_derivation::dump_into(&written, &mut out)
                }),
                address: adding.staged.address,
            });
        }
        if !sources.is_empty() {
            trace
                .time_async(Step::OutputAdd, None, core.store.add_sources(sources))
                .await?;
        }
        // an output's share of the room goes back only once its directory has gone, unless a unit
        // holding a slot leases it, so the next output can't take the room while it's still there.
        retire(shared.staging.added(&paths)).await;
        drop(rooms);
    }
    Ok(sent)
}
