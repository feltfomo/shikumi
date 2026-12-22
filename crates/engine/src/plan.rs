//! what a backend gives the engine, each part at its method of [`Plan`]. a unit's inputs are
//! content addressed, so its action, and with it its derivation and identity, exist only once every
//! input has finished. that's what makes the schedule dataflow.

use std::collections::BTreeMap;
use std::fmt;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;

use shikumi_action::Action;
use shikumi_derivation::{Sha256, SourceAddress, StoreDerivation, StorePath};
use shikumi_transport::NarReader;

use crate::EngineError;

/// one unit of a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// the unit's name, for traces and messages. its action names its output.
    pub name: String,
    /// the units whose outputs this one reads, by their position in the plan.
    pub inputs: Vec<usize>,
}

/// two units the owned sandbox may run as one process. the codegen unit's program writes, part
/// way through, exactly the output the metadata unit's program would have. so the metadata unit is
/// done when that's written, and the process goes on to finish the codegen unit.
///
/// it's a promise about the two actions the backend makes, that each executor gives the metadata
/// unit the same bytes. the derivation executor always runs the two apart. a pair is found through
/// its source reads only as one, with the metadata unit's files the same in both outputs, so the
/// two outputs always come from one run of the program.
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
/// last run with the same key, and keeps what the run leaves. a derivation always starts it empty.
/// it's never one of the unit's declared inputs, so it never changes the unit's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warm {
    /// everything that makes one run's directory unusable for another, digested by the backend.
    /// two units with one key may seed each other.
    pub key: Sha256,
    /// where in the sandbox the program finds the directory. the owned sandbox binds it there,
    /// writable, for the run, inside a scratch directory of the run's own. under a derivation the
    /// program finds an empty directory there, which goes with its build.
    pub bound_at: PathBuf,
    /// the file, inside the directory, where a run that finished records what it read, in the
    /// backend's words. a run that left none, as one stopped part way through, left nothing worth
    /// keeping.
    pub reads: PathBuf,
    /// where its program leaves its work until the work is placed, if it works so. what a run left
    /// there is removed before any run is seeded from the directory, and kept for a run again that
    /// places it.
    pub work: Option<WarmWork>,
    /// the environment the program's own work sees, which a seed's recorded reads are checked
    /// against. it's what the sandbox gives the program, and what the program adds for the work it
    /// runs, such as a build script's variables for rustc.
    pub env: BTreeMap<String, String>,
}

/// the work a unit's program keeps in its warm directory until it's placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmWork {
    /// the path, inside the directory, it works in.
    pub path: PathBuf,
    /// the variable, set empty, that runs the program to place what its tool finished there,
    /// rather than run the tool. docs/architecture/memory-root.md, under "A filesystem that
    /// fills", says when the engine sets it.
    pub place: String,
}

/// a unit the engine writes rather than runs. it's a file naming what a program reading one of the
/// node's dependents needs beside it, so an action names only its direct inputs and the nodes of
/// those, never everything they reach.
///
/// the node's store path refers to every path it names. so a node's dependents' actions stand for
/// everything below them, and a derivation's build is given that whole closure. the owned sandbox
/// shows a program each input every node it reads names, through the nodes they name in turn, at
/// its named path, as it does an action's named inputs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Node {
    /// the file, in the backend's words, which the program reads. it names, by store path, each
    /// path the fields below name and no other. the engine checks that before it addresses the
    /// node, since a path the file names that the node doesn't refer to is outside its closure.
    pub text: String,
    /// the inputs a program reading the node sees at their named paths, by name.
    pub named: Vec<(String, StorePath)>,
    /// the nodes this one names, whose named inputs a program reading it sees too.
    pub nodes: Vec<StorePath>,
    /// the other paths it names, which a program reading it may read at their store paths.
    pub others: Vec<StorePath>,
}

impl Node {
    /// every path the node names, which are its references.
    pub fn references(&self) -> std::collections::BTreeSet<StorePath> {
        self.named
            .iter()
            .map(|(_, path)| path)
            .chain(&self.nodes)
            .chain(&self.others)
            .cloned()
            .collect()
    }
}

