//! confirmation: an asserted output becomes built when a sandboxed derivation of the action that
//! produced it, in its own output family, gives the bytes its record holds. a build in another
//! family is refused before anything is built, since it couldn't vouch for the output whatever it
//! gave; a build that gives other bytes leaves the output asserted, and the action index then
//! names the built output instead.

use std::sync::Arc;

use shikumi_action::Action;
use shikumi_derivation::StorePath;
use shikumi_state::{Confirmation, Provenance};
use shikumi_trace::{Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::StoreTransport;

use crate::{Core, EngineError};

pub(crate) async fn confirm<T: StoreTransport + Send + Sync + 'static>(
    engine: &Core<T>,
    asserted: &StorePath,
    action: &Action,
    trace: &Arc<Trace>,
) -> Result<(Confirmation, T::Hold), EngineError> {
    let family = action.family().clone();
    let path = asserted.clone();
    let record = engine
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
        let start = monotonic_ns();
        let drv = shikumi_parallel::run(move || action.derivation(&dir)).await?;
        trace.record(Step::DrvSynthesis, Some(&unit), start, monotonic_ns());
        drv
    };
    let hold = T::Hold::default();
    let asserted = asserted.clone();
    // a confirmation's build runs beside whatever else runs on the engine, so it counts as a
    // unit does: a build slot, and on an engine whose owned sandbox shares a pool of the
    // machine's cores, the tokens for the cores the derivation is told, while it's told any.
    let _slot = engine
        .slots
        .acquire()
        .await
        .expect("the build-slot semaphore is never closed");
    let pool = match &engine.owned {
        Some(owned) if engine.store.local() => Some(owned.pool()?),
        _ => None,
    };
    let _tokens = match &pool {
        Some(pool) => Some(pool.take_many(engine.cores.get() as usize).await.map_err(
            |source| EngineError::Io {
                path: pool.path().to_owned(),
                source,
            },
        )?),
        None => None,
    };
    let (_, answer) = engine
        .run_derivation(
            crate::derive::Deriving {
                unit: &unit,
                action,
                drv: &drv,
                rests: false,
            },
            &hold,
            trace,
            move |write, built| {
                Ok(write
                    .confirm(&family, &[(asserted, built.facts.nar_hash)])?
                    .remove(0))
            },
        )
        .await?;
    Ok((answer, hold))
}
