//! what a unit's output runs, made valid in the store before it runs.

use shikumi_derivation::StorePath;

use crate::{EngineError, Plan};

/// makes valid in the store each binary `unit`'s output runs at its store path, before it runs.
/// an integration test starts the binary `CARGO_BIN_EXE_<name>` names at that path. an owned
/// build homes a fresh output in Shikumi's cache, never at its store path, so the path names
/// nothing until it's published from its copy. `outputs` are the build's, by unit. `hold` keeps
/// what's published while the caller runs the unit. a binary the store has is left as it is, so
/// this costs a test run once per binary's bytes, and never costs a build. returns what it added.
pub async fn ready_to_run<T: shikumi_transport::StoreTransport + Send + Sync + 'static, P: Plan>(
    engine: &crate::Engine<T>,
    plan: &P,
    unit: usize,
    outputs: &[StorePath],
    hold: &T::Hold,
) -> Result<Vec<StorePath>, EngineError> {
    let wanted = plan
        .runs(unit)
        .into_iter()
        .map(|input| outputs[input].clone())
        .collect();
    let core = &engine.core;
    let (added, missing) = shikumi_cache::publish(
        &*core.store,
        (&core.database, &core.cache.dir, &core.dir),
        hold,
        wanted,
    )
    .await?;
    if !missing.is_empty() {
        return Err(EngineError::Unrunnable {
            unit: plan.units()[unit].name.clone(),
            missing,
        });
    }
    Ok(added)
}
