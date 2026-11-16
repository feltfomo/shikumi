//! the operation counts record: how many filesystem syncs, creates, renames and removals, mounts
//! and daemon connections one build made, a line per build of a bar's counted round. a counted
//! build runs under [`shikumi_sandbox::count`], which slows every call it counts, so a counted
//! round is never timed, and these lines live beside the timing records rather than in them.

use std::collections::BTreeMap;

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, contract_version};
use shikumi_sandbox::count::{Counts, Operation, Tally};

use crate::record::{Candidate, Commit, Fixture, RunIdentity, Scenario, Selection};

contract_version!(CountsVersion, 1, 0);

/// one counted build.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    title = "Shikumi operation counts",
    transform = shikumi_contract::require_all_properties
)]
pub struct Counted {
    schema_version: CountsVersion,
    /// the Shikumi commit whose code took the count.
    pub commit: Commit,
    /// which run of its campaign the count came from, from 0.
    pub repetition: u32,
    pub fixture: Fixture,
    pub selection: Selection,
    pub scenario: Scenario,
    pub candidate: Candidate,
    /// the crates the scenario builds again, the same for every candidate, which a count is
    /// divided by to give it per crate.
    pub built: u32,
    pub operations: Operations,
    /// what the measured checkout builds, as the run's records say it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<crate::identity::Built>,
    /// where a diagnostic run placed Shikumi's own directories, as the run's records say it;
    /// absent for the layout Shikumi makes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::placement::Placement>,
    /// each program's share of `operations`, by the name of the file it ran, such as `rustc`;
    /// `unknown` for calls whose caller had ended before it was named.
    pub programs: BTreeMap<String, Operations>,
}

impl Counted {
    pub fn new(
        run: &RunIdentity,
        fixture: Fixture,
        selection: Selection,
        scenario: Scenario,
        candidate: Candidate,
        built: u32,
        counts: Counts,
    ) -> Self {
        Self {
            schema_version: CountsVersion,
            commit: run.commit.clone(),
            repetition: run.repetition,
            fixture,
            selection,
            scenario,
            candidate,
            built,
            operations: Operations::from(counts.total()),
            checkout: run.built.clone(),
            placement: run.placement.clone(),
            programs: counts
                .programs()
                .map(|(name, tally)| (name.to_owned(), Operations::from(tally)))
                .collect(),
        }
    }

    pub fn to_json_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a count always serializes");
        line.push('\n');
        line
    }

    pub fn from_json_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

/// each operation's count, every one of them named.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(
    try_from = "BTreeMap<Operation, u64>",
    into = "BTreeMap<Operation, u64>"
)]
pub struct Operations(BTreeMap<Operation, u64>);

impl Operations {
    pub fn get(&self, operation: Operation) -> u64 {
        self.0[&operation]
    }
}

impl From<&Tally> for Operations {
    fn from(tally: &Tally) -> Self {
        Self(tally.iter().collect())
    }
}

impl TryFrom<BTreeMap<Operation, u64>> for Operations {
    type Error = ContractError;

    fn try_from(counts: BTreeMap<Operation, u64>) -> Result<Self, Self::Error> {
        let missing: Vec<&str> = Operation::ALL
            .iter()
            .filter(|operation| !counts.contains_key(operation))
            .map(|operation| operation.as_str())
            .collect();
        if missing.is_empty() {
            Ok(Self(counts))
        } else {
            Err(ContractError::new(format!(
                "the counts lack {}",
                missing.join(", ")
            )))
        }
    }
}

impl From<Operations> for BTreeMap<Operation, u64> {
    fn from(operations: Operations) -> Self {
        operations.0
    }
}

pub fn counts_schema() -> Schema {
    schemars::schema_for!(Counted)
}

#[cfg(test)]
mod tests {
    use super::*;

    // a count names every operation the counter counts: one that lacks any is refused, naming
    // what it lacks, and a full one reads back as it was written.
    #[test]
    fn a_count_lacking_an_operation_is_refused() {
        let full: BTreeMap<Operation, u64> = Operation::ALL
            .iter()
            .enumerate()
            .map(|(at, &operation)| (operation, at as u64))
            .collect();
        let operations = Operations::try_from(full.clone()).unwrap();
        let json = serde_json::to_string(&operations).unwrap();
        assert_eq!(
            serde_json::from_str::<Operations>(&json).unwrap(),
            operations
        );
        let mut short = full;
        short.remove(&Operation::Mount);
        let refused = Operations::try_from(short).unwrap_err().to_string();
        assert!(refused.contains("mounts"), "{refused}");
    }
}
