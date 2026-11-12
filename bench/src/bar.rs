//! `shikumi-bench bar`, the user's bar, whose rounds docs/reference/capabilities.md describes,
//! under Benchmark fixtures. a round's workspace has a third copy beside the two the candidates
//! build in place, for the reference builds: a build roots its outputs in the worktree it built,
//! so one in Shikumi's copy would change what Shikumi's next build roots. which candidate goes
//! first alternates with the round and the scenario, so neither always runs on the other's warm
//! page cache.

use std::path::{Path, PathBuf};

use shikumi_contract::Identifier;
use shikumi_trace::Executor;

use crate::backend::{self, Job, Reference, Session, Shikumi};
use crate::baseline::{self, Isolation, Measured, SEQUENCE};
use crate::fixture::rust_workspace::{Edits, RustWorkspace, RustWorkspaceParams};
use crate::record::{Candidate, Fixture, Mechanism, Record, Scenario};

/// what a bar measurement runs.
#[derive(Debug, Clone)]
pub struct Bar {
    /// the first round's seed; each later one adds its number.
    pub seed: u64,
    pub params: RustWorkspaceParams,
    pub rounds: u32,
    pub cargo: PathBuf,
    pub work_dir: PathBuf,
    pub shikumi: Shikumi,
}

/// which candidate a job times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Cargo,
    Shikumi,
}

/// the order the candidates run in, for a scenario at `index` of `round`'s sequence.
fn order(round: u32, index: usize) -> [Side; 2] {
    if (round as usize + index).is_multiple_of(2) {
        [Side::Cargo, Side::Shikumi]
    } else {
        [Side::Shikumi, Side::Cargo]
    }
}

pub async fn measure(
    bar: &Bar,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
) -> Result<(), String> {
    let isolation = Isolation::new(&bar.work_dir).map_err(|e| e.to_string())?;
    let cargo = Candidate {
        name: Identifier::new("cargo").expect("a literal identifier"),
        version: baseline::cargo_version(&bar.cargo).map_err(|e| e.to_string())?,
        mechanism: Mechanism::Cargo,
    };
    let session = Session::open(&bar.shikumi, &bar.work_dir).await?;
    for round in 0..bar.rounds {
        let seed = bar.seed + u64::from(round);
        let workspace =
            RustWorkspace::generate(seed, bar.params.clone()).map_err(|e| e.to_string())?;
        let dir = bar.work_dir.join(format!("round-{round}"));
        // a round's records go out together once it's measured whole, so a round that stops
        // partway leaves none, rather than a cold row with no edits after it.
        let records =
            measure_round(bar, &session, &isolation, &cargo, round, &workspace, &dir).await?;
        let removed = dir.clone();
        tokio::task::spawn_blocking(move || shikumi_tree::remove_tree(&removed))
            .await
            .expect("removing a tree doesn't panic")
            .map_err(|e| format!("removing {}: {e}", dir.display()))?;
        for record in &records {
            write(record)?;
        }
    }
    session.close().await
}

async fn measure_round(
    bar: &Bar,
    session: &Session,
    isolation: &Isolation,
    cargo: &Candidate,
    round: u32,
    workspace: &RustWorkspace,
    dir: &Path,
) -> Result<Vec<Record>, String> {
    let base = workspace.render();
    let fixture = Fixture::RustWorkspace {
        seed: workspace.seed(),
        parameters: workspace.params().clone(),
        digest: base.digest(),
    };
    let model = fixture.model().map_err(|e| e.to_string())?;
    let trees = Trees::new(dir);
    trees
        .write(move |tree| {
            base.write_new(tree)
                .map_err(|e| format!("writing the workspace to {}: {e}", tree.display()))
        })
        .await?;
    for tree in [&trees.shikumi, &trees.reference] {
        session.lock(tree).await?;
    }
    for tree in trees.all() {
        repository(tree).await?;
    }
    let shikumi_root = tokio::fs::canonicalize(&trees.shikumi)
        .await
        .map_err(|e| e.to_string())?;
    let reference_root = tokio::fs::canonicalize(&trees.reference)
        .await
        .map_err(|e| e.to_string())?;
    let crates: Vec<&str> = workspace
        .crate_graph()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let state = dir.join("state");
    let mut records = Vec::new();
    let mut lineage = backend::Lineage::default();
    let mut applied = Edits::default();
    // the reference digest of the state the workspace is in, while no edit has changed it.
    let mut known: Option<shikumi_contract::Sha256> = None;
    for (index, scenario) in SEQUENCE.into_iter().enumerate() {
        if let Some(edit) = scenario.edit() {
            // the edit is the developer's, not the build's, so it's written before either timer.
            let patch = workspace.patch(edit, applied);
            trees
                .write(move |tree| {
                    std::fs::write(tree.join(&patch.path), &patch.contents)
                        .map_err(|e| format!("applying the {scenario:?} edit: {e}"))
                })
                .await?;
            applied = applied.with(edit);
            known = None;
        }
        let expected = scenario
            .expected_built(&model)
            .expect("every scenario in the sequence is a build");
        for side in order(round, index) {
            let record = match side {
                Side::Cargo => cargo_row(bar, isolation, &trees.cargo, round, scenario, expected)
                    .await?
                    .record(
                        &bar.shikumi.machine,
                        &bar.shikumi.run,
                        bar.shikumi.selection,
                        cargo,
                        &fixture,
                        model.graph.units,
                    )
                    .map_err(|e| e.to_string())?,
                Side::Shikumi => {
                    let name = scenario_name(scenario);
                    let job = Job {
                        root: &shikumi_root,
                        state: &state,
                        trace: &dir.join(format!("trace-{name}.jsonl")),
                        executor: Executor::OwnedSandbox,
                        scenario,
                        fixture: &fixture,
                        crates: &crates,
                        iteration: round,
                    };
                    let reference_state = dir.join(format!("reference-state-{name}"));
                    let reference = match known {
                        Some(digest) => Reference::Known(digest),
                        None => Reference::Build {
                            root: &reference_root,
                            state: &reference_state,
                        },
                    };
                    let row =
                        backend::row(&bar.shikumi, session, &job, &mut lineage, reference).await?;
                    known = known.or(row.reference);
                    row.record
                }
            };
            records.push(record);
        }
    }
    Ok(records)
}

