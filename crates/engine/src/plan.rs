//! what a backend gives the engine: its units, which units each one reads the output of, a way to
//! make a unit's action once those outputs are known, and the pairs of units the owned sandbox may
//! run as one process. a unit's inputs are content addressed, so its action, and with it its
//! derivation and identity, exist only once every input has finished; that's what makes the
//! schedule dataflow.

use shikumi_action::Action;
use shikumi_derivation::StorePath;

use crate::EngineError;

/// one unit of a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// the unit's name, for traces and messages; its action names its output.
    pub name: String,
    /// the units whose outputs this one reads, by their position in the plan.
    pub inputs: Vec<usize>,
}

/// two units the owned sandbox may run as one process: the codegen unit's program writes, part
/// way through, exactly the output the metadata unit's program would have, so the metadata unit is
/// done when that's written and the process goes on to finish the codegen unit. it's a promise
/// about the two actions the backend makes: each executor gives the metadata unit the same bytes.
/// the derivation executor always runs the two apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub metadata: usize,
    pub codegen: usize,
    /// the line the codegen unit's program writes, whole, once the file is complete. the program
    /// never writes the file again after it, since the file is copied out while it runs on.
    pub line: String,
    /// the file, by its path inside the codegen unit's output, that the metadata unit's output
    /// holds alone, at the same path inside it.
    pub file: String,
}

/// a backend's units and their actions.
pub trait Plan: Send + Sync + 'static {
    fn units(&self) -> &[Unit];

    /// the action of `unit`, given the output of each of its inputs in the order its `inputs`
    /// lists them.
    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String>;

    /// the units the owned sandbox may run as one process. checked once, with the units.
    fn pairs(&self) -> &[Pair] {
        &[]
    }
}

/// a plan's units checked once: every input names a unit, nothing waits on itself, and every pair
/// can run as one process.
#[derive(Debug)]
pub(crate) struct Graph {
    pub(crate) dependents: Vec<Vec<usize>>,
    /// the units in an order where each comes after its inputs.
    pub(crate) order: Vec<usize>,
}

impl Graph {
    /// checks `units` and `pairs` and lays them out, in time linear in units plus edges.
    pub(crate) fn new(units: &[Unit], pairs: &[Pair]) -> Result<Self, EngineError> {
        let mut dependents = vec![Vec::new(); units.len()];
        let mut waiting = Vec::with_capacity(units.len());
        for (index, unit) in units.iter().enumerate() {
            for &input in &unit.inputs {
                if input >= units.len() {
                    return Err(EngineError::Plan(format!(
                        "unit {} reads unit {input}, and the plan has {} units",
                        unit.name,
                        units.len()
                    )));
                }
                dependents[input].push(index);
            }
            waiting.push(unit.inputs.len());
        }
        let mut order: Vec<usize> = (0..units.len()).filter(|&u| waiting[u] == 0).collect();
        let mut next = 0;
        while let Some(&unit) = order.get(next) {
            next += 1;
            for &dependent in &dependents[unit] {
                waiting[dependent] -= 1;
                if waiting[dependent] == 0 {
                    order.push(dependent);
                }
            }
        }
        if order.len() < units.len() {
            let stuck: Vec<&str> = (0..units.len())
                .filter(|&u| waiting[u] > 0)
                .map(|u| units[u].name.as_str())
                .collect();
            return Err(EngineError::Plan(format!(
                "these units wait on each other in a cycle: {}",
                stuck.join(", ")
            )));
        }
        check_pairs(units, pairs)?;
        Ok(Self { dependents, order })
    }
}