/// a path the plan's units read that no unit of it makes, such as a package's source. a build of
/// derivations puts each in the store before any unit runs. one in the owned sandbox shows its
/// units a source from its tree and a fetch from Shikumi's cache.
#[derive(Clone)]
pub enum Input {
    /// added by content, from the NAR `nar` gives, which has to be the one `address` was
    /// computed from, `nar_size` bytes long.
    ///
    /// with a `tree`, the owned sandbox shows its units the tree. the input goes to the store
    /// there only for what reads it from the store. that's a unit built as a derivation, or a
    /// placed program that names it.
    Added {
        address: SourceAddress,
        nar_size: u64,
        nar: Arc<dyn Fn() -> NarReader + Send + Sync>,
        tree: Option<Tree>,
    },
    /// a fixed-output derivation's output, such as a download, built when it's missing.
    Fetched(Box<StoreDerivation>),
}

/// the sources [`Plan::listed`] names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listed {
    /// the plan's inputs among them, by their places in [`Plan::inputs`]. each is an added one.
    pub inputs: Vec<usize>,
    /// the units whose outputs are among them, by their places in the plan.
    pub units: Vec<usize>,
}

/// [`Listed`] checked against its plan, with which units wait for its batch.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    pub(crate) inputs: Vec<usize>,
    pub(crate) units: Vec<usize>,
    /// by unit, whether it starts only once the batch has landed. that's one that compiles, and
    /// that no listed unit reads, however indirectly, since a listed unit waiting on it would never
    /// start.
    pub(crate) waits: Vec<bool>,
}

impl Listing {
    /// `listed` checked against the plan's `units` and its `inputs`, with `compiles` saying which
    /// units run a compiler. linear in units and edges.
    pub(crate) fn new(
        units: &[Unit],
        inputs: &[Input],
        listed: Listed,
        compiles: impl Fn(usize) -> bool,
    ) -> Result<Self, EngineError> {
        let Listed {
            inputs: mut listed_inputs,
            units: mut listed_units,
        } = listed;
        for listed in [&mut listed_inputs, &mut listed_units] {
            listed.sort_unstable();
            listed.dedup();
        }
        for &input in &listed_inputs {
            match inputs.get(input) {
                Some(Input::Added { .. }) => {}
                Some(Input::Fetched(drv)) => {
                    return Err(EngineError::Plan(format!(
                        "the plan lists {}, a fetch, among the sources its programs list; only an \
                         added input is one",
                        drv.path()
                    )));
                }
                None => {
                    return Err(EngineError::Plan(format!(
                        "the plan lists its input {input} among the sources its programs list, \
                         and it has {} inputs",
                        inputs.len()
                    )));
                }
            }
        }
        if let Some(&unit) = listed_units.iter().find(|&&unit| unit >= units.len()) {
            return Err(EngineError::Plan(format!(
                "the plan lists unit {unit}'s output among the sources its programs list, and it \
                 has {} units",
                units.len()
            )));
        }
        if listed_inputs.is_empty() && listed_units.is_empty() {
            return Ok(Self {
                waits: vec![false; units.len()],
                ..Self::default()
            });
        }
        let mut below = vec![false; units.len()];
        let mut stack = listed_units.clone();
        while let Some(unit) = stack.pop() {
            if !std::mem::replace(&mut below[unit], true) {
                stack.extend(&units[unit].inputs);
            }
        }
        let waits = (0..units.len())
            .map(|unit| !below[unit] && compiles(unit))
            .collect();
        Ok(Self {
            inputs: listed_inputs,
            units: listed_units,
            waits,
        })
    }

    /// whether the build has a batch to add before its first compile.
    pub(crate) fn batches(&self) -> bool {
        !self.inputs.is_empty() || !self.units.is_empty()
    }
}

