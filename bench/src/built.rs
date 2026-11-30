//! what each build of a job built: for every row and round, Cargo's and each Shikumi build's
//! built, skipped and expected units from their records, whether they built the same count, and
//! for every Shikumi build that doesn't start from nothing, the units that ran, by name, from its
//! kept trace. a unit that ran where nothing it reads changed is a missed cutoff, which the names
//! show.

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Line, Outcome};

use crate::record::{Mechanism, Outcome as RecordOutcome, Record, Scenario};

/// one build's units as its record counts them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub row: Scenario,
    pub round: u32,
    pub candidate: String,
    pub cargo: bool,
    pub built: u32,
    pub skipped: u32,
    pub expected: u32,
    /// the units that ran, by name, in the order the trace has them: none for Cargo's build, one
    /// from nothing, or one whose trace the job didn't keep.
    pub ran: Option<Vec<String>>,
}

/// the units of `lines` that an executor ran, by name.
pub fn ran(lines: &[Line]) -> Vec<String> {
    lines
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) if matches!(unit.outcome, Outcome::Ran { .. }) => {
                Some(unit.unit.as_str().to_owned())
            }
            _ => None,
        })
        .collect()
}

/// every build record of `records`, in its order, with the units that ran read from its kept
/// trace in `traces` where [`Built::ran`] says. the traces are read on the pool.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Built>, String> {
    records
        .par_iter()
        .filter_map(|record| {
            let RecordOutcome::Build {
                built,
                skipped,
                expected_built,
                ..
            } = record.outcome()
            else {
                return None;
            };
            let cargo = record.candidate().mechanism == Mechanism::Cargo;
            let read = || -> Result<Built, String> {
                let kept = if cargo || record.scenario().from_nothing() {
                    None
                } else {
                    crate::traces::kept(record, traces)?
                };
                Ok(Built {
                    row: record.scenario(),
                    round: record.iteration(),
                    // a Shikumi build is named as its kept trace is, whether or not it's read.
                    candidate: record.built().map_or_else(
                        || record.candidate().name.as_str().to_owned(),
                        crate::identity::Built::name,
                    ),
                    cargo,
                    built: *built,
                    skipped: *skipped,
                    expected: *expected_built,
                    ran: kept.map(|kept| ran(&kept.lines)),
                })
            };
            Some(read())
        })
        .collect()
}

/// each row and round, Cargo's line first: every build's built, skipped and expected units,
/// whether each Shikumi build built what Cargo did, and the units it ran outside a build from
/// nothing.
pub fn render(builds: &[Built]) -> String {
    let mut by: BTreeMap<(u32, Scenario), Vec<&Built>> = BTreeMap::new();
    for build in builds {
        by.entry((build.round, build.row)).or_default().push(build);
    }
    let mut out = String::from(
        "round row: each build's units built, skipped and expected, and against Cargo's built\n",
    );
    for ((round, row), mut builds) in by {
        builds.sort_by_key(|build| !build.cargo);
        let cargo = builds
            .iter()
            .find(|build| build.cargo)
            .map(|build| build.built);
        out.push_str(&format!("{round} {}\n", row.name()));
        for build in builds {
            let against = match (build.cargo, cargo) {
                (true, _) | (false, None) => String::new(),
                (false, Some(cargo)) if cargo == build.built => ", as Cargo".to_owned(),
                (false, Some(cargo)) => format!(", Cargo built {cargo}"),
            };
            out.push_str(&format!(
                "  {}: built {}, skipped {}, expected {}{against}\n",
                build.candidate, build.built, build.skipped, build.expected
            ));
            if let Some(ran) = &build.ran {
                out.push_str(&format!("    ran {}: {}\n", ran.len(), ran.join(", ")));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(
        row: Scenario,
        candidate: &str,
        cargo: bool,
        count: u32,
        ran: Option<&[&str]>,
    ) -> Built {
        Built {
            row,
            round: 0,
            candidate: candidate.to_owned(),
            cargo,
            built: count,
            skipped: 10 - count,
            expected: 1,
            ran: ran.map(|ran| ran.iter().map(|name| (*name).to_owned()).collect()),
        }
    }

    // a row's Cargo line comes first, each Shikumi build is held to Cargo's count, and the units
    // a warm build ran are named, so a dependent that ran beside the edited unit shows.
    #[test]
    fn a_row_holds_each_build_to_cargo_s_count_and_names_what_ran() {
        let rendered = render(&[
            built(
                Scenario::OneFunctionEdit,
                "shikumi",
                false,
                2,
                Some(&["core-lib", "cli-bin"]),
            ),
            built(Scenario::OneFunctionEdit, "cargo", true, 2, None),
            built(Scenario::NoOp, "shikumi", false, 1, Some(&["core-lib"])),
            built(Scenario::NoOp, "cargo", true, 0, None),
        ]);
        let lines: Vec<&str> = rendered.lines().collect();
        let edit = lines
            .iter()
            .position(|line| *line == "0 one-function-edit")
            .unwrap();
        assert_eq!(lines[edit + 1], "  cargo: built 2, skipped 8, expected 1");
        assert_eq!(
            lines[edit + 2],
            "  shikumi: built 2, skipped 8, expected 1, as Cargo"
        );
        assert_eq!(lines[edit + 3], "    ran 2: core-lib, cli-bin");
        let no_op = lines.iter().position(|line| *line == "0 no-op").unwrap();
        assert_eq!(
            lines[no_op + 2],
            "  shikumi: built 1, skipped 9, expected 1, Cargo built 0"
        );
        assert_eq!(lines[no_op + 3], "    ran 1: core-lib");
    }

    // the units an executor ran come back by name in the trace's order, and a reused or written
    // unit isn't among them.
    #[test]
    fn the_units_that_ran_are_named_in_the_trace_s_order() {
        use crate::units::tests::{S, derived, reused, unit};
        let lines = [
            unit("core-0.1.0-codegen", Some((true, true)), Some((0, S))),
            reused("util-0.1.0-codegen"),
            unit("cli-0.1.0-node", None, None),
            derived("cli-0.1.0-build-run", (S, 2 * S)),
        ];
        assert_eq!(ran(&lines), ["core-0.1.0-codegen", "cli-0.1.0-build-run"]);
    }

    // only a build from nothing is spared the names, since every unit it runs is one it has to.
    #[test]
    fn only_a_cold_build_starts_from_nothing() {
        assert!(Scenario::Cold.from_nothing());
        for warm in [
            Scenario::NoOp,
            Scenario::OneFunctionEdit,
            Scenario::PublicSignatureEdit,
            Scenario::SecondWorktreeCold,
        ] {
            assert!(!warm.from_nothing(), "{}", warm.name());
        }
    }
}
