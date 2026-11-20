//! `shikumi-bench bar`, the user's bar, whose rounds docs/reference/capabilities.md describes,
//! under Benchmark fixtures. a round's workspace has a third copy beside the two the candidates
//! build in place, for the reference builds: a build roots its outputs in the worktree it built,
//! so one in Shikumi's copy would change what Shikumi's next build roots. a bar can time two
//! Shikumi builds beside one Cargo, each in a copy and a state of its own, so they're compared
//! under the same load within each round. builds that share a toolchain give the same output for
//! the same source, so each Shikumi build's copy, and its own reference copy, carries a salt of its
//! own at every crate root, and the second build in a round never finds the first's outputs in the
//! store; a round whose Shikumi builds recorded a shared output is refused. which candidate goes
//! first rotates with the round and the scenario, so none always runs on another's warm page
//! cache.
//!
//! a checkout's graph comes from `cargo metadata` on the first round's copy, before any timer,
//! and holds for every round: a salt changes no dependency edge.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_contract::{Identifier, Text};
use shikumi_sandbox::count::Counts;
use shikumi_trace::Executor;

use crate::backend::{self, Job, Reference, Session, Shikumi};
use crate::baseline::{self, BACK_TO_BACK, Isolation, Measured, SEQUENCE};
use crate::cargo_path::CargoPath;
use crate::counts::Counted;
use crate::fixture::checkout::{self, Checkout, EditFile, Graph, Snapshot};
use crate::fixture::rust_workspace::{Edit, Edits, RustWorkspace, RustWorkspaceParams};
use crate::record::{Candidate, CheckoutEdit, Fixture, Record, Scenario};

/// what a bar measurement runs.
#[derive(Debug, Clone)]
pub struct Bar {
    pub fixture: BarFixture,
    pub rounds: u32,
    /// rounds after the timed ones whose builds are counted rather than timed, each giving one
    /// [`Counted`] line per build.
    pub counted_rounds: u32,
    pub cargo: PathBuf,
    pub work_dir: PathBuf,
    /// the Shikumi builds timed, at least one. every one builds the same selection with the same
    /// slots, so each is paired with the same Cargo build.
    pub shikumi: Vec<Shikumi>,
    /// where each Shikumi build's trace is kept, as `round-<n>-<scenario>-<candidate>.jsonl`,
    /// failed or not, the candidate named as its rows name it; otherwise each goes with its
    /// round's work directory.
    pub traces: Option<PathBuf>,
    /// where a diagnostic places Shikumi's own directories in every round; empty for the layout
    /// Shikumi makes.
    pub placement: crate::placement::Placement,
    /// whether each timed round builds Cargo's side again, untimed, with `--timings`, in a copy of
    /// its own, for Cargo's critical path, a [`CargoPath`] line per build.
    pub cargo_paths: bool,
}

/// what each round builds.
#[derive(Debug, Clone)]
pub enum BarFixture {
    /// a generated workspace, from the first round's seed, each later round adding its number.
    RustWorkspace {
        seed: u64,
        params: RustWorkspaceParams,
    },
    /// a commit of a checkout, salted with the first round's salt, each later round adding its
    /// number.
    Checkout {
        checkout: Checkout,
        label: Identifier,
        commit: String,
        /// the workspace's manifest, from the repository's root.
        manifest: String,
        salt: u64,
        /// the Cargo home both candidates plan and build with, which holds every registry crate
        /// the commit's lock names, so neither reaches the network.
        cargo_home: PathBuf,
    },
}

/// the bar's fixture as its rounds use it: a checkout carries what every round shares.
enum Measuring<'a> {
    Workspace {
        seed: u64,
        params: &'a RustWorkspaceParams,
    },
    Checkout {
        label: &'a Identifier,
        manifest: &'a str,
        salt: u64,
        cargo_home: &'a Path,
        prepared: Prepared,
    },
}

/// a checkout as every round of a measurement shares it.
struct Prepared {
    snapshot: Arc<Snapshot>,
    edits: Arc<Vec<EditFile>>,
    /// the selection's graph, read from the first round's copy.
    graph: Option<Graph>,
}

/// one round's fixture, as its records name it, with how its copies are written and edited.
struct Round {
    fixture: Fixture,
    /// what each of its packages' units' names begin with.
    prefixes: Vec<String>,
    /// the workspace's root, from the repository's.
    workspace: PathBuf,
    /// every crate root, from the repository's root, where each Shikumi build's salt goes.
    roots: Vec<String>,
    source: Source,
}

enum Source {
    Generated(RustWorkspace),
    Checkout {
        snapshot: Arc<Snapshot>,
        edits: Arc<Vec<EditFile>>,
        salt: u64,
    },
}

impl Source {
    /// the one file `edit` rewrites and its new contents, with the edits in `applied` in it too.
    fn patch(&self, edit: Edit, applied: Edits) -> (String, Vec<u8>) {
        match self {
            Self::Generated(workspace) => {
                let patch = workspace.patch(edit, applied);
                (patch.path, patch.contents.into_bytes())
            }
            // a checkout's edit is its file's whole contents after it and the edits ahead of it,
            // which the sequence has already applied.
            Self::Checkout {
                snapshot,
                edits,
                salt,
            } => {
                let file = edits
                    .iter()
                    .find(|file| file.edit == edit)
                    .expect("a checkout has every edit");
                let contents = snapshot.salted(&file.path, &file.contents, *salt);
                (file.path.clone(), contents.into_owned())
            }
        }
    }
}

/// which candidate a job times: Cargo, or the bar's Shikumi build at an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Cargo,
    Shikumi(usize),
}

/// one step of a round, in the order it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundStep {
    /// the scenario's edit, the developer's, written before either timer.
    Edit(Scenario),
    /// the disk takes every write so far, outside every timer, so the next job never pays for
    /// the writeback of the one before it, which a build that writes more than its rival
    /// otherwise hands it.
    Flush,
    /// one candidate's timed build of the scenario.
    Time(Scenario, Side),
}

