//! the dataflow schedule of one build.
//!
//! it has three parts. the walk finds what a build can reuse without running anything, a wave of
//! units whose inputs the action index already knows at a time, and reuses every unit whose output
//! is still valid and whose inputs are reused too. the run starts every other unit as a task of
//! its own once its own inputs have outputs, never by graph level: a unit the walk made from the
//! inputs it now has takes the walk's lookup, and any other looks itself up, since an input it
//! waited for may have given the bytes it had before. the adder takes the owned sandbox's outputs
//! to the store beside the run, within the build's room for waiting outputs, and what a finished
//! run left warm is kept and published beside both, so no unit waits for it. what each part costs
//! is in docs/explanation/architecture.md, under Scale.
//! a pair's two units in the owned sandbox are a case of the run, described with the executors in
//! docs/explanation/architecture.md, under Execution.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use shikumi_action::{Action, Family};
use shikumi_derivation::{StoreDerivation, StoreDir, StoreName, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_state::{Facts, OutputRecord, Provenance, Redistribution};
use shikumi_trace::{Outcome, Run, Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::{SourceNar, StoreTransport};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;

use crate::jobserver::Jobserver;
use crate::owned::{Handoff, Release, Running, Staged, Staging, retire};
use crate::plan::Graph;
use crate::{Built, Core, EngineError, Plan, Produced, Seeds};

/// an owned unit's output on its way to the store.
struct Adding {
    derivation: StorePath,
    family: Family,
    staged: Staged,
    /// the output's share of the build's room, given back once the store has it.
    room: OwnedSemaphorePermit,
}

/// a unit the walk made into its action and derivation and looked up, with the inputs it was made
/// from: a task given the same inputs takes this rather than making and looking it up again.
struct Walked {
    inputs: Vec<StorePath>,
    action: Action,
    drv: StoreDerivation,
    indexed: Option<StorePath>,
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
        file: String,
    },
}

/// what every task of one build shares.
struct Build<T: StoreTransport, P> {
    core: Arc<Core<T>>,
    plan: Arc<P>,
    /// each unit's name, checked once, as its spans and outcome name it.
    names: Arc<[UnitName]>,
    /// how many units read each unit's output directly.
    dependents: Arc<[usize]>,
    trace: Arc<Trace>,
    hold: Arc<T::Hold>,
    staging: Staging,
    /// a permit per byte of owned outputs the build may keep waiting for the store.
    room: Arc<Semaphore>,
    /// the owned sandbox's pool of tokens for this build, made with it and gone with it.
    jobserver: Option<Jobserver>,
    /// whether each unit is a pair's metadata unit, whose program run alone stops part way and
    /// leaves no warm state to keep.
    metadata: Arc<[bool]>,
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

/// the most owned outputs waiting for the adder at once, however small.
const ADDS: usize = 1024;

pub(crate) async fn build<T, P>(
    core: &Arc<Core<T>>,
    plan: Arc<P>,
    trace: &Arc<Trace>,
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
    let walked = walk(core, &plan, &names, &graph, trace).await?;
    let found: Vec<Option<StorePath>> = walked
        .iter()
        .map(|walked| walked.as_ref().and_then(|walked| walked.indexed.clone()))
        .collect();
    let hold = Arc::new(T::Hold::default());
    let named: Vec<StorePath> = {
        let mut named: Vec<StorePath> = found.iter().flatten().cloned().collect();
        named.sort();
        named.dedup();
        named
    };
    let valid = trace
        .time_async(Step::Hold, None, core.store.hold(&hold, &named))
        .await?;
    let mut done: Vec<Option<Produced>> = vec![None; units.len()];
    for &unit in &graph.order {
        if let Some(output) = &found[unit]
            && valid.contains(output)
            && units[unit]
                .inputs
                .iter()
                .all(|&input| done[input].is_some())
        {
            trace.unit(&names[unit], Outcome::Reused);
            done[unit] = Some(Produced {
                output: output.clone(),
                outcome: Outcome::Reused,
                sent: 0,
            });
        }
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
                    file: pair.file.clone(),
                });
            }
        }
    }
    // what's waiting is bounded by the room's bytes; the channel's own bound only caps how many
    // small outputs wait at once.
    let (adds, pending) = mpsc::channel(ADDS);
    let jobserver = match &core.owned {
        Some(owned) => Some(owned.pool().await.map_err(|source| EngineError::Io {
            path: std::path::PathBuf::from("the owned sandbox's jobserver"),
            source,
        })?),
        None => None,
    };
    let mut metadata = vec![false; units.len()];
    for pair in plan.pairs() {
        metadata[pair.metadata] = true;
    }
    let shared = Arc::new(Build {
        core: core.clone(),
        metadata: metadata.into(),
        warming: Mutex::new(JoinSet::new()),
        warnings: Mutex::new(Vec::new()),
        leftovers: match &core.owned {
            Some(owned) => crate::warm::Leftovers::new(&owned.warm),
            None => crate::warm::Leftovers::none(),
        },
        counts: crate::warm::Counts::default(),
        plan,
        names,
        dependents: graph.dependents.iter().map(Vec::len).collect(),
        trace: trace.clone(),
        hold,
        staging: Staging::default(),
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
    if let Some(owned) = &core.owned
        && let Err(error) = owned.warm.tidy().await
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
        ..
    } = Arc::into_inner(shared).expect("every task of the build has finished");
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
    Ok(Built {
        units: done,
        snapshots,
        warnings,
        seeds: Seeds {
            own: counts.own.into_inner(),
            own_copy: counts.own_copy.into_inner(),
            snapshot: counts.snapshot.into_inner(),
        },
        reused: counts.reused.into_inner(),
        hold: Arc::into_inner(hold).expect("every task that held paths has finished"),
    })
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
                            .and_then(|walked| walked.indexed.clone())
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
                        Ok((unit, inputs, action, drv))
                    })
                    .collect::<Result<Vec<_>, EngineError>>()
            })
            .await?
        };
        let drvs: Vec<StorePath> = made
            .iter()
            .map(|(_, _, _, drv)| drv.path().clone())
            .collect();
        let start = monotonic_ns();
        let mut indexed = core
            .database
            .read_blocking(move |read| read.actions(&drvs))
            .await?;
        trace.record(Step::State, None, start, monotonic_ns());
        wave.clear();
        for (unit, inputs, action, drv) in made {
            let output = indexed.remove(drv.path());
            if output.is_some() {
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
                indexed: output,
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
    mut done: Vec<Option<Produced>>,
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
                 done: &[Option<Produced>],
                 walked: &mut [Option<Walked>],
                 ends: &mut [Option<End>],
                 tasks: &mut JoinSet<_>| {
        let inputs: Vec<StorePath> = units[unit]
            .inputs
            .iter()
            .map(|&input| {
                done[input]
                    .as_ref()
                    .expect("a unit starts once its inputs are done")
                    .output
                    .clone()
            })
            .collect();
        // an input that gave other bytes than the index named makes this a different action.
        let walked = walked[unit].take().filter(|walked| walked.inputs == inputs);
        let (shared, adds) = (shared.clone(), adds.clone());
        let end = ends[unit].take();
        tasks.spawn(async move { (unit, shared.unit(unit, inputs, walked, end, adds).await) });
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
        let produced = match result {
            Ok(produced) => produced,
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
        shared.trace.unit(&shared.names[unit], produced.outcome);
        done[unit] = Some(produced);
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
        .map(|produced| produced.expect("every unit of a checked plan runs"))
        .collect())
}

impl<T, P> Build<T, P>
where
    T: StoreTransport + Send + Sync + 'static,
    P: Plan,
{
    /// one unit: its action and derivation, then the output the index names for it if the store
    /// still has it, and otherwise a run in the build's executor. `walked` is the walk's lookup
    /// of the unit from these same inputs, if it made one.
    async fn unit(
        self: Arc<Self>,
        unit: usize,
        inputs: Vec<StorePath>,
        walked: Option<Walked>,
        end: Option<End>,
        adds: mpsc::Sender<Adding>,
    ) -> Result<Produced, EngineError> {
        // the inputs' run directories stay while this unit may bind them, whatever it does.
        let inputs_held = self.staging.start(&inputs);
        let produced = self.clone().decide(unit, inputs, walked, end, adds).await;
        retire(self.staging.release(inputs_held)).await;
        produced
    }

    /// the unit's output, reused or run.
    async fn decide(
        self: Arc<Self>,
        unit: usize,
        inputs: Vec<StorePath>,
        walked: Option<Walked>,
        end: Option<End>,
        adds: mpsc::Sender<Adding>,
    ) -> Result<Produced, EngineError> {
        let core = &self.core;
        let name = &self.names[unit];
        let (action, drv, indexed) = match walked {
            Some(walked) => (walked.action, walked.drv, walked.indexed),
            None => {
                let (action, drv) =
                    derive(&*self.plan, name, &core.dir, unit, &inputs, &self.trace)?;
                let start = monotonic_ns();
                let path = drv.path().clone();
                let indexed = core
                    .database
                    .read_blocking(move |read| {
                        Ok(read.actions(std::slice::from_ref(&path))?.remove(&path))
                    })
                    .await?;
                self.trace
                    .record(Step::State, Some(name), start, monotonic_ns());
                (action, drv, indexed)
            }
        };
        if let Some(output) = indexed {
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
                return Ok(Produced {
                    output,
                    outcome: Outcome::Reused,
                    sent: 0,
                });
            }
            // the entry names an output the store has lost, so it says nothing about what the
            // unit gives now; forgotten, it leaves room for whatever this run records, which an
            // output recorded as built would otherwise keep from it.
            let lost = (drv.path().clone(), output);
            core.database
                .write_blocking(move |write| write.forget_actions(&[lost]))
                .await?;
        }
        let mut release = None;
        match end {
            Some(End::Metadata { wanted, handoff }) => {
                // a codegen unit that has stopped waiting runs alone, and says so below.
                let _ = wanted.send(true);
                match handoff.await {
                    Ok(Handoff::Released { number, dir }) => {
                        let adopted = self.adopt(unit, &action, &drv, number, dir, &adds).await;
                        if adopted.is_err() {
                            self.trace.unit(
                                name,
                                Outcome::Failed {
                                    executor: core.executor(),
                                },
                            );
                        }
                        return adopted;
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
                file,
            }) => {
                // a metadata unit that ended before saying, failing, runs nothing to fuse with.
                if wanted.await == Ok(true) {
                    release = Some(Release {
                        line,
                        file,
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
        let ran = self
            .execute(unit, &inputs, &action, &drv, &adds, release)
            .await;
        if ran.is_err() {
            self.trace.unit(
                name,
                Outcome::Failed {
                    executor: core.executor(),
                },
            );
        }
        ran
    }

    /// runs the unit in the build's executor; with `release`, as a fused pair's codegen unit.
    async fn execute(
        self: &Arc<Self>,
        unit: usize,
        inputs: &[StorePath],
        action: &Action,
        drv: &StoreDerivation,
        adds: &mpsc::Sender<Adding>,
        release: Option<Release>,
    ) -> Result<Produced, EngineError> {
        let core = &self.core;
        let name = &self.names[unit];
        match &core.owned {
            Some(owned) => {
                let fused = release.is_some();
                let mut running = self.running(unit, action, drv);
                // the backend may read the unit's inputs to say what its warm state is.
                let wanted = {
                    let (plan, inputs, action, env) = (
                        self.plan.clone(),
                        inputs.to_vec(),
                        action.clone(),
                        running.env.clone(),
                    );
                    let (staged, dir) = (self.staging.located(&inputs), core.dir.clone());
                    tokio::task::spawn_blocking(move || {
                        let on_disk = |path: &StorePath| {
                            staged
                                .get(path)
                                .cloned()
                                .unwrap_or_else(|| PathBuf::from(dir.display(path)))
                        };
                        plan.warm(unit, &inputs, &action, &env, &on_disk)
                    })
                    .await
                    .expect("a backend saying what a unit keeps warm doesn't panic")
                };
                let warm = match wanted {
                    Some(warm) => {
                        let context = self.warm_context(owned, name);
                        core.seed(&context, warm, !self.metadata[unit]).await
                    }
                    None => None,
                };
                running.warm = warm.as_ref();
                let ran = core
                    .run_owned(
                        owned,
                        &self.staging,
                        running,
                        release,
                        self.jobserver
                            .as_ref()
                            .expect("a build in the owned sandbox has its pool"),
                        &self.trace,
                    )
                    .await;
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
                let output = self.queue(staged, action, drv, adds).await;
                Ok(Produced {
                    output,
                    outcome: Outcome::Ran {
                        run: Run::OwnedSandbox { fused },
                        provenance: Provenance::Asserted,
                    },
                    sent: 0,
                })
            }
            None => {
                let (derived, ()) = core
                    .run_derivation(name, action, drv, &self.hold, &self.trace, |_, _| Ok(()))
                    .await?;
                let output = derived.readdressed.address.path().clone();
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
            dependents: self.dependents[unit],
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
        unit: usize,
        action: &Action,
        drv: &StoreDerivation,
        number: u64,
        dir: PathBuf,
        adds: &mpsc::Sender<Adding>,
    ) -> Result<Produced, EngineError> {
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
        let output = self.queue(staged, action, drv, adds).await;
        Ok(Produced {
            output,
            outcome: Outcome::Ran {
                run: Run::OwnedSandbox { fused: true },
                provenance: Provenance::Asserted,
            },
            sent: 0,
        })
    }

    /// sends an owned output to the adder once the build's room has space for it, and returns
    /// its address.
    async fn queue(
        &self,
        staged: Staged,
        action: &Action,
        drv: &StoreDerivation,
        adds: &mpsc::Sender<Adding>,
    ) -> StorePath {
        let output = staged.address.path().clone();
        // an output larger than the whole room takes all of it, so it still goes alone.
        let bytes = u32::try_from(staged.nar.bytes.len()).unwrap_or(u32::MAX);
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
                room,
            })
            .await;
        output
    }
}

/// records and adds owned outputs as they come, a batch of everything waiting at a time: one
/// transaction recording their provenance and action entries, then one hold over their addresses
/// and one add of those that weren't valid. an output in the store stops being staged, and its
/// directory goes once no running unit binds it. returns the NAR bytes sent for each address.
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
                    nar_hash: adding.staged.nar.hash,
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
        let start = monotonic_ns();
        core.database
            .write_blocking(move |write| {
                write.record_outputs(&records)?;
                write.record_actions(&entries)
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
        // each output's room is given back once the store has it, after the add below.
        let mut rooms = Vec::with_capacity(batch.len());
        for adding in batch.drain(..) {
            rooms.push(adding.room);
            let path = adding.staged.address.path().clone();
            if valid.contains(&path) || sent.contains_key(&path) {
                sent.entry(path).or_insert(0);
                continue;
            }
            sent.insert(path, adding.staged.nar.bytes.len() as u64);
            sources.push(SourceNar {
                nar_size: adding.staged.nar.bytes.len() as u64,
                nar: Box::new(std::io::Cursor::new(adding.staged.nar.bytes)),
                address: adding.staged.address,
            });
        }
        if !sources.is_empty() {
            trace
                .time_async(Step::OutputAdd, None, core.store.add_sources(sources))
                .await?;
        }
        drop(rooms);
        retire(shared.staging.added(&paths)).await;
    }
    Ok(sent)
}
