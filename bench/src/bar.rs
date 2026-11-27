//! `shikumi-bench bar`, the user's bar, whose rounds docs/reference/capabilities.md describes,
//! under Benchmark fixtures. a round's workspace has a third copy beside the two the candidates
//! build in place, for the reference builds, which [`Rows`] runs once the round's timed builds are
//! done: a build roots its outputs in the worktree it built, so one in Shikumi's copy would change
//! what Shikumi's next build roots. a bar can time two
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
//!
//! every part of a bar's wall is marked as a job step on stderr, so a run recorded with
//! `shikumi-bench cores` names where its time went: the bar's own setup and close, each round's
//! steps, and each timed build's parts inside its step.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_contract::{Identifier, Text};
use shikumi_sandbox::count::Counts;
use shikumi_trace::Executor;

use crate::backend::{self, Job, Pending, RowError, Session, Shikumi};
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

/// marks part of round `number` as a job step on stderr, ended when the mark is dropped, so a job
/// recorded with `shikumi-bench cores` breaks down by round and by build: the round itself with
/// no `part`.
fn mark(number: u32, counted: bool, part: Option<&str>) -> crate::cores::Marked {
    crate::cores::Marked::start(step_name(number, counted, part))
}

fn step_name(number: u32, counted: bool, part: Option<&str>) -> Text {
    let kind = if counted { "counted " } else { "" };
    let name = match part {
        Some(part) => format!("{kind}round {number} {part}"),
        None => format!("{kind}round {number}"),
    };
    Text::new(name).expect("a round's name is never blank")
}

/// a part of a round outside its builds, marked as a job step inside the round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoundPart {
    /// the round's copies written, salted, locked and committed.
    Write,
    /// the copies' roots found and a placed run's directories placed, before the first build.
    Prepare,
    /// the round's Shikumi states read for an output two builds share, and a placed run's
    /// placement checked.
    Check,
    /// a reference copy's state, which a reference is planned of, copied before an edit changes
    /// it, inside the step that edits it.
    Copy,
    /// the round's reference builds, side by side, once its timed builds are done, and its
    /// records finished with their digests.
    References,
    /// the round's records, counts and Cargo paths written out.
    Records,
    /// the round's trees removed and what its builds added deleted.
    Clean,
}

impl RoundPart {
    #[cfg(test)]
    const ALL: [Self; 7] = [
        Self::Write,
        Self::Prepare,
        Self::Check,
        Self::Copy,
        Self::References,
        Self::Records,
        Self::Clean,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Prepare => "prepare",
            Self::Check => "check",
            Self::Copy => "reference copy",
            Self::References => "references",
            Self::Records => "records",
            Self::Clean => "clean",
        }
    }
}

/// a part of a bar outside its rounds, marked as a job step of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarPart {
    /// the command line read into a bar: the fixture generated, and each checkout's build of
    /// Shikumi and its toolchain found.
    Setup,
    /// the checkout's snapshot taken, Cargo's version read and each build's session opened.
    Open,
    /// each build's session closed.
    Close,
}

impl BarPart {
    pub fn name(self) -> &'static str {
        match self {
            Self::Setup => "bar setup",
            Self::Open => "bar open",
            Self::Close => "bar close",
        }
    }

    /// marks the part as a job step, ended when the mark is dropped.
    pub fn mark(self) -> crate::cores::Marked {
        crate::cores::Marked::start(Text::new(self.name()).expect("a bar part's name isn't blank"))
    }
}

/// a part of one timed build's step, marked as a job step inside it, so a reading names where
/// the step's wall went beside the build's own timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    /// a back-to-back row's lead edit written to the candidate's copy.
    LeadEdit,
    /// a back-to-back row's first build, untimed.
    Lead,
    /// a back-to-back row's timed edit written to the copy and the reference copy, the reference
    /// copy's state copied first if a reference is planned of it, the file checked as the build
    /// starts, and its digests kept.
    TimedEdit,
    /// the timed build: its timer's window, and what starts and ends the command around it.
    Timed,
    /// the wait after the timer for the worktree's owner to add what the build handed it.
    OwnerWait,
    /// the build's trace, its work products and its owners' adds read into the record's parts.
    Trace,
    /// a copy of the build's state database read for its outputs.
    Outputs,
    /// Cargo's compiled crates and incremental state checked against the scenario.
    CargoCheck,
    /// the record made and checked.
    Record,
    /// Cargo's untimed `--timings` builds of a copy of its own.
    Timings,
    /// the build's trace, and its lead's, kept beside the job's traces, and what the lead added.
    Keep,
}

impl Part {
    const ALL: [Self; 11] = [
        Self::LeadEdit,
        Self::Lead,
        Self::TimedEdit,
        Self::Timed,
        Self::OwnerWait,
        Self::Trace,
        Self::Outputs,
        Self::CargoCheck,
        Self::Record,
        Self::Timings,
        Self::Keep,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::LeadEdit => "lead edit",
            Self::Lead => "lead build",
            Self::TimedEdit => "timed edit",
            Self::Timed => "timed build",
            Self::OwnerWait => "owner wait",
            Self::Trace => "trace",
            Self::Outputs => "outputs",
            Self::CargoCheck => "cargo check",
            Self::Record => "record",
            Self::Timings => "timings",
            Self::Keep => "keep",
        }
    }

    /// what the time rule counts the part's wall as: the build a record times, the owner's work
    /// after it, the lead build its scenario needs first, or none of them, the job's own cost.
    fn measured(self) -> Option<crate::cores::Measured> {
        match self {
            Self::Timed => Some(crate::cores::Measured::Timed),
            Self::OwnerWait => Some(crate::cores::Measured::OwnerWait),
            Self::Lead => Some(crate::cores::Measured::Lead),
            Self::LeadEdit
            | Self::TimedEdit
            | Self::Trace
            | Self::Outputs
            | Self::CargoCheck
            | Self::Record
            | Self::Timings
            | Self::Keep => None,
        }
    }
}

/// what the time rule counts the job step named `name` as: a build's part, by the name
/// [`part_name`] gives it, or none for every other step.
pub fn measured(name: &str) -> Option<crate::cores::Measured> {
    let (_, part) = name.rsplit_once(": ")?;
    Part::ALL
        .into_iter()
        .find(|candidate| candidate.name() == part)?
        .measured()
}