/// what round `number` does with `shikumi` Shikumi builds, in order: each scenario's edit, then
/// each candidate's build, each right after a flush; then each back-to-back scenario's builds,
/// each after a flush too.
fn round_steps(number: u32, shikumi: usize) -> Vec<RoundStep> {
    let mut steps = Vec::new();
    for (index, scenario) in SEQUENCE.into_iter().chain(BACK_TO_BACK).enumerate() {
        if scenario.edit().is_some() {
            steps.push(RoundStep::Edit(scenario));
        }
        for side in order(number, index, shikumi) {
            steps.extend([RoundStep::Flush, RoundStep::Time(scenario, side)]);
        }
    }
    steps
}

/// the order the candidates run in, Cargo and `shikumi` Shikumi builds, for a scenario at `index`
/// of `round`'s sequence: their one order, rotated by both, so each goes first, and each follows
/// each other, as often as any.
fn order(round: u32, index: usize, shikumi: usize) -> Vec<Side> {
    let sides: Vec<Side> = std::iter::once(Side::Cargo)
        .chain((0..shikumi).map(Side::Shikumi))
        .collect();
    let turn = (round as usize + index) % sides.len();
    sides[turn..]
        .iter()
        .chain(&sides[..turn])
        .copied()
        .collect()
}

pub async fn measure(
    bar: &Bar,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
    count: &mut dyn FnMut(&Counted) -> Result<(), String>,
    path: &mut dyn FnMut(&CargoPath) -> Result<(), String>,
) -> Result<(), String> {
    let first = bar
        .shikumi
        .first()
        .ok_or("a bar times at least one Shikumi build")?;
    for other in &bar.shikumi[1..] {
        if (other.selection, other.slots) != (first.selection, first.slots) {
            return Err(
                "the Shikumi builds differ in their selection or slots, so no Cargo build \
                 can be paired with each of them"
                    .to_owned(),
            );
        }
    }
    if bar.shikumi.len() > 1 && bar.placement.named().is_some() {
        return Err("a placed run times one Shikumi build".to_owned());
    }
    let (shikumi, mut measuring) = match &bar.fixture {
        BarFixture::RustWorkspace { seed, params } => (
            bar.shikumi.clone(),
            Measuring::Workspace {
                seed: *seed,
                params,
            },
        ),
        BarFixture::Checkout {
            checkout,
            commit,
            cargo_home,
            label,
            manifest,
            salt,
        } => {
            let (checkout, commit) = (checkout.clone(), commit.clone());
            let (snapshot, edits) = tokio::task::spawn_blocking(move || {
                let snapshot = checkout.snapshot(&commit)?;
                let edits = checkout.edits(&snapshot)?;
                Ok::<_, checkout::CheckoutError>((snapshot, edits))
            })
            .await
            .expect("reading a checkout doesn't panic")
            .map_err(|e| e.to_string())?;
            let shikumi = bar
                .shikumi
                .iter()
                .map(|shikumi| Shikumi {
                    cargo_home: Some(cargo_home.clone()),
                    ..shikumi.clone()
                })
                .collect();
            let prepared = Prepared {
                snapshot: Arc::new(snapshot),
                edits: Arc::new(edits),
                graph: None,
            };
            (
                shikumi,
                Measuring::Checkout {
                    label,
                    manifest,
                    salt: *salt,
                    cargo_home,
                    prepared,
                },
            )
        }
    };
    let isolation = Isolation::new(&bar.work_dir, shikumi[0].cargo_home.as_deref())
        .map_err(|e| e.to_string())?;
    let cargo = Candidate::cargo(baseline::cargo_version(&bar.cargo).map_err(|e| e.to_string())?);
    // each build plans with its own toolchain, so each locks its copy with its own session.
    let mut sessions = Vec::new();
    for one in &shikumi {
        sessions.push(Session::open(one, &bar.work_dir).await?);
    }
    for round in 0..bar.rounds + bar.counted_rounds {
        let counted = round >= bar.rounds;
        let dir = bar.work_dir.join(format!("round-{round}"));
        let trees = Trees::new(&dir, shikumi.len(), bar.cargo_paths && !counted);
        // a round's trees are its own once they're written, since writing refuses a directory
        // that isn't empty: from there it's cleaned however it ends.
        let written = write_round(bar, &sessions, &trees, &mut measuring, round).await?;
        let mut ran = crate::store::Ran::default();
        let measured = async {
            // a round's records go out together once it's measured whole, so a round that stops
            // partway leaves none, rather than a cold row with no edits after it.
            let run = Run {
                bar,
                shikumi: &shikumi,
                sessions: &sessions,
                isolation: &isolation,
                cargo: &cargo,
            };
            let (records, counts, paths) =
                measure_round(&run, &written, round, &trees, counted, &mut ran).await?;
            // a round counts only if no Shikumi build found another's outputs in the store.
            backend::distinct_outputs(&trees.state).await?;
            // a placed run's rounds count only if what was placed landed where it was placed.
            bar.placement.check(
                round,
                &trees.shikumi[0].join(&written.workspace),
                &trees.state[0],
            )?;
            // a counted round's builds were slowed by their counting, so only their counts are
            // kept.
            if !counted {
                for record in &records {
                    write(record)?;
                }
            }
            for counts in &counts {
                count(counts)?;
            }
            for cargo_path in &paths {
                path(cargo_path)?;
            }
            Ok::<_, String>(())
        }
        .await;
        // everything the round's builds added goes before the next round adds its own, however
        // the round went: a bar ends with the store as it began, or fails having left it so.
        let ended = crate::store::end_job(&dir, measured, ran).await;
        let placement = bar.placement.clone();
        let placed = tokio::task::spawn_blocking(move || placement.clean(round))
            .await
            .expect("removing placed directories doesn't panic")
            .map_err(|e| format!("removing round {round}'s placed directories: {e}"));
        ended?;
        placed?;
    }
    for session in sessions {
        session.close().await?;
    }
    Ok(())
}