/// a directory laid out as an added input's NAR, with whatever keeps it from changing or going.
/// it can only be made with that keeper, which every clone holds, so the directory stays as it
/// is for as long as anything that can show it lives. the keeper is a shared lock on the file
/// `lock`, which another process keeps it with too, as a worktree's ingest owner does while it
/// adds a tree a build handed it.
#[derive(Clone)]
pub struct Tree {
    path: PathBuf,
    lock: PathBuf,
    _kept: Arc<dyn std::any::Any + Send + Sync>,
}

impl Tree {
    /// the tree at `path`, which stays as it is while `kept`, a shared lock on `lock`, lives.
    pub fn new(path: PathBuf, kept: Arc<dyn std::any::Any + Send + Sync>, lock: PathBuf) -> Self {
        Self {
            path,
            lock,
            _kept: kept,
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// the file whose shared lock keeps the tree.
    pub fn lock(&self) -> &std::path::Path {
        &self.lock
    }
}

impl fmt::Debug for Tree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Tree").field(&self.path).finish()
    }
}

impl fmt::Debug for Input {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Added {
                address,
                nar_size,
                tree,
                ..
            } => f
                .debug_struct("Added")
                .field("address", address)
                .field("nar_size", nar_size)
                .field("tree", tree)
                .finish_non_exhaustive(),
            Self::Fetched(drv) => f.debug_tuple("Fetched").field(drv.path()).finish(),
        }
    }
}

/// a unit's tool's run as its program said it, all on the same clock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolRun {
    pub start_ns: u64,
    pub end_ns: u64,
    /// when each of the program's own steps around the tool ended, in the order it took them.
    pub steps: Vec<(shikumi_trace::SetupPart, u64)>,
    /// for a fused pair's run, from the program reading the tool's notice that the metadata is
    /// written to its saying the metadata is released, inside the tool's run.
    pub release: Option<(u64, u64)>,
    /// whether the tool exited with success.
    pub finished: bool,
}

/// a backend's units and their actions.
pub trait Plan: Send + Sync + 'static {
    fn units(&self) -> &[Unit];

    /// the paths the units read that none of them makes.
    fn inputs(&self) -> &[Input] {
        &[]
    }

    /// the store paths the plan's programs run from. a build keeps them open while it runs, and
    /// fails if one is gone. a plan that names none has its units' closures asked of the store.
    fn tools(&self) -> crate::Tools<'_> {
        crate::Tools::default()
    }

    /// the action of `unit`, given the output of each of its inputs in the order its `inputs`
    /// lists them.
    fn action(&self, unit: usize, inputs: &[StorePath]) -> Result<Action, String>;

    /// the node `unit` is, given the output of each of its inputs as [`Plan::action`] is. it's
    /// none for a unit that runs an action, which is every unit of a plan that has no nodes.
    fn node(&self, _unit: usize, _inputs: &[StorePath]) -> Result<Option<Node>, String> {
        Ok(None)
    }

    /// the units the owned sandbox may run as one process. checked once, with the units.
    fn pairs(&self) -> &[Pair] {
        &[]
    }

    /// how much work `unit` is beside the plan's other units, as the backend can guess it before
    /// the unit runs. a free build slot goes to the unit with the most of it on the costliest chain
    /// from it to the build's end. a backend that can't tell counts each unit as one.
    fn cost(&self, _unit: usize) -> NonZeroU32 {
        NonZeroU32::MIN
    }

    /// the warm state `unit` keeps, given its inputs' outputs, the action they made and the
    /// environment the sandbox gives its program, if it keeps any. it may read the inputs'
    /// outputs, from where `on_disk` says each is. an output the build made is in its run's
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

    /// when the tool a unit's program runs, such as a compiler, started and exited, and when each
    /// of the program's own steps around it ended, as monotonic-clock readings in nanoseconds, if
    /// `line`, one its program printed, is the line it says that in. the engine keeps that line
    /// out of what the program printed for the user and puts the run in the build's trace, where
    /// it splits the program's step into the tool's time and the program's own parts.
    fn tool_ran(&self, _line: &str) -> Option<ToolRun> {
        None
    }

    /// whether every unit's program takes a token from the owned sandbox's jobserver itself for
    /// each tool it runs, just before the tool starts, and gives it back once the tool exits, as
    /// a make job does for each child. the engine then starts the program without one, so the
    /// slot's setup and the program's own work around its tool hold no core.
    fn takes_tokens(&self) -> bool {
        false
    }

    /// the inputs of `unit`, by their places in the plan, whose outputs it runs at their store
    /// paths when it's run itself, such as the binaries an integration test starts.
    /// [`crate::ready_to_run`] makes them valid in the store first.
    fn runs(&self, _unit: usize) -> Vec<usize> {
        Vec::new()
    }

    /// the units whose outputs the build places outside the store and the cache, for a person to
    /// run or read there. what such an output names in the store has to be there once it's placed,
    /// so the worktree's generation roots it.
    fn placed(&self) -> &[usize] {
        &[]
    }

    /// the sources a program of the plan's may list, such as a build script reading its package's
    /// directory. the owned sandbox shows each at its store path, since only a store path lists as
    /// a derivation's does on every filesystem. so the build adds those the store lacks in one
    /// batch before any unit [`Plan::compiles`] starts. none for a plan whose programs list no
    /// source.
    fn listed(&self) -> Listed {
        Listed::default()
    }

    /// whether `unit`'s program runs a compiler. such a unit starts only once every source
    /// [`Plan::listed`] names is in the store. one that only copies or unpacks starts beside them.
    fn compiles(&self, _unit: usize) -> bool {
        true
    }

    /// whether a warm directory whose run read `reads` suits work given `env`. if not, the error
    /// is the variable whose value changed, for the warning that says it.
    fn suits(&self, _env: &BTreeMap<String, String>, _reads: &str) -> Result<(), String> {
        Ok(())
    }

    /// the key a unit's runs record what they read under, for a unit whose action exposes more
    /// source than its program reads, such as a package's whole source to one compile of it. it
    /// names everything in `action` but the source. none for a unit whose action is all it reads.
    ///
    /// a build that finds a run under this key whose reads [`Plan::source_reads_hold`] says still
    /// hold takes that run's output, as it would an index entry for the action itself.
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
    /// `output` on disk and the store paths the output refers to. it's none when that can't be
    /// said, or when the output depends on more than it read, so it can't stand for another action
    /// with the same reads. the engine calls it off the runtime's threads.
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