/// checks that every pair can run as one process. a pair runs as one process started once the metadata unit can
/// start, so everything the codegen unit reads has to be there by then: its inputs are among the
/// metadata unit's. reading the metadata unit's own output would make the codegen unit's action,
/// and so the process's command, wait for the metadata the process is still to write.
fn check_pairs(units: &[Unit], pairs: &[Pair]) -> Result<(), EngineError> {
    let mut paired = vec![false; units.len()];
    // the metadata unit's inputs, marked while its pair is checked and cleared after, so each
    // pair costs what its units read rather than their product.
    let mut read = vec![false; units.len()];
    for pair in pairs {
        let name = |unit: usize| units.get(unit).map_or("?", |unit| unit.name.as_str());
        let refuse = |why: &str| {
            Err(EngineError::Plan(format!(
                "units {} and {} can't run as one process: {why}",
                name(pair.metadata),
                name(pair.codegen)
            )))
        };
        if pair.metadata >= units.len() || pair.codegen >= units.len() {
            return refuse("the plan has no such unit");
        }
        if pair.metadata == pair.codegen {
            return refuse("a unit can't pair with itself");
        }
        if paired[pair.metadata] || paired[pair.codegen] {
            return refuse("a unit is in another pair already");
        }
        let (metadata, codegen) = (&units[pair.metadata], &units[pair.codegen]);
        if codegen.inputs.contains(&pair.metadata) {
            return refuse("the codegen unit reads the metadata unit's output");
        }
        for &input in &metadata.inputs {
            read[input] = true;
        }
        let outside = codegen.inputs.iter().find(|&&input| !read[input]).copied();
        for &input in &metadata.inputs {
            read[input] = false;
        }
        if let Some(outside) = outside {
            return refuse(&format!(
                "the codegen unit reads {}, which the metadata unit doesn't",
                name(outside)
            ));
        }
        paired[pair.metadata] = true;
        paired[pair.codegen] = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str, inputs: &[usize]) -> Unit {
        Unit {
            name: name.to_owned(),
            inputs: inputs.to_vec(),
        }
    }

    #[test]
    fn units_come_after_their_inputs_and_a_cycle_is_refused() {
        let graph = Graph::new(&[unit("c", &[1]), unit("b", &[2]), unit("a", &[])], &[]).unwrap();
        assert_eq!(graph.order, vec![2, 1, 0]);
        assert_eq!(graph.dependents, vec![vec![], vec![0], vec![1]]);
        let cycle = Graph::new(&[unit("a", &[1]), unit("b", &[0]), unit("c", &[])], &[]);
        assert!(matches!(cycle, Err(EngineError::Plan(message)) if message.contains("a, b")));
        assert!(Graph::new(&[unit("a", &[7])], &[]).is_err());
    }

    fn pair(metadata: usize, codegen: usize) -> Pair {
        Pair {
            metadata,
            codegen,
            line: "released".to_owned(),
            file: "lib.rmeta".to_owned(),
        }
    }

    // a pair starts as one process once its metadata unit can start, so a codegen unit reading
    // anything that may not be done by then, its own metadata unit included, can't be fused.
    #[test]
    fn a_pair_whose_codegen_unit_reads_more_than_its_metadata_unit_is_refused() {
        let units = [
            unit("dep", &[]),
            unit("other", &[]),
            unit("m", &[0]),
            unit("c", &[0]),
            unit("c-wider", &[0, 1]),
            unit("c-reads-m", &[0, 2]),
        ];
        assert!(Graph::new(&units, &[pair(2, 3)]).is_ok());
        let wider = Graph::new(&units, &[pair(2, 4)]);
        assert!(
            matches!(&wider, Err(EngineError::Plan(message)) if message.contains("reads other")),
            "a codegen unit reading outside its metadata unit's inputs was fused: {wider:?}"
        );
        let reads_m = Graph::new(&units, &[pair(2, 5)]);
        assert!(
            matches!(&reads_m, Err(EngineError::Plan(message)) if message.contains("reads the metadata unit's output")),
            "a codegen unit reading its own metadata unit was fused: {reads_m:?}"
        );
        assert!(Graph::new(&units, &[pair(2, 3), pair(2, 3)]).is_err());
        assert!(Graph::new(&units, &[pair(3, 3)]).is_err());
    }
}