/// writes round `number`'s copies, each a committed Git repository, and says what they hold.
async fn write_round(
    bar: &Bar,
    sessions: &[Session],
    trees: &Trees,
    measuring: &mut Measuring<'_>,
    number: u32,
) -> Result<Round, String> {
    let round = match measuring {
        Measuring::Workspace { seed, params } => {
            let params: &RustWorkspaceParams = params;
            let workspace = RustWorkspace::generate(*seed + u64::from(number), params.clone())
                .map_err(|e| e.to_string())?;
            let base = workspace.render();
            let fixture = Fixture::RustWorkspace {
                seed: workspace.seed(),
                parameters: workspace.params().clone(),
                digest: base.digest(),
            };
            trees
                .write(move |tree| {
                    base.write_new(tree)
                        .map_err(|e| format!("writing the workspace to {}: {e}", tree.display()))
                })
                .await?;
            for ((tree, reference), session) in
                trees.shikumi.iter().zip(&trees.reference).zip(sessions)
            {
                session.lock(tree).await?;
                session.lock(reference).await?;
            }
            Round {
                fixture,
                prefixes: workspace.unit_prefixes(),
                workspace: PathBuf::new(),
                roots: workspace
                    .crate_graph()
                    .into_iter()
                    .map(|(name, _)| format!("crates/{name}/src/lib.rs"))
                    .collect(),
                source: Source::Generated(workspace),
            }
        }
        Measuring::Checkout {
            label,
            manifest,
            salt,
            cargo_home,
            prepared,
        } => {
            let salt = *salt + u64::from(number);
            let snapshot = prepared.snapshot.clone();
            trees
                .write(move |tree| {
                    snapshot
                        .write_new(tree, salt)
                        .map_err(|e| format!("writing the checkout to {}: {e}", tree.display()))
                })
                .await?;
            let workspace = Path::new(manifest)
                .parent()
                .map(Path::to_owned)
                .unwrap_or_default();
            // read from the first round's copy, and the same for every round after it.
            let graph = match &mut prepared.graph {
                Some(graph) => &*graph,
                None => &*prepared.graph.insert(
                    plan(
                        &bar.cargo,
                        cargo_home,
                        &trees.cargo,
                        &workspace,
                        bar.shikumi[0].selection,
                        &prepared.snapshot,
                        &prepared.edits,
                    )
                    .await?,
                ),
            };
            let fixture = Fixture::Checkout {
                label: label.clone(),
                commit: prepared.snapshot.commit().clone(),
                manifest: Text::new(manifest.to_string())
                    .map_err(|e| format!("--manifest: {e}"))?,
                salt,
                digest: prepared.snapshot.digest(salt),
                units: std::num::NonZeroU32::new(graph.units)
                    .ok_or("the selection builds no package")?,
                depth: graph.depth,
                edits: prepared
                    .edits
                    .iter()
                    .map(|file| {
                        Ok(CheckoutEdit {
                            edit: file.edit,
                            path: Text::new(file.path.clone()).map_err(|e| e.to_string())?,
                            contents: file.digest(),
                            rebuilt: graph.rebuilt(file.edit),
                        })
                    })
                    .collect::<Result<_, String>>()?,
            };
            Round {
                fixture,
                prefixes: graph.prefixes.clone(),
                workspace,
                roots: prepared.snapshot.roots().map(str::to_owned).collect(),
                source: Source::Checkout {
                    snapshot: prepared.snapshot.clone(),
                    edits: prepared.edits.clone(),
                    salt,
                },
            }
        }
    };
    trees.salt(&round.roots).await?;
    for tree in trees.all() {
        repository(tree).await?;
    }
    Ok(round)
}

/// the graph `selection` builds of the checkout written at `tree`: Cargo's own plan for the
/// selection's command, as the Cargo rows run it, and `cargo metadata` for what each package is
/// called, both from the commit's own lock with nothing from the network. the plan's target
/// directory is outside the copy, so the cold build that follows starts from nothing.
async fn plan(
    cargo: &Path,
    cargo_home: &Path,
    tree: &Path,
    workspace: &Path,
    selection: crate::record::Selection,
    snapshot: &Arc<Snapshot>,
    edits: &Arc<Vec<EditFile>>,
) -> Result<Graph, String> {
    let dir = tree.join(workspace);
    let target = tree.with_extension("plan-target");
    let run = |args: &[&str]| {
        let mut command = tokio::process::Command::new(cargo);
        command
            .args(args)
            .current_dir(&dir)
            .env("CARGO_HOME", cargo_home)
            .env("CARGO_TERM_COLOR", "never")
            .env("CARGO_ENCODED_RUSTFLAGS", "")
            .stdin(std::process::Stdio::null());
        command
    };
    let dir = &dir;
    let read = |mut command: tokio::process::Command, what: &'static str| async move {
        let output = command
            .output()
            .await
            .map_err(|e| format!("running {}: {e}", cargo.display()))?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(format!(
                "cargo {what} in {}: {}",
                dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    };
    let mut planned = run(selection.cargo());
    planned
        .args(["--offline", "--workspace", "--locked", "--unit-graph"])
        .args(["-Z", "unstable-options", "--target-dir"])
        .arg(&target)
        // the unit graph is unstable output, which a stable cargo prints only bootstrapped.
        .env("RUSTC_BOOTSTRAP", "1");
    let unit_graph = read(planned, "--unit-graph").await?;
    let metadata = read(
        run(&["metadata", "--format-version", "1", "--offline", "--locked"]),
        "metadata",
    )
    .await?;
    let (tree, snapshot, edits) = (tree.to_owned(), snapshot.clone(), edits.clone());
    tokio::task::spawn_blocking(move || {
        checkout::graph(&unit_graph, &metadata, &tree, &snapshot, &edits)
    })
    .await
    .expect("reading a graph doesn't panic")
    .map_err(|e| e.to_string())
}

/// where round `number`'s files of `candidate`'s build of `scenario` are kept in the job's
/// `traces`, before each file's own ending. a counted round's builds were slowed by every call
/// the counter heard, so their names say so, and no one reads their times as a timed round's.
fn kept_as(
    traces: &Path,
    counted: bool,
    number: u32,
    scenario: Scenario,
    candidate: &str,
) -> String {
    let kind = if counted { "counted-" } else { "" };
    let name = crate::record::Scenario::name(scenario);
    traces
        .join(format!("{kind}round-{number}-{name}-{candidate}"))
        .to_string_lossy()
        .into_owned()
}

/// writes a back-to-back row's edit digests to `to`: the file's after its lead edit, which its
/// lead build starts from, after its timed edit, and as its timed build starts, which the
/// timed build checked was the timed edit's.
async fn keep_edits(
    to: &Path,
    lead: shikumi_contract::Sha256,
    timed: shikumi_contract::Sha256,
) -> Result<(), String> {
    tokio::fs::write(
        to,
        format!("lead edit {lead}\ntimed edit {timed}\ntimed build {timed}\n"),
    )
    .await
    .map_err(|e| format!("writing {}: {e}", to.display()))
}

/// copies the trace at `from` to `to`, if the build got as far as writing one, with what the
/// build said beside it and its worktree owner's traces, which its owner has finished writing
/// once its build's wait for it is over.
async fn keep_trace(from: &Path, to: &Path) -> Result<(), String> {
    let owner = |trace: &Path, which| shikumi_rust::OwnerTrace::of(which, trace);
    for (from, to) in [
        (from.to_owned(), to.to_owned()),
        (from.with_extension("stderr"), to.with_extension("stderr")),
        (
            owner(from, shikumi_rust::OwnerTrace::Started),
            owner(to, shikumi_rust::OwnerTrace::Started),
        ),
        (
            owner(from, shikumi_rust::OwnerTrace::Waited),
            owner(to, shikumi_rust::OwnerTrace::Waited),
        ),
    ] {
        match tokio::fs::copy(&from, &to).await {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "keeping {} as {}: {error}",
                    from.display(),
                    to.display()
                ));
            }
        }
    }
    Ok(())
}

