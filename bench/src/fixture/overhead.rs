//! the overhead fixture: units whose builders write their output, print lines where they're
//! asked to, and do nothing else, so a measurement
//! of them is the floor cost an executor adds per unit. the graph is plain JSON rather than a Nix
//! expression or a Cargo workspace, so no executor gets a format it alone reads natively. each one
//! translates it into its own unit of work.

use std::collections::HashSet;
use std::num::{NonZeroU32, NonZeroU64};

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};

use shikumi_contract::{ContractError, Identifier, Sha256, contract_version};

shikumi_closed::closed_set! {
    #[derive(Serialize, Deserialize, JsonSchema, clap::ValueEnum)]
    #[serde(rename_all = "kebab-case")]
    pub enum Shape {
        /// independent units with no inputs, for throughput.
        Wide,
        /// each unit takes the one before it as its only input, for latency.
        Chain,
        /// each unit takes the units 1, 2, 4, 8 and so on before it, so it reaches every earlier
        /// unit through a few direct inputs, as a crate reaches the libraries below it. it's for
        /// a unit's cost against its reach.
        FanIn,
    }
}

impl Shape {
    /// the longest dependency chain in a graph of this shape, in edges.
    pub fn depth(self, units: NonZeroU32) -> u32 {
        match self {
            Self::Wide => 0,
            Self::Chain | Self::FanIn => units.get() - 1,
        }
    }

    /// the units the unit at `index` takes as inputs, earliest first. it's the one definition of
    /// each shape's edges, which generating a graph writes and reading one checks.
    pub fn inputs(self, index: usize) -> Vec<usize> {
        match self {
            Self::Wide => Vec::new(),
            Self::Chain => index.checked_sub(1).into_iter().collect(),
            Self::FanIn => {
                let mut inputs: Vec<usize> =
                    std::iter::successors(Some(1usize), |step| step.checked_mul(2))
                        .map_while(|step| index.checked_sub(step))
                        .collect();
                inputs.reverse();
                inputs
            }
        }
    }
}

/// what a unit's builder does, which is also how its output's bytes are made. an executor must not
/// add a setup environment, such as nixpkgs' stdenv, whose own cost would hide the floor being
/// measured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Action {
    /// create an empty output and nothing else.
    EmptyOutput,
    /// create an output file of `bytes` bytes. it's the unit's own program, a static binary,
    /// copied end to end as often as it takes and cut there. it's for what an executor pays to
    /// hash, scan and add an output the size of a library or a linked test. so the bytes are a
    /// real binary's, since zeros are the reference scanner's cheapest input and a sparse file on
    /// disk. the program names its own store path, so each output refers to one path its unit
    /// declares, as a linked binary refers to its libraries.
    RepeatedProgram { bytes: NonZeroU64 },
    /// print the whole numbers from 1 to `lines`, one a line, and create an empty output. it's for
    /// what a store and an executor pay to carry what a builder prints.
    PrintedLines { lines: NonZeroU32 },
}

impl Action {
    /// the action every unit of a graph whose outputs are `bytes` long runs.
    pub fn sized(bytes: Option<NonZeroU64>) -> Self {
        bytes.map_or(Self::EmptyOutput, |bytes| Self::RepeatedProgram { bytes })
    }