/// what `part` of the build step named `step` is named as a job step.
fn part_name(step: &Text, part: Part) -> Text {
    Text::new(format!("{step}: {}", part.name())).expect("a part's name isn't blank")
}

/// the parts of one build step, marked in turn: the step moves from part to part, so a part ends
/// as the next starts, and the last ends when the parts are dropped, however the step ends. a
/// step with no name, as a measurement outside the bar has, marks none.
pub(crate) struct Parts<M = crate::cores::Marked> {
    step: Option<Text>,
    start: fn(Text) -> M,
    current: Option<M>,
}

impl Parts {
    pub(crate) fn of(step: &Text) -> Self {
        Self::with(Some(step), crate::cores::Marked::start)
    }

    pub(crate) fn unmarked() -> Self {
        Self::with(None, crate::cores::Marked::start)
    }
}

impl<M> Parts<M> {
    fn with(step: Option<&Text>, start: fn(Text) -> M) -> Self {
        Self {
            step: step.cloned(),
            start,
            current: None,
        }
    }

    pub(crate) fn next(&mut self, part: Part) {
        let Some(step) = &self.step else { return };
        // the part before ends first: one that ended after this one started would read as
        // holding it.
        drop(self.current.take());
        self.current = Some((self.start)(part_name(step, part)));
    }
}

/// what a step of a round is named as a job step, a build by its scenario and its candidate.
fn step_part(step: RoundStep, candidate: &dyn Fn(Side) -> String) -> String {
    match step {
        RoundStep::Edit(scenario) => format!("edit {}", scenario.name()),
        RoundStep::Flush => "flush".to_owned(),
        RoundStep::Time(scenario, side) => format!("build {} {}", scenario.name(), candidate(side)),
    }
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
    let opening = BarPart::Open.mark();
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
            let (snapshot, edits) = shikumi_parallel::blocking(move || {
                let snapshot = checkout.snapshot(&commit)?;
                let edits = checkout.edits(&snapshot)?;
                Ok::<_, checkout::CheckoutError>((snapshot, edits))
            })
            .await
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
    let job = crate::cores::JobVar::from_env();
    if job.is_none() {
        eprintln!("bar: not under `cores record`, so no build is counted in a cgroup of its own");
    }
    drop(opening);
    for round in 0..bar.rounds + bar.counted_rounds {
        let counted = round >= bar.rounds;
        let dir = bar.work_dir.join(format!("round-{round}"));
        let trees = Trees::new(&dir, shikumi.len(), bar.cargo_paths && !counted);
        let _round = mark(round, counted, None);
        let part = |part: RoundPart| mark(round, counted, Some(part.name()));
        // a round's trees are its own once they're written, since writing refuses a directory
        // that isn't empty: from there it's cleaned however it ends.
        let written = {
            let _write = part(RoundPart::Write);
            write_round(bar, &sessions, &trees, &mut measuring, round).await?
        };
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
                job: job.as_ref(),
            };
            let (rows, counts, paths) =
                measure_round(&run, &written, round, &trees, counted, &mut ran).await?;
            let checking = part(RoundPart::Check);
            // a round counts only if no Shikumi build found another's outputs in the store.
            backend::distinct_outputs(&trees.state).await?;
            // a placed run's rounds count only if what was placed landed where it was placed.
            bar.placement.check(
                round,
                &trees.shikumi[0].join(&written.workspace),
                &trees.state[0],
            )?;
            drop(checking);
            let referencing = part(RoundPart::References);
            let records = finish_rows(&shikumi, rows, &mut ran, &trees).await?;
            drop(referencing);
            let _records = part(RoundPart::Records);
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
        let clean = part(RoundPart::Clean);
        let ended = crate::store::end_job(&dir, measured, ran).await;
        let placement = bar.placement.clone();
        let placed = shikumi_parallel::blocking(move || placement.clean(round))
            .await
            .map_err(|e| format!("removing round {round}'s placed directories: {e}"));
        drop(clean);
        ended?;
        placed?;
    }
    let _closing = BarPart::Close.mark();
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
            side_by_side(
                trees
                    .shikumi
                    .iter()
                    .zip(&trees.reference)
                    .zip(sessions)
                    .flat_map(|((tree, reference), session)| {
                        [session.lock(tree), session.lock(reference)]
                    }),
            )
            .await?;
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
    side_by_side(trees.all().map(|tree| {
        let tree = tree.to_owned();
        async move { repository(&tree).await }
    }))
    .await?;
    Ok(round)
}

/// runs each of `jobs` as a task of its own, side by side, and once every one has ended gives back
/// the error of the first in their order that failed, so which error a run reports doesn't hang
/// on which job finished first.
async fn side_by_side<F>(jobs: impl IntoIterator<Item = F>) -> Result<(), String>
where
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    let mut running = tokio::task::JoinSet::new();
    for (at, job) in jobs.into_iter().enumerate() {
        running.spawn(async move { (at, job.await) });
    }
    let mut first: Option<(usize, String)> = None;
    while let Some(ended) = running.join_next().await {
        let (at, result) =
            ended.unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        if let Err(error) = result
            && first.as_ref().is_none_or(|(before, _)| at < *before)
        {
            first = Some((at, error));
        }
    }
    first.map_or(Ok(()), |(_, error)| Err(error))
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
    shikumi_parallel::blocking(move || {
        checkout::graph(&unit_graph, &metadata, &tree, &snapshot, &edits)
    })
    .await
    .map_err(|e| e.to_string())
}