/// what every round of a measurement runs with.
struct Run<'a> {
    bar: &'a Bar,
    /// each Shikumi build's command, with the fixture's Cargo home if it brings one.
    shikumi: &'a [Shikumi],
    /// each Shikumi build's session, at its index.
    sessions: &'a [Session],
    isolation: &'a Isolation,
    cargo: &'a Candidate,
}

/// measures round `number`, noting in `ran` each worktree and build as it starts them and what
/// their builds added as it gathers it, so the round is cleaned however it ends.
async fn measure_round(
    run: &Run<'_>,
    round: &Round,
    number: u32,
    trees: &Trees,
    counted: bool,
    ran: &mut crate::store::Ran,
) -> Result<(Vec<Record>, Vec<Counted>, Vec<CargoPath>), String> {
    let Run {
        bar,
        shikumi,
        sessions,
        isolation,
        cargo,
    } = *run;
    let model = round.fixture.model().map_err(|e| e.to_string())?;
    let mut shikumi_roots = Vec::new();
    let mut reference_roots = Vec::new();
    for (trees, roots) in [
        (&trees.shikumi, &mut shikumi_roots),
        (&trees.reference, &mut reference_roots),
    ] {
        for tree in trees {
            let root = tokio::fs::canonicalize(tree.join(&round.workspace))
                .await
                .map_err(|e| e.to_string())?;
            ran.worktrees.push(root.clone());
            roots.push(root);
        }
    }
    let cargo_root = trees.cargo.join(&round.workspace);
    {
        let (placement, root, at) = (
            bar.placement.clone(),
            shikumi_roots[0].clone(),
            trees.state[0].clone(),
        );
        tokio::task::spawn_blocking(move || placement.place(number, &root, &at))
            .await
            .expect("placing directories doesn't panic")
            .map_err(|e| format!("placing round {number}'s directories: {e}"))?;
    }
    let mut records = Vec::new();
    let mut counts = Vec::new();
    let mut paths = Vec::new();
    let mut lineages: Vec<backend::Lineage> = shikumi
        .iter()
        .map(|_| backend::Lineage::default())
        .collect();
    // what Cargo's rows say of the run: the first build's run, with no Shikumi build named.
    let cargo_run = crate::record::RunIdentity {
        built: None,
        ..shikumi[0].run.clone()
    };
    let mut applied = Edits::default();
    // each Shikumi build's reference digest of the state its copy is in, while no edit has
    // changed it.
    let mut known: Vec<Option<shikumi_contract::Sha256>> = vec![None; shikumi.len()];
    // the back-to-back scenario whose items each build's reference copy has.
    let mut referenced: Vec<Option<Scenario>> = vec![None; shikumi.len()];
    for step in round_steps(number, shikumi.len()) {
        let (scenario, side) = match step {
            RoundStep::Edit(scenario) => {
                let edit = scenario
                    .edit()
                    .expect("an edit step is an editing scenario's");
                let (path, contents) = round.source.patch(edit, applied);
                let written = path.clone();
                trees
                    .write(move |tree| {
                        std::fs::write(tree.join(&path), &contents)
                            .map_err(|e| format!("applying the {scenario:?} edit: {e}"))
                    })
                    .await?;
                // an edit rewrites its file whole, so a crate root it rewrote takes its salt again.
                if round.roots.contains(&written) {
                    trees.salt(std::slice::from_ref(&written)).await?;
                }
                applied = applied.with(edit);
                known.fill(None);
                continue;
            }
            RoundStep::Flush => {
                crate::measure::flush().await?;
                continue;
            }
            RoundStep::Time(scenario, side) => (scenario, side),
        };
        // a back-to-back row's first build follows an edit of this candidate's copy, and its timed
        // build follows another at once. each adds an item to the edit's file the workspace never
        // had, so neither is of a state an earlier build made, which Shikumi would reuse.
        // a back-to-back row's edited file, with its digest after each edit: an edit the file
        // doesn't show, or a write between the timed edit and its build, stops the job, which
        // keeps the round.
        let mut edited = None;
        let lead = match scenario.back_to_back() {
            Some(edit) => {
                let (path, _) = round.source.patch(edit, applied);
                let tree = match side {
                    Side::Cargo => &trees.cargo,
                    Side::Shikumi(at) => &trees.shikumi[at],
                };
                let file = tree.join(&path);
                let lead_edit = match append(&file, &item(edit, scenario, "lead")).await {
                    Ok(digest) => digest,
                    Err(error) => return Err(kept(ran, trees, error)),
                };
                let lead = match side {
                    Side::Cargo => {
                        lead_cargo(bar, isolation, &cargo_root, scenario).await?;
                        None
                    }
                    Side::Shikumi(at) => {
                        let name = crate::record::Scenario::name(scenario);
                        let trace = trees.dir.join(format!("trace-{at}-{name}-lead.jsonl"));
                        ran.traces.push(trace.clone());
                        backend::lead(&shikumi[at], &shikumi_roots[at], &trees.state[at], &trace)
                            .await?;
                        Some(trace)
                    }
                };
                let timed = item(edit, scenario, "timed");
                let timed_edit = match append(&file, &timed).await {
                    Ok(digest) => digest,
                    Err(error) => return Err(kept(ran, trees, error)),
                };
                edited = Some((file, lead_edit, timed_edit));
                // each build's reference is built from the state its timed build is of.
                if let Side::Shikumi(at) = side
                    && referenced[at] != Some(scenario)
                {
                    referenced[at] = Some(scenario);
                    let reference = trees.reference[at].join(&path);
                    append(&reference, &item(edit, scenario, "lead")).await?;
                    append(&reference, &timed).await?;
                    known[at] = None;
                }
                lead
            }
            None => None,
        };
        let candidate = match side {
            Side::Cargo => "cargo".to_owned(),
            Side::Shikumi(at) => shikumi[at]
                .run
                .built
                .as_ref()
                .map_or_else(|| at.to_string(), crate::identity::Built::name),
        };
        // the round's directory goes with the round, so what's kept of it goes beside the
        // traces, or with the round when the job keeps no traces.
        let kept_at = match &bar.traces {
            Some(traces) => kept_as(traces, counted, number, scenario, &candidate),
            None => kept_as(&trees.dir, counted, number, scenario, &candidate),
        };
        if let Some((file, lead_edit, timed_edit)) = &edited {
            if let Err(error) = unchanged(file, *timed_edit).await {
                return Err(kept(ran, trees, error));
            }
            keep_edits(
                Path::new(&format!("{kept_at}.edits.txt")),
                *lead_edit,
                *timed_edit,
            )
            .await?;
        }
        let expected = scenario
            .expected_built(&model)
            .expect("every scenario in the sequence is a build");
        let (record, counted_by, run_identity) = match side {
            Side::Cargo => {
                let (measured, counted_by) = cargo_row(
                    bar,
                    isolation,
                    &cargo_root,
                    number,
                    scenario,
                    expected,
                    counted,
                )
                .await?;
                let record = measured
                    .record(
                        &shikumi[0].machine,
                        &cargo_run,
                        shikumi[0].selection,
                        cargo,
                        &round.fixture,
                        model.graph.units,
                    )
                    .map_err(|e| e.to_string())?;
                if let Some(timings) = &trees.timings {
                    let root = timings.join(&round.workspace);
                    // the copy follows Cargo's own: a back-to-back row's first build, then the
                    // item the timed build was of.
                    if let Some(edit) = scenario.back_to_back() {
                        let (path, _) = round.source.patch(edit, applied);
                        append(&timings.join(&path), &item(edit, scenario, "lead")).await?;
                        lead_cargo(bar, isolation, &root, scenario).await?;
                        append(&timings.join(&path), &item(edit, scenario, "timed")).await?;
                    }
                    let (wall_ns, html) = cargo_timings(bar, isolation, &root, scenario).await?;
                    let build = crate::cargo_path::Build {
                        run: &cargo_run,
                        fixture: round.fixture.clone(),
                        selection: shikumi[0].selection,
                        scenario,
                        candidate: cargo.clone(),
                        round: number,
                    };
                    paths.push(
                        CargoPath::of(build, &html, wall_ns)
                            .map_err(|e| format!("Cargo's {scenario:?} timings: {e}"))?,
                    );
                }
                (record, counted_by, &cargo_run)
            }
            Side::Shikumi(at) => {
                let name = crate::record::Scenario::name(scenario);
                let trace = trees.dir.join(format!("trace-{at}-{name}.jsonl"));
                ran.traces.extend(backend::row_traces(&trace));
                let job = Job {
                    root: &shikumi_roots[at],
                    state: &trees.state[at],
                    trace: &trace,
                    executor: Executor::OwnedSandbox,
                    scenario,
                    fixture: &round.fixture,
                    crates: &round.prefixes,
                    iteration: number,
                    counted,
                    lead: lead.as_deref(),
                };
                let reference_state = trees.dir.join(format!("reference-state-{at}-{name}"));
                let reference = match known[at] {
                    Some(digest) => Reference::Known(digest),
                    None => Reference::Build {
                        root: &reference_roots[at],
                        state: &reference_state,
                    },
                };
                let row = backend::row(
                    &shikumi[at],
                    &sessions[at],
                    &job,
                    &mut lineages[at],
                    reference,
                )
                .await;
                if bar.traces.is_some() {
                    keep_trace(job.trace, Path::new(&format!("{kept_at}.jsonl"))).await?;
                }
                let row = match row {
                    Ok(row) => row,
                    Err(backend::RowError::Refused(why)) => return Err(kept(ran, trees, why)),
                    Err(other) => return Err(other.into()),
                };
                known[at] = known[at].or(row.reference);
                ran.added.extend(row.added);
                // the timed build's wait outlasts the first build's owner too, so the lead's
                // owner traces are whole by now.
                if let Some(lead) = &lead {
                    ran.added.extend(backend::added_by(lead).await?);
                    if bar.traces.is_some() {
                        keep_trace(lead, Path::new(&format!("{kept_at}-lead.jsonl"))).await?;
                    }
                }
                (row.record, row.counts, &shikumi[at].run)
            }
        };
        if let Some(counted_by) = counted_by {
            counts.push(Counted::new(
                run_identity,
                round.fixture.clone(),
                shikumi[0].selection,
                scenario,
                record.candidate().clone(),
                expected,
                counted_by,
            ));
        }
        records.push(record);
    }
    Ok((records, counts, paths))
}

