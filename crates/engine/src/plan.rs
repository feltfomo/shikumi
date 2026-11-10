//! what a backend gives the engine: its units, which units each one reads the output of, and a
//! way to make a unit's action once those outputs are known. a unit's inputs are content
//! addressed, so its action, and with it its derivation and identity, exist only once every input
//! has finished; that's what makes the schedule dataflow.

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

/// a backend's units and their actions.
pub trait Plan: Send + Sync + 'static {
    fn units(&self) -> &[Unit];

    /// the action of `unit`, given the output of each of its inputs in the order its `inputs`
    /// lists them.
    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String>;
}

/// a plan's units checked once: every input names a unit, and nothing waits on itself.
#[derive(Debug)]
pub(crate) struct Graph {
    pub(crate) dependents: Vec<Vec<usize>>,
    /// the units in an order where each comes after its inputs.
    pub(crate) order: Vec<usize>,
}

impl Graph {
    /// checks `units` and lays them out, in time linear in units plus edges.
    pub(crate) fn new(units: &[Unit]) -> Result<Self, EngineError> {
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
        Ok(Self { dependents, order })
    }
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
        let graph = Graph::new(&[unit("c", &[1]), unit("b", &[2]), unit("a", &[])]).unwrap();
        assert_eq!(graph.order, vec![2, 1, 0]);
        assert_eq!(graph.dependents, vec![vec![], vec![0], vec![1]]);
        let cycle = Graph::new(&[unit("a", &[1]), unit("b", &[0]), unit("c", &[])]);
        assert!(matches!(cycle, Err(EngineError::Plan(message)) if message.contains("a, b")));
        assert!(Graph::new(&[unit("a", &[7])]).is_err());
    }
}