/// makes `tree` a Git repository with every file it holds committed, as a developer's checkout
/// is, so what Shikumi takes as a package's source is what Git tracks, whatever repository the
/// work directory is in, and an edit is a change to a tracked file. the user's and the system's
/// Git configuration are left out, so no hook or signing runs.
async fn repository(tree: &Path) -> Result<(), String> {
    for args in [
        &["init", "-q"][..],
        &["add", "."][..],
        &[
            "-c",
            "user.name=shikumi-bench",
            "-c",
            "user.email=shikumi-bench@localhost",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--no-verify",
            "-m",
            "generated workspace",
        ][..],
    ] {
        let output = tokio::process::Command::new("git")
            .arg("-C")
            .arg(tree)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|e| format!("running git in {}: {e}", tree.display()))?;
        if !output.status.success() {
            return Err(format!(
                "git {} in {}: {}",
                args.join(" "),
                tree.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    Ok(())
}

/// a round's three copies of its workspace.
#[derive(Debug, Clone)]
struct Trees {
    cargo: PathBuf,
    shikumi: PathBuf,
    reference: PathBuf,
}

impl Trees {
    fn new(dir: &Path) -> Self {
        Self {
            cargo: dir.join("cargo"),
            shikumi: dir.join("shikumi"),
            reference: dir.join("reference"),
        }
    }

    fn all(&self) -> [&Path; 3] {
        [&self.cargo, &self.shikumi, &self.reference]
    }

    /// runs `write` on each copy's root, on the blocking pool.
    async fn write(
        &self,
        write: impl Fn(&Path) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let trees = self.clone();
        tokio::task::spawn_blocking(move || trees.all().into_iter().try_for_each(write))
            .await
            .expect("writing a workspace's files doesn't panic")
    }
}

/// how a scenario names its files, as the record names the scenario.
fn scenario_name(scenario: Scenario) -> String {
    serde_json::to_value(scenario)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .expect("a scenario serializes as its name")
}

/// one Cargo build of `tree`, incremental on, measured and checked as the baseline checks one. it
/// runs on the blocking pool, alone: its CPU comes from `RUSAGE_CHILDREN`, which no other child
/// is reaped into while no other job runs.
async fn cargo_row(
    bar: &Bar,
    isolation: &Isolation,
    tree: &Path,
    round: u32,
    scenario: Scenario,
    expected: u32,
) -> Result<Measured, String> {
    let (cargo, tree, isolation) = (bar.cargo.clone(), tree.to_owned(), isolation.clone());
    let selection = bar.shikumi.selection;
    tokio::task::spawn_blocking(move || {
        let (measurement, compiled) =
            baseline::build(&cargo, &tree, selection, true, scenario, &isolation)?;
        baseline::check_compiled(scenario, compiled, expected)?;
        if scenario == Scenario::Cold {
            baseline::check_incremental(&tree, true)?;
        }
        Ok(Measured {
            scenario,
            incremental: true,
            iteration: round,
            measurement,
            compiled,
            expected,
        })
    })
    .await
    .expect("a Cargo build doesn't panic")
    .map_err(|e: baseline::BaselineError| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // over two rounds every scenario has each candidate go first once, and within a round the
    // first turn alternates, so neither candidate always runs right after the other's build.
    #[test]
    fn each_candidate_goes_first_as_often_as_the_other() {
        for index in 0..SEQUENCE.len() {
            let firsts: Vec<Side> = (0..2).map(|round| order(round, index)[0]).collect();
            assert!(firsts.contains(&Side::Cargo) && firsts.contains(&Side::Shikumi));
        }
        assert_ne!(order(0, 0)[0], order(0, 1)[0]);
    }
}