/// makes `tree` a Git repository with every file it holds committed, as a developer's checkout
/// is, so what Shikumi takes as a package's source is what Git tracks, whatever repository the
/// work directory is in, and an edit is a change to a tracked file. every file is added, ignored
/// or not, since the tree holds exactly what the fixture tracks. the user's and the system's Git
/// configuration are left out, so no hook or signing runs.
pub(crate) async fn repository(tree: &Path) -> Result<(), String> {
    for args in [
        &["init", "-q"][..],
        &["add", "--force", "."][..],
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
            "the round's fixture",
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

/// a round's copies of its workspace, under its directory: Cargo's, and for each Shikumi build a
/// copy, its state beside it, and a copy for its reference builds, salted alike.
#[derive(Debug, Clone)]
struct Trees {
    dir: PathBuf,
    cargo: PathBuf,
    shikumi: Vec<PathBuf>,
    state: Vec<PathBuf>,
    reference: Vec<PathBuf>,
    /// the copy Cargo's untimed `--timings` builds are of, when the round makes them.
    timings: Option<PathBuf>,
}

impl Trees {
    fn new(dir: &Path, shikumi: usize, timings: bool) -> Self {
        Self {
            dir: dir.to_owned(),
            cargo: dir.join("cargo"),
            timings: timings.then(|| dir.join("cargo-timings")),
            shikumi: (0..shikumi)
                .map(|at| dir.join(format!("shikumi-{at}")))
                .collect(),
            state: (0..shikumi)
                .map(|at| dir.join(format!("state-{at}")))
                .collect(),
            reference: (0..shikumi)
                .map(|at| dir.join(format!("reference-{at}")))
                .collect(),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.cargo.as_path())
            .chain(self.timings.as_deref())
            .chain(self.shikumi.iter().map(PathBuf::as_path))
            .chain(self.reference.iter().map(PathBuf::as_path))
    }

    /// appends each Shikumi build's salt, its index plus one, to every one of `roots` in its copy
    /// and its reference copy, on the blocking pool. Cargo's copy stays as the fixture renders it.
    async fn salt(&self, roots: &[String]) -> Result<(), String> {
        let (trees, roots) = (self.clone(), roots.to_vec());
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            for (at, (copy, reference)) in trees.shikumi.iter().zip(&trees.reference).enumerate() {
                let salt = crate::fixture::salt("SHIKUMI_BENCH_CANDIDATE_SALT", at as u64 + 1);
                for tree in [copy, reference] {
                    for root in &roots {
                        let path = tree.join(root);
                        std::fs::OpenOptions::new()
                            .append(true)
                            .open(&path)
                            .and_then(|mut file| file.write_all(salt.as_bytes()))
                            .map_err(|e| format!("salting {}: {e}", path.display()))?;
                    }
                }
            }
            Ok(())
        })
        .await
        .expect("salting a workspace's files doesn't panic")
    }

    /// runs `write` on each copy's root, on the blocking pool.
    async fn write(
        &self,
        write: impl Fn(&Path) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let trees = self.clone();
        tokio::task::spawn_blocking(move || trees.all().try_for_each(write))
            .await
            .expect("writing a workspace's files doesn't panic")
    }
}

