//! one derivation per unit as an executor: the action's derivation is added and built by the
//! daemon in its sandbox, and its output re-addressed by content. the output is built unless one
//! of the unit's inputs is asserted, or the build found one through the source-reads index, since
//! a build from unconfirmed bytes is only as good as they are.
//!
//! everything a unit's build records goes in one write, after one path-info query: its output's
//! record, its address's, and the action index's entry for its derivation.

use std::collections::BTreeSet;

use shikumi_action::{Action, OUTPUT, output};
use shikumi_derivation::{StoreDerivation, StorePath};
use shikumi_outputs::{Readdressed, readdress_with};
use shikumi_state::{Facts, OutputRecord, Provenance, Redistribution, StateError, Write};
use shikumi_trace::{Step, Trace, UnitName};
use shikumi_transport::{BuildTarget, StoreTransport, Told};

use crate::{Core, EngineError};

/// what one derivation build gave: the output the daemon registered, its record, and its
/// content-addressed form.
#[derive(Debug)]
pub(crate) struct Derived {
    pub(crate) built: OutputRecord,
    pub(crate) readdressed: Readdressed,
}

/// what one derivation build is of: a unit's action and its derivation, and whether an input
/// rests on an output a source-reads hit gave the build, which stands for an action no sandbox
/// ran and so makes the output asserted whatever the inputs' records say.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Deriving<'a> {
    pub(crate) unit: &'a UnitName,
    pub(crate) action: &'a Action,
    pub(crate) drv: &'a StoreDerivation,
    pub(crate) rests: bool,
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// builds `deriving`'s derivation, records its output and the action's entry, and
    /// re-addresses it into `hold`. `within` runs in the same write, after the output's record
    /// and before the address carries one, as confirmation needs to compare what was asserted
    /// with what was built; what it returns comes back beside the build.
    pub(crate) async fn run_derivation<R: Send + 'static>(
        &self,
        deriving: Deriving<'_>,
        hold: &T::Hold,
        trace: &Trace,
        within: impl FnOnce(&Write<'_>, &OutputRecord) -> Result<R, StateError> + Send + 'static,
    ) -> Result<(Derived, R), EngineError> {
        let Deriving {
            unit,
            action,
            drv,
            rests,
        } = deriving;
        let name = Some(unit);
        // held before they exist: the `.drv` between its add and its build, and the output between
        // its build and the read below, may each be on a connection or in a process that has
        // ended by the time the next step runs, and only this hold keeps them from a collection.
        let produced = [
            drv.path().clone(),
            drv.output(OUTPUT)
                .expect("an action's derivation has its one output")
                .clone(),
        ];
        trace
            .time_async(Step::Hold, name, self.store.hold(hold, &produced))
            .await?;
        trace
            .time_async(Step::DrvWrite, name, self.store.add_derivations(&[drv]))
            .await?;
        let target = BuildTarget {
            derivation: drv.path().clone(),
            outputs: BTreeSet::from([output().clone()]),
        };
        let mut reported = trace
            .time_async(
                Step::Build,
                name,
                self.store.build(
                    std::slice::from_ref(&target),
                    // a daemon on another machine builds on that machine's cores, which these
                    // aren't, so it's told nothing and its own settings decide.
                    self.store.local().then_some(Told {
                        cores: self.cores,
                        options: self.options,
                    }),
                ),
            )
            .await?;
        let output = reported
            .pop()
            .and_then(|mut outputs| outputs.remove(OUTPUT))
            .ok_or_else(|| EngineError::Unit {
                unit: unit.to_string(),
                detail: format!("the daemon reported no output for {}", drv.path()),
            })?;
        let inputs: Vec<StorePath> = action.inputs().iter().cloned().collect();
        let family = action.family().clone();
        let derivation = drv.path().clone();
        let (mut readdressed, (built, within)) = trace
            .time_async(Step::Readdress, name, async {
                let infos = self
                    .store
                    .query_path_info(std::slice::from_ref(&output))
                    .await?;
                let nar_hash = infos[0].nar_hash;
                let recorded = readdress_with(
                    self.store.as_ref(),
                    &self.dir,
                    &self.database,
                    infos,
                    hold,
                    move |write, addresses| {
                        let built = record_built(write, output, nar_hash, family, &inputs, rests)?;
                        let within = within(write, &built)?;
                        write.record_actions(&[(derivation, addresses[0].path().clone())])?;
                        Ok((built, within))
                    },
                )
                .await?;
                Ok::<_, EngineError>(recorded)
            })
            .await?;
        let readdressed = readdressed.pop().expect("one output in, one out");
        self.closures.insert(
            readdressed.address.path().clone(),
            readdressed.address.references(),
        );
        Ok((Derived { built, readdressed }, within))
    }
}

/// records a derivation's output as its producer does: built in the action's family, unless an
/// input is asserted or `rests` on a source-reads hit. an input with no record, such as a
/// toolchain, was never Shikumi's to vouch for and doesn't make it asserted.
fn record_built(
    write: &Write<'_>,
    output: StorePath,
    nar_hash: shikumi_derivation::Sha256,
    family: shikumi_state::Family,
    inputs: &[StorePath],
    rests: bool,
) -> Result<OutputRecord, StateError> {
    let asserted = rests
        || write
            .outputs(inputs)?
            .values()
            .any(|input| input.facts.provenance == Provenance::Asserted);
    let record = OutputRecord {
        path: output,
        facts: Facts {
            provenance: if asserted {
                Provenance::Asserted
            } else {
                Provenance::Built
            },
            nar_hash,
            redistribution: Redistribution::Allowed,
            family: Some(family),
        },
    };
    write.record_outputs(std::slice::from_ref(&record))?;
    Ok(record)
}