/// where round `number`'s files of `candidate`'s build of `scenario` are kept in the job's
/// `traces`, before each file's own ending. a counted round's builds were slowed by every call
/// the counter heard, so their names say so, and no one reads their times as a timed round's.
pub(crate) fn kept_as(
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
    let (path, text) = (
        to.to_owned(),
        format!("lead edit {lead}\ntimed edit {timed}\ntimed build {timed}\n"),
    );
    shikumi_parallel::blocking(move || std::fs::write(path, text))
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
        let (source, copy) = (from.clone(), to.clone());
        match shikumi_parallel::blocking(move || std::fs::copy(source, copy)).await {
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
    /// the job's cgroup each timed build's step is counted under, when the bar runs under
    /// `cores record`.
    job: Option<&'a crate::cores::JobVar>,
}

/// times round `number`'s builds, noting in `ran` each worktree and build as it starts them and
/// what their builds added as it gathers it, so the round is cleaned however it ends. its rows
/// come back waiting on the reference builds their records are held to.
async fn measure_round(
    run: &Run<'_>,
    round: &Round,
    number: u32,
    trees: &Trees,
    counted: bool,
    ran: &mut crate::store::Ran,
) -> Result<(Rows, Vec<Counted>, Vec<CargoPath>), String> {
    let Run {
        bar,
        shikumi,
        sessions,
        isolation,
        cargo,
        job: _,
    } = *run;
    let preparing = mark(number, counted, Some(RoundPart::Prepare.name()));
    let model = round.fixture.model().map_err(|e| e.to_string())?;
    let mut shikumi_roots = Vec::new();
    let mut reference_roots = Vec::new();
    for (trees, roots) in [
        (&trees.shikumi, &mut shikumi_roots),
        (&trees.reference, &mut reference_roots),
    ] {
        for tree in trees {
            let workspace = tree.join(&round.workspace);
            let root = shikumi_parallel::blocking(move || std::fs::canonicalize(workspace))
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
        shikumi_parallel::blocking(move || placement.place(number, &root, &at))
            .await
            .map_err(|e| format!("placing round {number}'s directories: {e}"))?;
    }
    drop(preparing);
    let mut rows = Rows::new(&trees.reference, &round.workspace, &reference_roots);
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
    let copying = || mark(number, counted, Some(RoundPart::Copy.name()));
    // the back-to-back scenario whose items each build's reference copy has.
    let mut referenced: Vec<Option<Scenario>> = vec![None; shikumi.len()];
    for step in round_steps(number, shikumi.len()) {
        let candidate = |side: Side| match side {
            Side::Cargo => "cargo".to_owned(),
            Side::Shikumi(at) => shikumi[at]
                .run
                .built
                .as_ref()
                .map_or_else(|| at.to_string(), crate::identity::Built::name),
        };
        let name = step_name(number, counted, Some(&step_part(step, &candidate)));
        let (scenario, side) = match step {
            RoundStep::Edit(scenario) => {
                let _step = crate::cores::Marked::start(name);
                let edit = scenario
                    .edit()
                    .expect("an edit step is an editing scenario's");
                let (path, contents) = round.source.patch(edit, applied);
                let written = path.clone();
                for at in 0..shikumi.len() {
                    ran.worktrees.extend(rows.changing(at, copying).await?);
                }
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
                continue;
            }
            RoundStep::Flush => {
                crate::measure::flush_step(name).await;
                continue;
            }
            RoundStep::Time(scenario, side) => (scenario, side),
        };
        // under `cores record` a timed build is counted in a cgroup of its own, which the reading
        // gives an exact row; its start and end write to the cgroup filesystem, so both run on
        // the blocking pool.
        let mut parts = Parts::of(&name);
        let step = match run.job.cloned() {
            Some(job) => {
                shikumi_parallel::blocking(move || crate::cores::Marked::counted(name, &job)).await
            }
            None => crate::cores::Marked::start(name),
        };
        let built = async {
            // a back-to-back row's first build follows an edit of this candidate's copy, and its
            // timed build follows another at once. each adds an item to the edit's file the
            // workspace never had, so neither is of a state an earlier build made, which Shikumi
            // would reuse.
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
                    parts.next(Part::LeadEdit);
                    let lead_edit = match append(&file, &item(edit, scenario, "lead")).await {
                        Ok(digest) => digest,
                        Err(error) => return Err(kept(ran, trees, error)),
                    };
                    parts.next(Part::Lead);
                    let lead = match side {
                        Side::Cargo => {
                            lead_cargo(bar, isolation, &cargo_root, scenario).await?;
                            None
                        }
                        Side::Shikumi(at) => {
                            let name = crate::record::Scenario::name(scenario);
                            let trace = trees.dir.join(format!("trace-{at}-{name}-lead.jsonl"));
                            ran.traces.push(trace.clone());
                            backend::lead(
                                &shikumi[at],
                                &shikumi_roots[at],
                                &trees.state[at],
                                &trace,
                            )
                            .await?;
                            Some(trace)
                        }
                    };
                    parts.next(Part::TimedEdit);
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
                        ran.worktrees.extend(rows.changing(at, copying).await?);
                        let reference = trees.reference[at].join(&path);
                        append(&reference, &item(edit, scenario, "lead")).await?;
                        append(&reference, &timed).await?;
                    }
                    lead
                }
                None => None,
            };
            let candidate = candidate(side);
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
            let (row, counted_by, run_identity) = match side {
                Side::Cargo => {
                    let (measurement, compiled, counted_by) =
                        cargo_row(bar, isolation, &cargo_root, scenario, counted, &mut parts)
                            .await?;
                    parts.next(Part::CargoCheck);
                    cargo_check(&cargo_root, scenario, compiled, expected).await?;
                    parts.next(Part::Record);
                    let measured = Measured {
                        scenario,
                        incremental: true,
                        iteration: number,
                        measurement,
                        compiled,
                        expected,
                    };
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
                        parts.next(Part::Timings);
                        let root = timings.join(&round.workspace);
                        // the copy follows Cargo's own: a back-to-back row's first build, then the
                        // item the timed build was of.
                        if let Some(edit) = scenario.back_to_back() {
                            let (path, _) = round.source.patch(edit, applied);
                            append(&timings.join(&path), &item(edit, scenario, "lead")).await?;
                            lead_cargo(bar, isolation, &root, scenario).await?;
                            append(&timings.join(&path), &item(edit, scenario, "timed")).await?;
                        }
                        let (wall_ns, html) =
                            cargo_timings(bar, isolation, &root, scenario).await?;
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
                    (Made::Done(record), counted_by, &cargo_run)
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
                    let row = backend::row(
                        &shikumi[at],
                        &sessions[at],
                        &job,
                        &mut lineages[at],
                        &mut parts,
                    )
                    .await;
                    parts.next(Part::Keep);
                    if bar.traces.is_some() {
                        keep_trace(job.trace, Path::new(&format!("{kept_at}.jsonl"))).await?;
                    }
                    let row = match row {
                        Ok(row) => row,
                        Err(backend::RowError::Refused(why)) => return Err(kept(ran, trees, why)),
                        Err(other) => return Err(other.into()),
                    };
                    ran.added.extend(row.added);
                    // the timed build's wait outlasts the first build's owner too, so the lead's
                    // owner traces are whole by now.
                    if let Some(lead) = &lead {
                        ran.added.extend(backend::added_by(lead).await?);
                        if bar.traces.is_some() {
                            keep_trace(lead, Path::new(&format!("{kept_at}-lead.jsonl"))).await?;
                        }
                    }
                    let [_, trace] = backend::row_traces(&trace);
                    let place = Place {
                        state: trees.dir.join(format!("reference-state-{at}-{name}")),
                        trace,
                        copy: trees.dir.join(format!("reference-{at}-{name}")),
                    };
                    (
                        Made::Waiting(at, row.record, place),
                        row.counts,
                        &shikumi[at].run,
                    )
                }
            };
            if let Some(counted_by) = counted_by {
                let candidate = match &row {
                    Made::Done(record) => record.candidate(),
                    Made::Waiting(_, pending, _) => pending.candidate(),
                };
                counts.push(Counted::new(
                    run_identity,
                    round.fixture.clone(),
                    shikumi[0].selection,
                    scenario,
                    candidate.clone(),
                    expected,
                    counted_by,
                ));
            }
            match row {
                Made::Done(record) => rows.done(record),
                Made::Waiting(at, pending, place) => rows.waiting(at, pending, place),
            }
            Ok::<_, String>(())
        }
        .await;
        // the last part ends inside the step, before its cgroup is read.
        drop(parts);
        shikumi_parallel::blocking(move || step.finish()).await;
        built?;
    }
    Ok((rows, counts, paths))
}