/// marks the round `trees` holds as one its job keeps, its candidates' states with it, as
/// [`crate::store::end_job`] keeps a round that failed on what a build did, and gives back
/// `error`.
fn kept(ran: &mut crate::store::Ran, trees: &Trees, error: String) -> String {
    ran.kept = Some(trees.state.clone());
    error
}

/// the item a back-to-back row adds to `edit`'s file before its `which` build: a private function
/// for the leaf's edit, which changes nothing a dependent reads, and a public one for the hub's,
/// which changes its interface as the edit does.
fn item(edit: Edit, scenario: Scenario, which: &str) -> String {
    let name = format!(
        "shikumi_bench_{}_{which}",
        scenario.name().replace('-', "_")
    );
    let visibility = match edit {
        Edit::PublicSignature | Edit::PublicItem => "pub ",
        Edit::OneFunction | Edit::IdenticalOutput => "",
    };
    format!("\n{visibility}fn {name}() -> u64 {{\n    0\n}}\n")
}

/// appends `text` to the file at `path`, and returns the file's digest once it reads as the edit
/// left it. the edit is std's, on one blocking task, since `tokio::fs::File`'s write returns once
/// the pool has the bytes rather than the file: a build started on that return can read the file
/// as it was before the edit.
async fn append(path: &Path, text: &str) -> Result<shikumi_contract::Sha256, String> {
    let (path, text) = (path.to_owned(), text.to_owned());
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let read = |path: &Path| {
            std::fs::read(path).map_err(|e| format!("reading {}: {e}", path.display()))
        };
        let before = read(&path)?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(|e| format!("appending to {}: {e}", path.display()))?;
        let after = read(&path)?;
        landed(&before, &after, &text)
            .map_err(|why| format!("the edit to {}: {why}", path.display()))?;
        Ok(shikumi_contract::Sha256::of(&after))
    })
    .await
    .expect("an edit's append doesn't panic")
}