    /// how long the output it writes is.
    pub fn output_bytes(self) -> u64 {
        match self {
            Self::EmptyOutput | Self::PrintedLines { .. } => 0,
            Self::RepeatedProgram { bytes } => bytes.get(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    pub name: Identifier,
    /// units whose outputs must exist before this one runs. each names an earlier unit.
    pub inputs: Vec<Identifier>,
}

/// a validated unit graph: unique names, inputs that name earlier units, and a structure that
/// matches its declared shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawGraph")]
pub struct UnitGraph {
    schema_version: GraphVersion,
    shape: Shape,
    action: Action,
    units: Vec<Unit>,
}

contract_version!(GraphVersion, 4, 1, reads_minors_from = 0);

/// the wire form before validation. the published schema describes this shape.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Shikumi overhead unit graph")]
struct RawGraph {
    schema_version: GraphVersion,
    shape: Shape,
    /// what every unit's builder does. it's one action for the graph, so a measurement's units
    /// all pay for the same output.
    action: Action,
    /// in dependency order, so every unit appears after all of its inputs.
    units: Vec<Unit>,
}

impl TryFrom<RawGraph> for UnitGraph {
    type Error = ContractError;

    fn try_from(raw: RawGraph) -> Result<Self, Self::Error> {
        let fail = |message: String| Err(ContractError::new(message));
        if raw.units.is_empty() {
            return fail("a unit graph needs at least one unit".to_owned());
        }
        // the shape fixes every unit's inputs, which also makes each input an earlier unit, so
        // the shape is the only input rule.
        let mut names = HashSet::with_capacity(raw.units.len());
        for (index, unit) in raw.units.iter().enumerate() {
            if !names.insert(&unit.name) {
                return fail(format!("unit {} appears twice", unit.name));
            }
            let expected = raw.shape.inputs(index);
            if !unit
                .inputs
                .iter()
                .eq(expected.iter().map(|&input| &raw.units[input].name))
            {
                return fail(format!(
                    "unit {} has inputs that don't fit a {:?} graph",
                    unit.name, raw.shape
                ));
            }
        }
        Ok(Self {
            schema_version: raw.schema_version,
            shape: raw.shape,
            action: raw.action,
            units: raw.units,
        })
    }
}

impl UnitGraph {
    /// a graph of `units` units of `shape`, each running `action`.
    pub fn generate(shape: Shape, units: NonZeroU32, action: Action) -> Self {
        let names: Vec<Identifier> = (0..units.get())
            .map(|i| Identifier::new(format!("u{i:04}")).expect("generated names are identifiers"))
            .collect();
        let units = names
            .iter()
            .enumerate()
            .map(|(index, name)| Unit {
                name: name.clone(),
                inputs: shape
                    .inputs(index)
                    .into_iter()
                    .map(|input| names[input].clone())
                    .collect(),
            })
            .collect();
        Self {
            schema_version: GraphVersion,
            shape,
            action,
            units,
        }
    }

    pub fn shape(&self) -> Shape {
        self.shape
    }

    /// what every unit's builder does.
    pub fn action(&self) -> Action {
        self.action
    }

    pub fn units(&self) -> &[Unit] {
        &self.units
    }

    /// the canonical bytes, which the generator writes and the digest covers.
    pub fn to_canonical_json(&self) -> String {
        let mut json = serde_json::to_string_pretty(self).expect("a unit graph always serializes");
        json.push('\n');
        json
    }

    pub fn digest(&self) -> Sha256 {
        Sha256::of(self.to_canonical_json().as_bytes())
    }
}

pub fn unit_graph_schema() -> Schema {
    schemars::schema_for!(UnitGraph)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn nz(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn names(units: &[Unit]) -> Vec<&str> {
        units.iter().map(|u| u.name.as_str()).collect()
    }

    #[test]
    fn wide_graph_has_independent_units() {
        let graph = UnitGraph::generate(Shape::Wide, nz(12), Action::EmptyOutput);
        assert_eq!(graph.units().len(), 12);
        assert!(graph.units().iter().all(|u| u.inputs.is_empty()));
        assert_eq!(graph.action(), Action::EmptyOutput);
    }

    #[test]
    fn chain_graph_links_each_unit_to_the_one_before() {
        for n in 1..=30 {
            let graph = UnitGraph::generate(Shape::Chain, nz(n), Action::EmptyOutput);
            let units = graph.units();
            assert_eq!(units.len(), n as usize);
            assert!(units[0].inputs.is_empty());
            for pair in units.windows(2) {
                assert_eq!(pair[1].inputs, [pair[0].name.clone()]);
            }
        }
        let graph = UnitGraph::generate(Shape::Chain, nz(3), Action::EmptyOutput);
        assert_eq!(names(graph.units()), ["u0000", "u0001", "u0002"]);
    }

    // a fan-in unit has to reach every earlier unit, the way a crate reaches the libraries below
    // it, while taking only the few at powers of two back, so a graph of thousands stays small.
    #[test]
    fn a_fan_in_unit_reaches_every_earlier_unit_through_a_few_inputs() {
        let graph = UnitGraph::generate(Shape::FanIn, nz(100), Action::EmptyOutput);
        let index: std::collections::HashMap<&Identifier, usize> = graph
            .units()
            .iter()
            .enumerate()
            .map(|(i, unit)| (&unit.name, i))
            .collect();
        let mut reach: Vec<HashSet<usize>> = Vec::new();
        for (i, unit) in graph.units().iter().enumerate() {
            let inputs: Vec<usize> = unit.inputs.iter().map(|name| index[name]).collect();
            assert!(inputs.len() <= 7, "unit {i} takes {} inputs", inputs.len());
            let mut reached = HashSet::new();
            for input in inputs {
                reached.insert(input);
                reached.extend(&reach[input]);
            }
            assert_eq!(reached, (0..i).collect(), "unit {i} misses an earlier unit");
            reach.push(reached);
        }
        assert_eq!(Shape::FanIn.inputs(6), [2, 4, 5]);
        assert_eq!(Shape::FanIn.depth(nz(100)), 99);
    }

    #[test]
    fn a_sized_graph_round_trips_and_names_how_its_bytes_are_made() {
        let bytes = NonZeroU64::new(1 << 20).unwrap();
        let graph = UnitGraph::generate(Shape::FanIn, nz(9), Action::sized(Some(bytes)));
        assert_eq!(graph.action(), Action::RepeatedProgram { bytes });
        let json = graph.to_canonical_json();
        assert!(json.contains("\"repeated-program\""), "{json}");
        let back: UnitGraph = serde_json::from_str(&json).unwrap();
        assert_eq!(back, graph);
        assert_ne!(
            graph.digest(),
            UnitGraph::generate(Shape::FanIn, nz(9), Action::EmptyOutput).digest()
        );
    }

    // the action is the graph's rather than each unit's, which no 2.x reader required. a 3.0
    // graph's sized outputs were zeros, which no 4.0 action makes. so a graph any earlier version
    // wrote is refused rather than read as something it didn't build. it's refused by its
    // version, or, when it names the zeros, by that action, which the error names.
    #[test]
    fn a_graph_an_earlier_version_wrote_is_refused() {
        let unit = |name: &str, inputs: &[&str]| json!({ "name": name, "inputs": inputs });
        let graph = |major: u32, minor: u32, action: serde_json::Value| {
            json!({
                "schema_version": { "major": major, "minor": minor },
                "shape": "chain",
                "action": action,
                "units": [unit("a", &[]), unit("b", &["a"])],
            })
        };
        let zeros = json!({ "filled-output": { "bytes": 4096 } });
        let documents = [
            (
                json!({
                    "schema_version": { "major": 2, "minor": 0 },
                    "shape": "chain",
                    "units": [
                        { "name": "a", "inputs": [], "action": "empty-output" },
                        { "name": "b", "inputs": ["a"], "action": "empty-output" },
                    ],
                }),
                "2.0 is not one this contract reads",
            ),
            (
                graph(2, 1, zeros.clone()),
                "unknown variant `filled-output`",
            ),
            (graph(3, 0, zeros), "unknown variant `filled-output`"),
            (
                graph(3, 0, json!("empty-output")),
                "3.0 is not one this contract reads",
            ),
        ];
        for (document, expected) in documents {
            let error = serde_json::from_value::<UnitGraph>(document)
                .expect_err(expected)
                .to_string();
            assert!(error.contains(expected), "{expected}: {error}");
        }
    }

    // a record names a graph by shape, unit count and digest, so the canonical bytes are pinned.
    // a change to them is a change to every recorded overhead fixture.
    #[test]
    fn canonical_json_round_trips_and_is_pinned() {
        let pinned = [
            (
                Shape::Wide,
                "b0a6beefe53f821e91b90581744eedac48ed8aa103b01e5895ddd01d04363051",
            ),
            (
                Shape::Chain,
                "7c2e4de518e4569d1d4323172d52061636fc0fc09744282c6e60dc38313c029f",
            ),
        ];
        for (shape, digest) in pinned {
            let graph = UnitGraph::generate(shape, nz(5), Action::EmptyOutput);
            let json = graph.to_canonical_json();
            let back: UnitGraph = serde_json::from_str(&json).unwrap();
            assert_eq!(back, graph);
            assert_eq!(back.to_canonical_json(), json);
            assert_eq!(
                graph.digest().to_string(),
                digest,
                "{shape:?} graph changed"
            );
        }
    }

    #[test]
    fn rejects_graphs_that_break_their_shape_or_order() {
        let unit = |name: &str, inputs: &[&str]| json!({ "name": name, "inputs": inputs });
        let graph = |shape: &str, units: Vec<serde_json::Value>| {
            json!({
                "schema_version": { "major": 4, "minor": 0 },
                "shape": shape,
                "action": "empty-output",
                "units": units,
            })
            .to_string()
        };
        let cases = [
            graph("wide", vec![]),
            graph("wide", vec![unit("a", &[]), unit("a", &[])]),
            graph("wide", vec![unit("a", &[]), unit("b", &["a"])]),
            graph("chain", vec![unit("a", &["b"]), unit("b", &[])]),
            graph("chain", vec![unit("a", &[]), unit("b", &[])]),
            graph(
                "chain",
                vec![unit("a", &[]), unit("b", &["a"]), unit("c", &["a"])],
            ),
            graph("ring", vec![unit("a", &[])]),
            graph(
                "fan-in",
                vec![unit("a", &[]), unit("b", &["a"]), unit("c", &["b"])],
            ),
            json!({ "schema_version": 1, "shape": "wide", "units": [unit("a", &[])] }).to_string(),
            json!({
                "schema_version": { "major": 4, "minor": 2 },
                "shape": "wide",
                "action": "empty-output",
                "units": [unit("a", &[])],
            })
            .to_string(),
            json!({
                "schema_version": { "major": 4, "minor": 0 },
                "shape": "wide",
                "action": { "filled-output": { "bytes": 4096 } },
                "units": [unit("a", &[])],
            })
            .to_string(),
        ];
        for case in cases {
            assert!(
                serde_json::from_str::<UnitGraph>(&case).is_err(),
                "accepted {case}"
            );
        }
    }
}