/// a row as its build's step leaves it: Cargo's record, made, or a Shikumi build's at `at`, waiting
/// on its reference, with where that reference would go.
enum Made {
    Done(Record),
    Waiting(usize, Pending, Place),
}

/// builds the references `rows` wait on, side by side, as many at once as this process may use
/// cores, and finishes their records, noting what the builds added in `ran`. a record a digest
/// refuses keeps its round, as one refused as it was timed does.
async fn finish_rows(
    shikumi: &[Shikumi],
    mut rows: Rows,
    ran: &mut crate::store::Ran,
    trees: &Trees,
) -> Result<Vec<Record>, String> {
    let limit = std::thread::available_parallelism().unwrap_or(std::num::NonZeroUsize::MIN);
    let (added, built) = rows
        .build(limit, |planned| {
            let (shikumi, planned) = (shikumi[planned.at].clone(), planned.clone());
            async move {
                backend::reference(
                    &shikumi,
                    &planned.root,
                    planned.executor,
                    &planned.place.state,
                    &planned.place.trace,
                )
                .await
            }
        })
        .await;
    ran.added.extend(added);
    built?;
    match rows.records() {
        Ok(records) => Ok(records),
        Err(RowError::Refused(why)) => Err(kept(ran, trees, why)),
        Err(other) => Err(other.into()),
    }
}

/// a round's rows in the order they were timed, each Shikumi row's record waiting on the reference
/// build of the state its build was of. the round builds them with [`Rows::build`] once its timed
/// builds are done, so none runs beside one. a Shikumi build's reference copy moves on with the
/// round's edits, so the state a reference is planned of is copied before an edit changes it, and
/// the reference builds the copy: what its timed build saw, whenever it runs.
struct Rows {
    /// the workspace's root, from each reference copy's.
    workspace: PathBuf,
    /// each Shikumi build's reference copy, at its index.
    live: Vec<Live>,
    planned: Vec<Planned>,
    rows: Vec<Row>,
}

/// a Shikumi build's reference copy as the round's edits have left it.
struct Live {
    tree: PathBuf,
    /// the workspace's root in it, canonical.
    root: PathBuf,
    /// the reference planned of the state it's in, if a row of that state needs one.
    planned: Option<usize>,
}

/// one reference build a round plans, of one state of one Shikumi build's reference copy, by the
/// first row of that state whose record needs it.
#[derive(Debug, Clone)]
struct Planned {
    at: usize,
    /// the workspace root it builds: its live copy's, until an edit is due to change that, and its
    /// copy's of the state after.
    root: PathBuf,
    executor: Executor,
    place: Place,
    digest: Option<shikumi_contract::Sha256>,
}

/// where a planned reference keeps its state and its trace, and the copy of its state, if an edit
/// moves its live copy on before it's built.
#[derive(Debug, Clone)]
struct Place {
    state: PathBuf,
    trace: PathBuf,
    copy: PathBuf,
}

enum Row {
    Done(Record),
    /// a Shikumi row's record, and the reference it's held to, if it's held to one.
    Waiting(Pending, Option<usize>),
}

impl Rows {
    /// a round's rows, none yet, its Shikumi builds' reference copies at `trees`, each with its
    /// canonical root at `roots`, `workspace` from the copy's.
    fn new(trees: &[PathBuf], workspace: &Path, roots: &[PathBuf]) -> Self {
        Self {
            workspace: workspace.to_owned(),
            live: trees
                .iter()
                .zip(roots)
                .map(|(tree, root)| Live {
                    tree: tree.clone(),
                    root: root.clone(),
                    planned: None,
                })
                .collect(),
            planned: Vec::new(),
            rows: Vec::new(),
        }
    }

    fn done(&mut self, record: Record) {
        self.rows.push(Row::Done(record));
    }

    /// the row of Shikumi build `at`, of the state its reference copy is in, whose reference is
    /// planned at `place` if it needs one and none of that state is planned yet.
    fn waiting(&mut self, at: usize, pending: Pending, place: Place) {
        let reference = pending.needs_reference().then(|| {
            let live = &mut self.live[at];
            *live.planned.get_or_insert_with(|| {
                self.planned.push(Planned {
                    at,
                    root: live.root.clone(),
                    executor: pending.reference_executor(),
                    place,
                    digest: None,
                });
                self.planned.len() - 1
            })
        });
        self.rows.push(Row::Waiting(pending, reference));
    }

    /// readies Shikumi build `at`'s reference copy for a change: the state a reference unbuilt yet
    /// is planned of is copied first, under the mark `mark` starts, and the copy's canonical root
    /// comes back, a worktree the round's builds will use.
    async fn changing<M>(
        &mut self,
        at: usize,
        mark: impl FnOnce() -> M,
    ) -> Result<Option<PathBuf>, String> {
        let live = &mut self.live[at];
        let Some(id) = live.planned.take() else {
            return Ok(None);
        };
        let planned = &mut self.planned[id];
        if planned.digest.is_some() {
            return Ok(None);
        }
        let _copying = mark();
        let (from, to, workspace) = (
            live.tree.clone(),
            planned.place.copy.clone(),
            self.workspace.clone(),
        );
        let root = shikumi_parallel::blocking(move || {
            copy_tree(&from, &to)
                .map_err(|e| format!("copying {} to {}: {e}", from.display(), to.display()))?;
            let root = to.join(workspace);
            std::fs::canonicalize(&root).map_err(|e| format!("finding {}: {e}", root.display()))
        })
        .await?;
        planned.root = root.clone();
        Ok(Some(root))
    }