/// whether `after` is `before` with `text` appended, as the file an append wrote has to read: a
/// build of anything else measures a state its row didn't make.
fn landed(before: &[u8], after: &[u8], text: &str) -> Result<(), String> {
    if after.len() == before.len() + text.len()
        && after.starts_with(before)
        && after.ends_with(text.as_bytes())
    {
        return Ok(());
    }
    Err(format!(
        "it reads {} bytes, where the {} it held and the {}-byte edit make {}",
        after.len(),
        before.len(),
        text.len(),
        before.len() + text.len()
    ))
}

/// refuses a timed build whose edited file isn't what its timed edit left, `timed`: another
/// write between the edit and the build would make it measure another state.
async fn unchanged(path: &Path, timed: shikumi_contract::Sha256) -> Result<(), String> {
    let now = tokio::fs::read(path)
        .await
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    match shikumi_contract::Sha256::of(&now) == timed {
        true => Ok(()),
        false => Err(format!(
            "{} changed between its timed edit and its timed build",
            path.display()
        )),
    }
}

/// a back-to-back row's first Cargo build of `tree`, incremental on, unmeasured and unchecked:
/// the row is the build after it.
async fn lead_cargo(
    bar: &Bar,
    isolation: &Isolation,
    tree: &Path,
    scenario: Scenario,
) -> Result<(), String> {
    let (cargo, tree, isolation) = (bar.cargo.clone(), tree.to_owned(), isolation.clone());
    let selection = bar.shikumi[0].selection;
    tokio::task::spawn_blocking(move || {
        baseline::build(&cargo, &tree, selection, true, scenario, &isolation, false).map(drop)
    })
    .await
    .expect("a Cargo build doesn't panic")
    .map_err(|e: baseline::BaselineError| e.to_string())
}