/// a plan's units checked once. every input names a unit, nothing waits on itself, and every pair
/// can run as one process.
#[derive(Debug)]
pub(crate) struct Graph {
    pub(crate) dependents: Vec<Vec<usize>>,
    /// the units in an order where each comes after its inputs.
    pub(crate) order: Vec<usize>,
    /// each unit's height, the summed [`Plan::cost`] of the units on the costliest chain of
    /// dependents from it to a unit nothing reads, itself included. a pair's units each take the
    /// taller of the two, since the pair asks for one build slot for both.
    /// docs/architecture/scheduling.md, under "Build slots go to the critical chain", says why a
    /// free slot goes by it.
    pub(crate) heights: Vec<u32>,
}

impl Graph {
    /// checks `units` and `pairs` and lays them out, each unit weighing what `cost` says, in time
    /// linear in units plus edges.
    pub(crate) fn new(
        units: &[Unit],
        pairs: &[Pair],
        cost: impl Fn(usize) -> NonZeroU32,
    ) -> Result<Self, EngineError> {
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
        let mut heights = vec![1u32; units.len()];
        for &unit in order.iter().rev() {
            let own = cost(unit).get();
            let below = dependents[unit].iter().map(|&d| heights[d]).max();
            heights[unit] = below.map_or(own, |below| below.saturating_add(own));
        }
        for pair in pairs {
            let taller = heights[pair.metadata].max(heights[pair.codegen]);
            heights[pair.metadata] = taller;
            heights[pair.codegen] = taller;
        }
        Ok(Self {
            dependents,
            order,
            heights,
        })
    }
}

