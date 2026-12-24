//! confirmation. an asserted output becomes built when a sandboxed derivation of the action that
//! produced it, in its own output family, gives the bytes its record holds. a build in another
//! family is refused before anything is built, since it couldn't vouch for the output whatever it
//! gave. a build that gives other bytes leaves the output asserted, and the action index then
//! names the built output instead.

use std::sync::Arc;

use shikumi_derivation::StorePath;
use shikumi_state::{Confirmation, Provenance};
use shikumi_trace::{Chain, Resource, Step, Trace, UnitName};
use shikumi_transport::StoreTransport;

use crate::{Core, EngineError};

pub(crate) async fn confirm<T: StoreTransport + Send + Sync + 'static>(
    engine: &Core<T>,
    asserted: &StorePath,
    action: &shikumi_action::Action,
    inputs: &[crate::Input],
    trace: &Arc<Trace>,
    mut chain: Chain,
) -> Result<(Confirmation, T::Hold), EngineError> {
    let started = engine
        .started
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let family = action.family().clone();
    let path = asserted.clone();
    let record = engine
        .cache
        .database
        .read_blocking(move |read| Ok(read.outputs(std::slice::from_ref(&path))?.remove(&path)))
        .await?;
    match record {
        None => return Ok((Confirmation::Unrecorded, T::Hold::default())),
        Some(record)
            if record.facts.provenance == Provenance::Asserted
                && !record.facts.confirmable_by(Some(&family)) =>
        {
            return Ok((
                Confirmation::OtherFamily {
                    recorded: record.facts.family,
                },
                T::Hold::default(),
            ));
        }
        Some(_) => {}
    }
    let unit = UnitName::new(action.name().as_str())
        .map_err(|error| EngineError::Plan(error.to_string()))?;
    let drv = {
        let (action, dir) = (action.clone(), engine.dir.clone());
        trace
            .time_step(
                &mut chain,
                Step::DrvSynthesis,
                Some(&unit),
                shikumi_parallel::run(move || action.derivation(&dir)),
            )
            .await?
    };
    // the daemon builds from what the store has, so each input source the store lacks goes there
    // first, from Shikumi's cache or from where its plan has it. the daemon refuses a derivation
    // whose sources it lacks without naming them, so one nothing has is named here.
    let hold = T::Hold::default();
    let sources: Vec<StorePath> = drv.input_sources().iter().cloned().collect();
    let shikumi_cache::Published {
        added: published,
        missing,
    } = trace
        .time_step(
            &mut chain,
            Step::OutputAdd,
            Some(&unit),
            shikumi_cache::publish(&*engine.store, (&engine.cache, &engine.dir), &hold, sources),
        )
        .await?;
    crate::added(trace, &engine.dir, &published);
    let (added, missing) = crate::inputs::add_wanted(
        &*engine.store,
        inputs,
        missing,
        &hold,
        crate::Steps::new(trace, &mut chain),
    )
    .await?;
    crate::added(trace, &engine.dir, &added);
    if !missing.is_empty() {
        return Err(EngineError::Unadded {
            unit: unit.to_string(),
            missing,
        });
    }
    let asserted = asserted.clone();
    // a confirmation's build runs beside whatever else runs on the engine, so it counts as a
    // unit does. it takes room for its work around the build, and a build slot for the build
    // itself. on an engine whose owned sandbox shares a pool of the machine's cores, it also takes
    // the tokens for the cores the derivation is told, while it's told any. it's one claim,
    // ordered among the engine's builds by when it started.
    let priority = crate::queue::Priority {
        build: started,
        stage: crate::queue::Stage::Starting,
        height: 1,
        unit: 0,
    };
    trace.height(&unit, priority.height);
    let _room = crate::queue::Claim {
        queue: &engine.units,
        priority,
    }
    .take(
        Resource::UnitWork,
        &mut chain,
        crate::queue::Holder { trace, unit: &unit },
    )
    .await;
    let pool = match &engine.owned {
        Some(owned) if engine.store.local() => Some(owned.pool()?),
        _ => None,
    };
    let listed = listed_by_nodes(engine, action).await?;
    let (derived, answer) = engine
        .run_derivation(
            crate::derive::Deriving {
                unit: &unit,
                action,
                drv: &drv,
                rests: false,
                build_slot: crate::queue::Claim {
                    queue: &engine.slots,
                    priority,
                },
                place: None,
                tokens: pool
                    .as_deref()
                    .map(|pool| (pool, engine.cores.get() as usize)),
                listed,
                again: true,
            },
            &hold,
            trace,
            &mut chain,
            move |write, built| {
                // a build that can't vouch for its own output vouches for no other.
                if built.facts.provenance != Provenance::Built {
                    return Ok(None);
                }
                Ok(Some(
                    write
                        .confirm(&family, &[(asserted, built.facts.nar_hash)])?
                        .remove(0),
                ))
            },
        )
        .await?;
    let answer = answer.unwrap_or_else(|| Confirmation::Unvouched {
        why: derived.unvouched.map_or_else(
            || "something it was built from isn't confirmed itself".to_owned(),
            |why| why.to_string(),
        ),
    });
    Ok((answer, hold))
}

/// every recorded output reached from `action`'s inputs through paths nothing recorded, such as the
/// nodes it reads and the nodes those name. a node says nothing of itself in the store, so a
/// toolchain is walked too, one batched query a level of what it refers to. a confirmation is no
/// part of a build a person waits for.
async fn listed_by_nodes<T: StoreTransport + Send + Sync + 'static>(
    engine: &Core<T>,
    action: &shikumi_action::Action,
) -> Result<Vec<StorePath>, EngineError> {
    let mut seen = action.inputs().clone();
    let mut level: Vec<StorePath> = seen.iter().cloned().collect();
    let mut listed = Vec::new();
    while !level.is_empty() {
        let (recorded, unrecorded): (Vec<StorePath>, Vec<StorePath>) = engine
            .cache
            .database
            .read_blocking(move |read| {
                let known = read.outputs(&level)?;
                Ok(level.into_iter().partition(|path| known.contains_key(path)))
            })
            .await?;
        listed.extend(recorded);
        level = engine
            .store
            .query_path_info(&unrecorded)
            .await?
            .into_iter()
            .flat_map(|info| info.references)
            .filter(|path| seen.insert(path.clone()))
            .collect();
    }
    Ok(listed)
}