/// one untimed Cargo build of `tree`, incremental on, with `--timings`: its wall time and the
/// report Cargo wrote.
async fn cargo_timings(
    bar: &Bar,
    isolation: &Isolation,
    tree: &Path,
    scenario: Scenario,
) -> Result<(u64, String), String> {
    let (cargo, tree, isolation) = (bar.cargo.clone(), tree.to_owned(), isolation.clone());
    let selection = bar.shikumi[0].selection;
    tokio::task::spawn_blocking(move || {
        baseline::timings(&cargo, &tree, selection, scenario, &isolation)
    })
    .await
    .expect("a Cargo build doesn't panic")
    .map_err(|e: baseline::BaselineError| e.to_string())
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
    counted: bool,
) -> Result<(Measured, Option<Counts>), String> {
    let (cargo, tree, isolation) = (bar.cargo.clone(), tree.to_owned(), isolation.clone());
    let selection = bar.shikumi[0].selection;
    tokio::task::spawn_blocking(move || {
        let (measurement, compiled, counts) = baseline::build(
            &cargo, &tree, selection, true, scenario, &isolation, counted,
        )?;
        baseline::check_compiled(scenario, compiled, expected)?;
        if scenario == Scenario::Cold {
            baseline::check_incremental(&tree, true)?;
        }
        let measured = Measured {
            scenario,
            incremental: true,
            iteration: round,
            measurement,
            compiled,
            expected,
        };
        Ok((measured, counts))
    })
    .await
    .expect("a Cargo build doesn't panic")
    .map_err(|e: baseline::BaselineError| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // a timed build that starts with the last one's writes still in flight pays for them, so
    // every timed job in a round comes right after a flush.
    #[test]
    fn every_timed_job_follows_a_flush() {
        for (number, shikumi) in (0..4).flat_map(|number| [(number, 1), (number, 2)]) {
            let steps = round_steps(number, shikumi);
            let timed = steps
                .iter()
                .filter(|step| matches!(step, RoundStep::Time(..)))
                .count();
            assert_eq!(
                timed,
                (1 + shikumi) * (SEQUENCE.len() + BACK_TO_BACK.len()),
                "round {number}"
            );
            for (at, step) in steps.iter().enumerate() {
                if matches!(step, RoundStep::Time(..)) {
                    assert_eq!(
                        steps.get(at.wrapping_sub(1)),
                        Some(&RoundStep::Flush),
                        "round {number}'s step {at} is timed without a flush before it"
                    );
                }
            }
        }
    }

    // over as many rounds as there are candidates, every scenario has each go first once, and
    // within a round the first turn moves on with each scenario, so no candidate always runs
    // right after the same other one.
    #[test]
    fn each_candidate_goes_first_as_often_as_any_other() {
        for shikumi in [1, 2] {
            let sides = 1 + shikumi;
            for index in 0..SEQUENCE.len() {
                let orders: Vec<Vec<Side>> = (0..sides as u32)
                    .map(|round| order(round, index, shikumi))
                    .collect();
                let firsts: std::collections::BTreeSet<String> = orders
                    .iter()
                    .map(|order| format!("{:?}", order[0]))
                    .collect();
                assert_eq!(firsts.len(), sides, "{shikumi} builds, scenario {index}");
                for order in &orders {
                    let distinct: std::collections::BTreeSet<String> =
                        order.iter().map(|side| format!("{side:?}")).collect();
                    assert_eq!(distinct.len(), sides, "a round times each candidate once");
                }
            }
            assert_ne!(order(0, 0, shikumi)[0], order(0, 1, shikumi)[0]);
        }
    }

    // within a round, the items the back-to-back rows add, lead and timed for each row, differ
    // from each other, so each of those builds is of a state of its own; only the hub's are
    // public.
    #[test]
    fn back_to_back_builds_each_add_an_item_of_their_own() {
        let items = [
            item(Edit::OneFunction, Scenario::BackToBackLeafEdit, "lead"),
            item(Edit::OneFunction, Scenario::BackToBackLeafEdit, "timed"),
            item(Edit::PublicItem, Scenario::BackToBackHubEdit, "lead"),
            item(Edit::PublicItem, Scenario::BackToBackHubEdit, "timed"),
        ];
        let distinct: std::collections::BTreeSet<&String> = items.iter().collect();
        assert_eq!(distinct.len(), items.len());
        assert!(!items[0].contains("pub fn") && items[2].contains("pub fn"));
        for scenario in BACK_TO_BACK {
            assert!(
                scenario.back_to_back().is_some(),
                "{scenario:?} times no edit"
            );
        }
    }

    // an edit the file's bytes don't show is refused by its bytes, whatever its stat would say:
    // a file left as it was, one the edit landed in twice, and one another write changed.
    #[test]
    fn an_edit_a_file_doesn_t_show_is_refused() {
        let text = "\nfn f() {}\n";
        assert_eq!(landed(b"a", b"a\nfn f() {}\n", text), Ok(()));
        for after in [&b"a"[..], b"a\nfn f() {}\n\nfn f() {}\n", b"b\nfn f() {}\n"] {
            assert!(
                landed(b"a", after, text).is_err(),
                "{} was taken as the edit",
                String::from_utf8_lossy(after)
            );
        }
    }

    // a timed build starts from the file its timed edit left, or the job stops: a write between
    // them would have it measure a state its row didn't make.
    #[test]
    fn a_file_written_after_its_timed_edit_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("lib.rs");
        std::fs::write(&file, "a").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let timed = runtime.block_on(append(&file, "\nfn f() {}\n")).unwrap();
        assert_eq!(runtime.block_on(unchanged(&file, timed)), Ok(()));
        std::fs::write(&file, "b").unwrap();
        assert!(runtime.block_on(unchanged(&file, timed)).is_err());
    }

    // what a round keeps of a build outlives the round: the trace, what the build said, and its
    // owner's traces land in the job's traces directory, under the round's name, and a file the
    // build never wrote is skipped rather than failing the round.
    #[test]
    fn a_kept_build_leaves_its_trace_stderr_and_owner_traces_beside_the_job_s_traces() {
        let directory = tempfile::tempdir().unwrap();
        let round = directory.path().join("round-4");
        let traces = directory.path().join("traces");
        std::fs::create_dir_all(&round).unwrap();
        std::fs::create_dir_all(&traces).unwrap();
        let lead = round.join("trace-0-back-to-back-hub-edit-lead.jsonl");
        let owner = |trace: &Path, which| shikumi_rust::OwnerTrace::of(which, trace);
        for (path, text) in [
            (lead.clone(), "trace"),
            (lead.with_extension("stderr"), "said"),
            (owner(&lead, shikumi_rust::OwnerTrace::Started), "owner"),
        ] {
            std::fs::write(path, text).unwrap();
        }
        let kept_at = kept_as(
            &traces,
            false,
            4,
            Scenario::BackToBackHubEdit,
            "sffp382x+k91ryby7",
        );
        let to = PathBuf::from(format!("{kept_at}-lead.jsonl"));
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(keep_trace(&lead, &to))
            .unwrap();
        shikumi_tree::remove_tree(&round).unwrap();
        assert_eq!(
            to,
            traces.join("round-4-back-to-back-hub-edit-sffp382x+k91ryby7-lead.jsonl")
        );
        assert_eq!(std::fs::read_to_string(&to).unwrap(), "trace");
        assert_eq!(
            std::fs::read_to_string(to.with_extension("stderr")).unwrap(),
            "said"
        );
        assert_eq!(
            std::fs::read_to_string(owner(&to, shikumi_rust::OwnerTrace::Started)).unwrap(),
            "owner"
        );
        assert!(!owner(&to, shikumi_rust::OwnerTrace::Waited).exists());
    }

    // a counted round's kept files say so in their names, so no one reads them as a timed round's.
    #[test]
    fn a_counted_round_s_kept_files_say_so() {
        let kept_at = kept_as(Path::new("/t"), true, 6, Scenario::Cold, "cargo");
        assert_eq!(kept_at, "/t/counted-round-6-cold-cargo");
    }

    // a back-to-back row's digests outlive its round: the file after each edit and as the timed
    // build starts.
    #[test]
    fn a_back_to_back_row_s_edit_digests_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let kept_at = kept_as(
            directory.path(),
            false,
            0,
            Scenario::BackToBackLeafEdit,
            "cargo",
        );
        let to = PathBuf::from(format!("{kept_at}.edits.txt"));
        let (lead, timed) = (
            shikumi_contract::Sha256::of(b"lead"),
            shikumi_contract::Sha256::of(b"timed"),
        );
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(keep_edits(&to, lead, timed))
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(&to).unwrap(),
            format!("lead edit {lead}\ntimed edit {timed}\ntimed build {timed}\n")
        );
    }

    // an edit's append returns only once its bytes are in the file, however late the blocking
    // pool gets to it: a build started on its return would otherwise read the file before the
    // edit. the pool has one thread, held once the append has started, so a write the append
    // leaves to the pool can't land until the hold ends, which is after the file is read.
    #[test]
    fn an_append_returns_only_once_its_bytes_are_in_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("lib.rs");
        std::fs::write(&file, "a").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (returned, seen) = runtime.block_on(async {
            let mut edit = Box::pin(append(&file, "\nfn f() {}\n"));
            // the first poll gives the pool the append's first piece of work, so the hold
            // queues behind it.
            std::future::poll_fn(|cx| {
                let _ = edit.as_mut().poll(cx);
                std::task::Poll::Ready(())
            })
            .await;
            let hold = tokio::task::spawn_blocking(move || {
                held.recv_timeout(std::time::Duration::from_secs(30))
            });
            let returned =
                tokio::time::timeout(std::time::Duration::from_secs(1), edit.as_mut()).await;
            let seen = std::fs::read(&file).unwrap();
            release.send(()).unwrap();
            hold.await.unwrap().unwrap();
            let returned = match returned {
                Ok(returned) => Some(returned),
                Err(_) => {
                    edit.await.unwrap();
                    None
                }
            };
            (returned, seen)
        });
        if let Some(returned) = returned {
            returned.unwrap();
            assert_eq!(
                String::from_utf8_lossy(&seen),
                "a\nfn f() {}\n",
                "the append returned before its bytes were in the file"
            );
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"a\nfn f() {}\n");
    }
}