/// checks that every pair can run as one process. a pair runs as one process started once the
/// metadata unit can start, so everything the codegen unit reads has to be there by then. its
/// inputs have to be among the metadata unit's. reading the metadata unit's own output would make
/// the codegen unit's action, and so the process's command, wait for the metadata the process is
/// still to write.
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
        let graph = Graph::new(
            &[unit("c", &[1]), unit("b", &[2]), unit("a", &[])],
            &[],
            |_| NonZeroU32::MIN,
        )
        .unwrap();
        assert_eq!(graph.order, vec![2, 1, 0]);
        assert_eq!(graph.dependents, vec![vec![], vec![0], vec![1]]);
        let cycle = Graph::new(
            &[unit("a", &[1]), unit("b", &[0]), unit("c", &[])],
            &[],
            |_| NonZeroU32::MIN,
        );
        assert!(matches!(cycle, Err(EngineError::Plan(message)) if message.contains("a, b")));
        assert!(Graph::new(&[unit("a", &[7])], &[], |_| NonZeroU32::MIN).is_err());
    }

    // with every unit costing one, a unit's height counts the units on the longest chain of
    // dependents from it, itself included. a pair's units both take the taller one's, since they
    // ask for one slot.
    #[test]
    fn a_unit_s_height_is_its_longest_chain_of_dependents() {
        // b and d read a, c reads b. nothing reads c or d.
        let units = [
            unit("a", &[]),
            unit("b", &[0]),
            unit("c", &[1]),
            unit("d", &[0]),
        ];
        assert_eq!(
            Graph::new(&units, &[], |_| NonZeroU32::MIN)
                .unwrap()
                .heights,
            [3, 2, 1, 1]
        );
        // m and g read a, r reads m. g, m's pair, is as tall as m.
        let paired = [
            unit("a", &[]),
            unit("m", &[0]),
            unit("g", &[0]),
            unit("r", &[1]),
        ];
        assert_eq!(
            Graph::new(&paired, &[pair(1, 2)], |_| NonZeroU32::MIN)
                .unwrap()
                .heights,
            [3, 2, 2, 1]
        );
    }

    // a costly unit nothing reads outranks a longer chain of cheap ones, and lifts what it reads.
    #[test]
    fn a_unit_s_height_sums_the_costs_on_its_costliest_chain() {
        // b and d read a, c reads b. d costs 5, the rest 1.
        let units = [
            unit("a", &[]),
            unit("b", &[0]),
            unit("c", &[1]),
            unit("d", &[0]),
        ];
        let costs = |u| NonZeroU32::new(if u == 3 { 5 } else { 1 }).unwrap();
        let graph = Graph::new(&units, &[], costs).unwrap();
        assert_eq!(graph.heights, [6, 2, 1, 5]);
    }

    // a chain whose costs pass u32's range saturates rather than wrapping to a short height.
    #[test]
    fn a_huge_sum_of_costs_saturates() {
        let chain = [unit("a", &[]), unit("b", &[0]), unit("c", &[1])];
        let costs = |u| {
            if u == 0 {
                NonZeroU32::MIN
            } else {
                NonZeroU32::MAX
            }
        };
        let huge = Graph::new(&chain, &[], costs).unwrap();
        assert_eq!(huge.heights, [u32::MAX, u32::MAX, u32::MAX]);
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
        assert!(Graph::new(&units, &[pair(2, 3)], |_| NonZeroU32::MIN).is_ok());
        let wider = Graph::new(&units, &[pair(2, 4)], |_| NonZeroU32::MIN);
        assert!(
            matches!(&wider, Err(EngineError::Plan(message)) if message.contains("reads other")),
            "a codegen unit reading outside its metadata unit's inputs was fused: {wider:?}"
        );
        let reads_m = Graph::new(&units, &[pair(2, 5)], |_| NonZeroU32::MIN);
        assert!(
            matches!(&reads_m, Err(EngineError::Plan(message)) if message.contains("reads the metadata unit's output")),
            "a codegen unit reading its own metadata unit was fused: {reads_m:?}"
        );
        assert!(Graph::new(&units, &[pair(2, 3), pair(2, 3)], |_| NonZeroU32::MIN).is_err());
        assert!(Graph::new(&units, &[pair(3, 3)], |_| NonZeroU32::MIN).is_err());
    }
}