    /// builds every planned reference not built yet with `build`, side by side, at most `limit` at
    /// once. it gives back every store path the builds that finished added, beside the first
    /// failure in their order, once every build has ended.
    async fn build<F, B>(
        &mut self,
        limit: std::num::NonZeroUsize,
        build: F,
    ) -> (Vec<String>, Result<(), String>)
    where
        F: Fn(&Planned) -> B,
        B: Future<Output = Result<(shikumi_contract::Sha256, Vec<String>), String>>
            + Send
            + 'static,
    {
        let permits = Arc::new(tokio::sync::Semaphore::new(limit.get()));
        let mut running = tokio::task::JoinSet::new();
        for (id, planned) in self.planned.iter().enumerate() {
            if planned.digest.is_some() {
                continue;
            }
            let (job, permits) = (build(planned), permits.clone());
            running.spawn(async move {
                let _permit = permits
                    .acquire_owned()
                    .await
                    .expect("the round never closes its permits");
                (id, job.await)
            });
        }
        let mut added = Vec::new();
        let mut first: Option<(usize, String)> = None;
        while let Some(ended) = running.join_next().await {
            let (id, result) =
                ended.unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
            match result {
                Ok((digest, paths)) => {
                    self.planned[id].digest = Some(digest);
                    added.extend(paths);
                }
                Err(error) => {
                    if first.as_ref().is_none_or(|(before, _)| id < *before) {
                        first = Some((id, error));
                    }
                }
            }
        }
        (added, first.map_or(Ok(()), |(_, error)| Err(error)))
    }

    /// every row's record in the order they were timed, each held to its reference's digest and
    /// checked; the first a check refuses is the error.
    fn records(self) -> Result<Vec<Record>, RowError> {
        let Self { planned, rows, .. } = self;
        rows.into_iter()
            .map(|row| match row {
                Row::Done(record) => Ok(record),
                Row::Waiting(pending, reference) => {
                    let digest = reference
                        .map(|id| {
                            planned[id].digest.ok_or_else(|| {
                                RowError::Failed(format!(
                                    "the reference of {:?} was never built",
                                    pending.scenario()
                                ))
                            })
                        })
                        .transpose()?;
                    pending.finish(digest)
                }
            })
            .collect()
    }
}

