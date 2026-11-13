//! what a backend gives the engine: its units, which units each one reads the output of, a way to
//! make a unit's action once those outputs are known, the pairs of units the owned sandbox may run
//! as one process, the warm state a unit's program keeps between runs, and what a unit's runs read
//! of a source its action exposes more of than that. a unit's inputs are content addressed, so its
//! action, and with it its derivation and identity, exist only once every input has finished;
//! that's what makes the schedule dataflow.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_action::Action;
use shikumi_derivation::{Sha256, SourceAddress, StoreDerivation, StorePath};
use shikumi_transport::NarReader;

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
/// the derivation executor always runs the two apart. a pair is found through its source reads
/// only as one, with the metadata unit's files the same in both outputs, so the two outputs always
/// come from one run of the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub metadata: usize,
    pub codegen: usize,
    /// the line the codegen unit's program writes, whole, once the files are complete. the
    /// program never writes them again after it, since they're copied out while it runs on.
    pub line: String,
    /// the files, by their paths inside the codegen unit's output, that the metadata unit's
    /// output holds and nothing else, at the same paths inside it.
    pub files: Vec<String>,
}

/// a directory a unit's program keeps between runs, such as rustc's incremental session, which
/// changes how fast it runs. the owned sandbox seeds it at a fixed path in the sandbox from the
/// last run with the same key and keeps what the run leaves; a derivation always starts it empty.
/// it's never one of the unit's declared inputs, so it never changes the unit's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warm {
    /// everything that makes one run's directory unusable for another, digested by the backend:
    /// two units with one key may seed each other.
    pub key: Sha256,
    /// where the program finds the directory, inside the sandbox.
    pub at: PathBuf,
    /// the file, inside the directory, where a run that finished records what it read, in the
    /// backend's words; a run that left none, as one stopped part way through, left nothing worth
    /// keeping.
    pub reads: PathBuf,
    /// the environment the program's own work sees, which a seed's recorded reads are checked
    /// against: what the sandbox gives the program, and what the program adds for the work it
    /// runs, such as a build script's variables for rustc.
    pub env: BTreeMap<String, String>,
}

/// a path the plan's units read that no unit of it makes, such as a package's source, which a
/// build puts in the store when the store lacks it.
#[derive(Clone)]
pub enum Input {
    /// added by content, from the NAR `nar` gives, which has to be the one `address` was
    /// computed from, `nar_size` bytes long.
    Added {
        address: SourceAddress,
        nar_size: u64,
        nar: Arc<dyn Fn() -> NarReader + Send + Sync>,
    },
    /// a fixed-output derivation's output, such as a download, built when it's missing.
    Fetched(Box<StoreDerivation>),
}

impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added {
                address, nar_size, ..
            } => f
                .debug_struct("Added")
                .field("address", address)
                .field("nar_size", nar_size)
                .finish_non_exhaustive(),
            Self::Fetched(drv) => f.debug_tuple("Fetched").field(drv.path()).finish(),
        }
    }
}

/// a backend's units and their actions.
pub trait Plan: Send + Sync + 'static {
    fn units(&self) -> &[Unit];

    /// the paths the units read that none of them makes. a build holds them with what it reuses
    /// and adds or builds the ones the store lacks before any unit runs.
    fn inputs(&self) -> &[Input] {
        &[]
    }

    /// the action of `unit`, given the output of each of its inputs in the order its `inputs`
    /// lists them.
    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String>;

    /// the units the owned sandbox may run as one process. checked once, with the units.
    fn pairs(&self) -> &[Pair] {
        &[]
    }

    /// the warm state `unit` keeps, given its inputs' outputs, the action they made and the
    /// environment the sandbox gives its program, if it keeps any. it may read the inputs'
    /// outputs, from where `on_disk` says each is: an output the build made is in its run's
    /// directory until the store has it. the engine calls it off the runtime's threads.
    fn warm(
        &self,
        _unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
        _env: &BTreeMap<String, String>,
        _on_disk: &dyn Fn(&StorePath) -> std::path::PathBuf,
    ) -> Option<Warm> {
        None
    }

    /// whether a warm directory whose run read `reads` suits work given `env`, and if not, why:
    /// the variable whose value changed, for the warning that says it.
    fn suits(&self, _env: &BTreeMap<String, String>, _reads: &str) -> Result<(), String> {
        Ok(())
    }

    /// for a unit whose action exposes more source than its program reads, such as a package's
    /// whole source to one compile of it: the key its runs record what they read under, which
    /// names everything in `action` but the source. a build that finds a run under this key whose
    /// reads [`Plan::source_reads_hold`] says still hold takes that run's output, as it would an
    /// index entry for the action itself. none for a unit whose action is all it reads.
    fn source_reads_key(
        &self,
        _unit: usize,
        _inputs: &[StorePath],
        _action: &Action,
    ) -> Option<Sha256> {
        None
    }

    /// whether a run of `unit` that recorded `reads` read exactly what this build gives it.
    fn source_reads_hold(&self, _unit: usize, _reads: &str) -> bool {
        false
    }

    /// what a run of `unit` read of its source, in the backend's words, from its output at
    /// `output` on disk and the store paths the output refers to; none when that can't be said,
    /// or when the output depends on more than it read, so it can't stand for another action with
    /// the same reads. the engine calls it off the runtime's threads.
    fn source_reads_of(
        &self,
        _unit: usize,
        _action: &Action,
        _output: &std::path::Path,
        _references: &std::collections::BTreeSet<StorePath>,
    ) -> Option<String> {
        None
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
            files: vec!["lib.rmeta".to_owned()],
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