/// copies the tree at `from` to `to`, which doesn't exist yet: each directory, each link as it
/// reads and each file by `std::fs::copy`, which keeps its permissions. the copy's files are its
/// own, since an edit rewrites or appends to a file where it is, which would reach a link.
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let (source, target) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&source, &target)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(std::fs::read_link(&source)?, &target)?;
        } else {
            std::fs::copy(&source, &target)?;
        }
    }
    Ok(())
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
        shikumi_parallel::blocking(move || {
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
    }

    /// runs `write` on each copy's root, each on the blocking pool beside the others.
    async fn write(
        &self,
        write: impl Fn(&Path) -> Result<(), String> + Send + Sync + 'static,
    ) -> Result<(), String> {
        let write = Arc::new(write);
        side_by_side(self.all().map(|tree| {
            let (tree, write) = (tree.to_owned(), write.clone());
            shikumi_parallel::blocking(move || write(&tree))
        }))
        .await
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
    shikumi_parallel::blocking(move || {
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
    let reading = path.to_owned();
    let now = shikumi_parallel::blocking(move || std::fs::read(reading))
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
    shikumi_parallel::blocking(move || {
        baseline::build(&cargo, &tree, selection, true, scenario, &isolation, false).map(drop)
    })
    .await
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
    shikumi_parallel::blocking(move || {
        baseline::timings(&cargo, &tree, selection, scenario, &isolation)
    })
    .await
    .map_err(|e: baseline::BaselineError| e.to_string())
}

/// one Cargo build of `tree`, incremental on, measured as the baseline measures one: its
/// measurement, the crates it compiled and its counts. it runs on the blocking pool, alone: its
/// CPU comes from `RUSAGE_CHILDREN`, which no other child is reaped into while no other job runs.
async fn cargo_row(
    bar: &Bar,
    isolation: &Isolation,
    tree: &Path,
    scenario: Scenario,
    counted: bool,
    parts: &mut Parts,
) -> Result<(crate::measure::Measurement, u32, Option<Counts>), String> {
    let (cargo, tree, isolation) = (bar.cargo.clone(), tree.to_owned(), isolation.clone());
    let selection = bar.shikumi[0].selection;
    parts.next(Part::Timed);
    shikumi_parallel::blocking(move || {
        baseline::build(
            &cargo, &tree, selection, true, scenario, &isolation, counted,
        )
    })
    .await
    .map_err(|e: baseline::BaselineError| e.to_string())
}

/// checks a Cargo row's build of `tree` as the baseline checks one: it compiled what `scenario`
/// rebuilds, `expected`, and a cold build left its incremental state.
async fn cargo_check(
    tree: &Path,
    scenario: Scenario,
    compiled: u32,
    expected: u32,
) -> Result<(), String> {
    let tree = tree.to_owned();
    shikumi_parallel::blocking(move || {
        baseline::check_compiled(scenario, compiled, expected)?;
        if scenario == Scenario::Cold {
            baseline::check_incremental(&tree, true)?;
        }
        Ok(())
    })
    .await
    .map_err(|e: baseline::BaselineError| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // the marks a bar writes on stderr for its rounds and their steps are step lines `cores read`
    // pairs: each reads back as written, and within a round each build's name is its own.
    #[test]
    fn the_bar_s_marks_parse_as_job_steps() {
        use crate::cores::{Edge, StepMark};
        let candidate = |side: Side| match side {
            Side::Cargo => "cargo".to_owned(),
            Side::Shikumi(at) => format!("shikumi-{at}"),
        };
        for counted in [false, true] {
            let steps = round_steps(3, 2);
            let mut names: Vec<Text> = std::iter::once(step_name(3, counted, None))
                .chain(RoundPart::ALL.map(|part| step_name(3, counted, Some(part.name()))))
                .chain(
                    steps
                        .iter()
                        .map(|&step| step_name(3, counted, Some(&step_part(step, &candidate)))),
                )
                .collect();
            for name in &names {
                for edge in [Edge::Start, Edge::End] {
                    let mark = StepMark {
                        edge,
                        name: name.clone(),
                        cgroup: None,
                        writeback: None,
                    };
                    assert_eq!(StepMark::parse(mark.line().as_bytes()), Some(mark));
                }
            }
            let builds = steps
                .iter()
                .filter(|step| matches!(step, RoundStep::Time(..)))
                .count();
            names.retain(|name| name.as_str().contains(" build "));
            names.sort();
            names.dedup();
            assert_eq!(names.len(), builds, "two builds of a round share a name");
        }
    }

    // a build step's parts are steps inside it that `cores read` pairs: each part of each build of
    // a round reads back as written, names the build it's part of, and is a name no other step of
    // the round has, so no part's marks pair with another's.
    #[test]
    fn every_part_of_a_build_reads_back_as_a_step_of_its_own() {
        use crate::cores::{Edge, StepMark};
        let candidate = |side: Side| match side {
            Side::Cargo => "cargo".to_owned(),
            Side::Shikumi(at) => format!("shikumi-{at}"),
        };
        let mut names = std::collections::BTreeSet::new();
        for part in RoundPart::ALL {
            names.insert(step_name(0, false, Some(part.name())));
        }
        for step in round_steps(0, 2) {
            let RoundStep::Time(..) = step else { continue };
            let build = step_name(0, false, Some(&step_part(step, &candidate)));
            names.insert(build.clone());
            for part in Part::ALL {
                let name = part_name(&build, part);
                assert!(name.as_str().starts_with(build.as_str()), "{name}");
                let mark = StepMark {
                    edge: Edge::Start,
                    name: name.clone(),
                    cgroup: None,
                    writeback: None,
                };
                assert_eq!(StepMark::parse(mark.line().as_bytes()), Some(mark));
                assert!(
                    names.insert(name.clone()),
                    "{name} is another step's name too"
                );
            }
        }
    }

    // the time rule reads a build's parts back from their steps' names, so each part's name, in a
    // counted round's build and an uncounted one's, reads back as what the rule counts it as.
    #[test]
    fn every_part_s_step_reads_back_as_what_the_time_rule_counts_it() {
        for counted in [false, true] {
            let build = step_name(0, counted, Some("build cold cargo"));
            for part in Part::ALL {
                assert_eq!(
                    measured(part_name(&build, part).as_str()),
                    part.measured(),
                    "{part:?}"
                );
            }
            assert_eq!(measured(build.as_str()), None);
        }
    }

    thread_local! {
        static MARKS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// a mark that logs its start and its end, as [`crate::cores::Marked`] writes them on stderr.
    struct Logged(Text);

    impl Logged {
        fn start(name: Text) -> Self {
            MARKS.with(|marks| marks.borrow_mut().push(format!("start {name}")));
            Self(name)
        }
    }

    impl Drop for Logged {
        fn drop(&mut self) {
            MARKS.with(|marks| marks.borrow_mut().push(format!("end {}", self.0)));
        }
    }

    // a step's parts leave none of its wall between them: each part ends before the next one
    // starts, with nothing in between, so the reading never nests one inside the one before it,
    // and the last ends with the step's parts, as a failure that drops them early does too. a
    // step with no name to mark under marks nothing.
    #[test]
    fn a_step_s_parts_end_each_as_the_next_starts_and_the_last_with_them() {
        let step = Text::new("round 0 build cold cargo").unwrap();
        let mut parts = Parts::with(Some(&step), Logged::start);
        parts.next(Part::Timed);
        parts.next(Part::CargoCheck);
        parts.next(Part::Record);
        drop(parts);
        let mut unmarked = Parts::with(None, Logged::start);
        unmarked.next(Part::Timed);
        drop(unmarked);
        let name = |part| part_name(&step, part).to_string();
        assert_eq!(
            MARKS.with(|marks| marks.take()),
            [
                format!("start {}", name(Part::Timed)),
                format!("end {}", name(Part::Timed)),
                format!("start {}", name(Part::CargoCheck)),
                format!("end {}", name(Part::CargoCheck)),
                format!("start {}", name(Part::Record)),
                format!("end {}", name(Part::Record)),
            ]
        );
    }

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
            let hold = shikumi_parallel::start_blocking(move || {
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

    // a round's copies are written side by side: each copy's write waits until every copy's has
    // started, which only writes that run at once all get past.
    #[test]
    fn a_round_s_copies_are_written_side_by_side() {
        let directory = tempfile::tempdir().unwrap();
        let trees = Trees::new(directory.path(), 2, true);
        let copies = trees.all().count();
        let started = Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
        let written = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(trees.write(move |tree| {
                let (count, all) = &*started;
                let mut count = count.lock().unwrap();
                *count += 1;
                all.notify_all();
                let (count, waited) = all
                    .wait_timeout_while(count, std::time::Duration::from_secs(10), |count| {
                        *count < copies
                    })
                    .unwrap();
                match waited.timed_out() {
                    true => Err(format!(
                        "{} was written with {} of {copies} copies' writes started",
                        tree.display(),
                        *count
                    )),
                    false => Ok(()),
                }
            }));
        assert_eq!(written, Ok(()));
    }

    // a round's locks and repositories go through `side_by_side`, so its jobs run at once: each
    // waits until every one has started, which only jobs that run together all get past.
    #[test]
    fn jobs_side_by_side_run_at_once() {
        let jobs = 4;
        let all = Arc::new(tokio::sync::Barrier::new(jobs));
        let reported = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(side_by_side((0..jobs).map(|at| {
                let all = all.clone();
                async move {
                    tokio::time::timeout(std::time::Duration::from_secs(10), all.wait())
                        .await
                        .map(drop)
                        .map_err(|_| format!("job {at} waited alone for the others to start"))
                }
            })));
        assert_eq!(reported, Ok(()));
    }

    // side by side, a run reports the first failure in the jobs' order whatever order they end
    // in, and only once every job has ended.
    #[test]
    fn jobs_side_by_side_report_the_first_failure_in_their_order() {
        let ended = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let jobs = [
            (0u64, Ok(())),
            (300, Err("second")),
            (0, Err("third")),
            (100, Ok(())),
        ]
        .map(|(after, result)| {
            let ended = ended.clone();
            async move {
                tokio::time::sleep(std::time::Duration::from_millis(after)).await;
                ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                result.map_err(str::to_owned)
            }
        });
        let reported = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(side_by_side(jobs));
        assert_eq!(reported, Err("second".to_owned()));
        assert_eq!(ended.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    /// a Shikumi row's record parts as a planted build gives them, the `iteration`th: a record the
    /// contract takes, its identity left for the pending record to fill.
    fn planted_parts(iteration: u32) -> crate::record::RecordParts {
        use crate::record::{Mechanism, RecordParts, RunIdentity, Transport};
        use serde_json::{from_value, json};
        let steps = Mechanism::DerivationPerUnit
            .required_steps(Scenario::LatencyFloor)
            .unwrap();
        RecordParts {
            started_at_unix_ms: 1_790_000_000_000 + u64::from(iteration),
            machine: from_value(json!({
                "name": "bench-host", "cpu_model": null, "logical_cpus": 16, "os": "linux",
                "arch": "x86_64"
            }))
            .unwrap(),
            nix: Some(
                from_value(json!({
                    "implementation": "lix",
                    "version": "2.95.1",
                    "environment": "host",
                    "settings": {
                        "sandbox": { "state": "set", "value": "enabled" },
                        "use_cgroups": { "state": "set", "value": false },
                        "max_jobs": { "state": "set", "value": 16 },
                        "cores": { "state": "set", "value": 0 }
                    },
                    "client_trust": "untrusted"
                }))
                .unwrap(),
            ),
            candidate: from_value(json!({
                "name": "shikumi", "version": "0.1.0", "mechanism": "derivation-per-unit"
            }))
            .unwrap(),
            run: RunIdentity {
                commit: crate::record::Commit::new("3a0bd5a0b432f2d07237e04e4c460cdd7939ce6d")
                    .unwrap(),
                repetition: 0,
                built: None,
                placement: None,
            },
            transport: Some(Transport::DaemonSocket),
            fixture: from_value(json!({
                "kind": "overhead", "shape": "chain", "units": 12, "action": "empty-output",
                "digest": "0".repeat(64)
            }))
            .unwrap(),
            scenario: Scenario::LatencyFloor,
            selection: None,
            incremental: None,
            iteration,
            slots: std::num::NonZeroU32::new(4),
            wall_time_ns: 1_500_000_000,
            cpu: from_value(json!({
                "scope": "job",
                "job": { "user_ns": 2_100_000_000u64, "system_ns": 350_000_000u64 },
                "machine": { "user_ns": 2_500_000_000u64, "system_ns": 400_000_000u64 }
            }))
            .unwrap(),
            buckets: steps
                .iter()
                .map(|step| {
                    from_value(json!({
                        "step": step, "count": 12, "total_ns": 30, "first_start_ns": 0,
                        "last_end_ns": 100
                    }))
                    .unwrap()
                })
                .collect(),
            covered_ns: 1_400_000_000,
            outcome: from_value(json!({
                "kind": "build", "built": 12, "skipped": 0, "expected_built": 12,
                "source_bytes_sent": 0, "output_bytes_sent": 1_200,
                "identity": { "kind": "seeded" }, "warm": null, "late": null,
                "critical_path": null, "owner_wait_ns": null, "trace_version": null
            }))
            .unwrap(),
            store_valid_paths: None,
            peak_memory_bytes: None,
        }
    }

    /// when a planted round builds its references: after each row, as a round did when each
    /// reference built inside its row's step, or once its timed builds are done, as the bar does.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Order {
        EachRow,
        AfterTimed,
    }

    /// what a planted round's reference builds saw.
    #[derive(Debug, Default)]
    struct Seen {
        /// the timed builds done so far.
        timed: std::sync::atomic::AtomicUsize,
        /// the timed builds done as each reference started.
        at_start: std::sync::Mutex<Vec<usize>>,
        running: std::sync::atomic::AtomicUsize,
        most_at_once: std::sync::atomic::AtomicUsize,
    }

    /// how a planted round's reference builds behave.
    #[derive(Debug, Clone, Copy)]
    struct Planting {
        /// the planned reference whose digest is planted wrong.
        wrong: Option<usize>,
        /// how long each reference build takes.
        slow: std::time::Duration,
        limit: std::num::NonZeroUsize,
    }

    /// a round of two Shikumi builds and Cargo through the steps the bar's round runs, its builds
    /// and reference builds planted, the reference copies real trees under `dir`: an edit appends
    /// to every copy's file and a back-to-back row to its own build's, as the bar's do, a timed
    /// build's outputs digest is its copy's file as the build reads it, and a reference's digest is
    /// the file in the root it builds. it calls [`Rows`] where [`measure_round`] and
    /// [`finish_rows`] do, building the references in `order`.
    async fn planted_round(
        dir: &Path,
        order: Order,
        planting: Planting,
        seen: Arc<Seen>,
    ) -> Result<Vec<Record>, String> {
        use std::sync::atomic::Ordering::SeqCst;
        let builds = 2;
        let trees: Vec<PathBuf> = (0..builds)
            .map(|at| dir.join(format!("reference-{at}")))
            .collect();
        for (at, tree) in trees.iter().enumerate() {
            std::fs::create_dir_all(tree).unwrap();
            std::fs::write(tree.join("lib.rs"), format!("base {at}\n")).unwrap();
        }
        let roots: Vec<PathBuf> = trees
            .iter()
            .map(|tree| std::fs::canonicalize(tree).unwrap())
            .collect();
        let append = |tree: &Path, text: &str| {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .append(true)
                .open(tree.join("lib.rs"))
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap();
        };
        let mut rows = Rows::new(&trees, Path::new(""), &roots);
        let build = |planned: &Planned| {
            let (root, id, seen) = (
                planned.root.clone(),
                planned.place.state.clone(),
                seen.clone(),
            );
            async move {
                seen.at_start.lock().unwrap().push(seen.timed.load(SeqCst));
                let now = seen.running.fetch_add(1, SeqCst) + 1;
                seen.most_at_once.fetch_max(now, SeqCst);
                tokio::time::sleep(planting.slow).await;
                let read = shikumi_parallel::blocking(move || std::fs::read(root.join("lib.rs")))
                    .await
                    .unwrap();
                seen.running.fetch_sub(1, SeqCst);
                let wrong = planting
                    .wrong
                    .is_some_and(|wrong| id.ends_with(format!("state-{wrong}")));
                let digest = match wrong {
                    true => shikumi_contract::Sha256::of(b"planted wrong"),
                    false => shikumi_contract::Sha256::of(&read),
                };
                Ok((digest, Vec::new()))
            }
        };
        let mut planned = 0;
        for (iteration, step) in (0u32..).zip(round_steps(0, builds)) {
            match step {
                RoundStep::Edit(scenario) => {
                    for at in 0..builds {
                        rows.changing(at, || ()).await?;
                    }
                    for tree in &trees {
                        append(tree, &format!("{scenario:?}\n"));
                    }
                }
                RoundStep::Flush => {}
                RoundStep::Time(_, Side::Cargo) => {
                    let mut line = crate::record::tests::valid();
                    line["iteration"] = serde_json::json!(iteration);
                    rows.done(Record::from_json_line(&line.to_string()).unwrap());
                }
                RoundStep::Time(scenario, Side::Shikumi(at)) => {
                    if scenario.back_to_back().is_some() {
                        rows.changing(at, || ()).await?;
                        append(
                            &trees[at],
                            &format!("{scenario:?} lead\n{scenario:?} timed\n"),
                        );
                    }
                    let outputs = shikumi_contract::Sha256::of(
                        &std::fs::read(trees[at].join("lib.rs")).unwrap(),
                    );
                    let pending = Pending::new(
                        planted_parts(iteration),
                        Some(outputs),
                        Executor::OwnedSandbox,
                    )
                    .unwrap();
                    seen.timed.fetch_add(1, SeqCst);
                    // a state's first row plans its reference, numbered in the order planned.
                    let place = Place {
                        state: dir.join(format!("state-{planned}")),
                        trace: dir.join(format!("trace-{planned}.jsonl")),
                        copy: dir.join(format!("copy-{planned}")),
                    };
                    let before = rows.planned.len();
                    rows.waiting(at, pending, place);
                    planned += rows.planned.len() - before;
                    if order == Order::EachRow {
                        let (_, built) = rows.build(planting.limit, build).await;
                        built?;
                    }
                }
            }
        }
        let (_, built) = rows.build(planting.limit, build).await;
        built?;
        rows.records().map_err(String::from)
    }

    fn planting() -> Planting {
        Planting {
            wrong: None,
            slow: std::time::Duration::ZERO,
            limit: std::num::NonZeroUsize::new(64).unwrap(),
        }
    }

    fn run_planted(order: Order, planting: Planting) -> (Result<Vec<Record>, String>, Arc<Seen>) {
        let directory = tempfile::tempdir().unwrap();
        let seen = Arc::new(Seen::default());
        let records = shikumi_testing::runtime().block_on(planted_round(
            directory.path(),
            order,
            planting,
            seen.clone(),
        ));
        (records, seen)
    }

    // the round's reference builds wait for its timed builds, however slow they are: a reference
    // planted slow starts only once every timed build is done, rather than holding up the next
    // one as a reference built in its row's step did, and they run side by side.
    #[test]
    fn slow_reference_builds_don_t_hold_up_the_round_s_timed_builds() {
        let slow = Planting {
            slow: std::time::Duration::from_millis(50),
            ..planting()
        };
        let (records, seen) = run_planted(Order::AfterTimed, slow);
        let timed = seen.timed.load(std::sync::atomic::Ordering::SeqCst);
        let at_start = seen.at_start.lock().unwrap().clone();
        assert!(records.is_ok(), "{records:?}");
        assert!(
            at_start.len() > 1,
            "the round planned {} references",
            at_start.len()
        );
        assert!(
            at_start.iter().all(|&done| done == timed),
            "a reference build started with only {at_start:?} of the {timed} timed builds done"
        );
        assert_eq!(
            seen.most_at_once.load(std::sync::atomic::Ordering::SeqCst),
            at_start.len(),
            "the round's references didn't all run at once"
        );
        // the order a reference built inside its row's step ran in: a reference started before
        // the round's later timed builds, which waited for it.
        let (_, seen) = run_planted(Order::EachRow, slow);
        assert!(
            seen.at_start
                .lock()
                .unwrap()
                .iter()
                .any(|&done| done < timed),
            "a reference built after each row started with every timed build done"
        );
    }

    // no more of a round's references run at once than the limit it's given.
    #[test]
    fn a_round_s_references_run_no_more_at_once_than_its_limit() {
        let limited = Planting {
            slow: std::time::Duration::from_millis(20),
            limit: std::num::NonZeroUsize::new(2).unwrap(),
            ..planting()
        };
        let (records, seen) = run_planted(Order::AfterTimed, limited);
        assert!(records.is_ok(), "{records:?}");
        assert_eq!(
            seen.most_at_once.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
    }

    // a reference built once the round's timed builds are done gives every record what one built
    // in its row's step gave: the same fields, its digest included, which is its timed build's own,
    // since each reference builds the state its timed build saw, copied before an edit changed it.
    #[test]
    fn records_held_to_references_built_after_the_timed_builds_equal_those_built_after_each_row() {
        let (each_row, _) = run_planted(Order::EachRow, planting());
        let (after, _) = run_planted(Order::AfterTimed, planting());
        let after = after.unwrap();
        assert_eq!(each_row.unwrap(), after);
        let shikumi = round_steps(0, 2)
            .iter()
            .filter(|step| matches!(step, RoundStep::Time(_, Side::Shikumi(_))))
            .count();
        let compared = after
            .iter()
            .filter(|record| {
                record.candidate().mechanism == crate::record::Mechanism::DerivationPerUnit
            })
            .count();
        assert_eq!(compared, shikumi, "a Shikumi row's record went missing");
    }

    // a reference whose digest differs from its rows' outputs fails their record, whenever the
    // round builds it, and keeps the round as a refusal.
    #[test]
    fn a_planted_reference_mismatch_fails_its_record_in_either_order() {
        for order in [Order::EachRow, Order::AfterTimed] {
            let wrong = Planting {
                wrong: Some(3),
                ..planting()
            };
            let (records, _) = run_planted(order, wrong);
            let error = records.expect_err("a record held to a wrong digest was taken");
            assert!(
                error.contains("differs from the reference"),
                "{order:?}: {error}"
            );
        }
    }
}
