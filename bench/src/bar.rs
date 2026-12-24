//! `shikumi-bench bar`, the user's bar, whose rounds docs/bench/bar.md describes: up to two
//! Shikumi builds beside one Cargo, each in a copy and a state of its own, compared under the same
//! load within each round.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use shikumi_contract::{Identifier, Text};
use shikumi_derivation::StoreDir;
use shikumi_sandbox::count::Counts;
use shikumi_trace::Executor;

use crate::backend::{self, Job, Pending, RowError, Session, Shikumi};
use crate::baseline::{self, BACK_TO_BACK, CargoTools, Isolation, Measured, SEQUENCE};
use crate::cargo_path::CargoPath;
use crate::cores::say;
use crate::counts::Counted;
use crate::fixture::checkout::{self, Checkout, EditFile, Graph, Snapshot};
use crate::record::{
    Candidate, CheckoutEdit, Fixture, Mechanism, OwnShape, Record, Scenario, ShortStart,
};
use shikumi_closed::ClosedSet;
use shikumi_fixtures::rust_workspace::{Edit, Edits, RustWorkspace, RustWorkspaceParams};

/// the rows that each build a copy of the round's fixture of their own, with a state of their
/// own, in the order a round times them, after the rest.
pub const OWN_COPY: [Scenario; 7] = [
    Scenario::EditAfterCold,
    Scenario::NoOpAfterCold,
    Scenario::EditBesideOwnerCopy,
    Scenario::SecondWorktreeCold,
    Scenario::PublicSignatureShortMemory,
    Scenario::ColdNearReserve,
    Scenario::PublicSignatureNearReserve,
];

/// the rows a round times only when they're asked for by name. a row near the reserve holds the
/// machine's memory down for its build, which no campaign does unasked.
pub const ON_REQUEST: [Scenario; 2] = [
    Scenario::ColdNearReserve,
    Scenario::PublicSignatureNearReserve,
];

/// every row a round times, in the order it times them: the cold build and the edit loop after
/// it, the edits built back to back, then the rows in copies of their own.
pub const ROWS: [Scenario; SEQUENCE.len() + BACK_TO_BACK.len() + OWN_COPY.len()] = rows();

const fn rows() -> [Scenario; SEQUENCE.len() + BACK_TO_BACK.len() + OWN_COPY.len()] {
    let mut rows = [Scenario::Cold; SEQUENCE.len() + BACK_TO_BACK.len() + OWN_COPY.len()];
    let mut at = 0;
    while at < rows.len() {
        rows[at] = if at < SEQUENCE.len() {
            SEQUENCE[at]
        } else if at < SEQUENCE.len() + BACK_TO_BACK.len() {
            BACK_TO_BACK[at - SEQUENCE.len()]
        } else {
            OWN_COPY[at - SEQUENCE.len() - BACK_TO_BACK.len()]
        };
        at += 1;
    }
    rows
}

/// writes a copy of a round's fixture at the path it's given, which doesn't exist yet or is
/// empty. it's the one way every copy of a round is written, its own copies' included.
type Writer = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

/// what a bar measurement runs.
#[derive(Debug, Clone)]
pub struct Bar {
    pub fixture: BarFixture,
    pub rounds: u32,
    /// rounds after the timed ones whose builds are counted rather than timed, each giving one
    /// [`Counted`] line per build.
    pub counted_rounds: u32,
    /// how long after the first round started another one, timed or counted, may still start. with
    /// none, every round runs.
    pub start_within: Option<Duration>,
    /// the Cargo and rustc Cargo's side builds with, the first Shikumi build's toolchain's.
    pub cargo: CargoTools,
    pub work_dir: PathBuf,
    /// the Shikumi builds timed, at least one. every one builds the same selection with the same
    /// slots, so each is paired with the same Cargo build.
    pub shikumi: Vec<Shikumi>,
    /// where each Shikumi build's trace is kept, as `round-<n>-<scenario>-<candidate>.jsonl`,
    /// failed or not, the candidate named as its rows name it. without it, each goes with its
    /// round's work directory.
    pub traces: Option<PathBuf>,
    /// where each timed round appends a manifest of each Shikumi build's sessions after each row
    /// of [`SEQUENCE`], once the build's step and its owner are done, as
    /// [`crate::session_files::take`] reads them. with none, it takes none.
    pub session_manifests: Option<PathBuf>,
    /// whether each timed round builds Cargo's side again, untimed, with `--timings`, in a copy of
    /// its own, for Cargo's critical path, a [`CargoPath`] line per build.
    pub cargo_paths: bool,
    /// the rows each round times, in [`ROWS`]' order, as [`rows_under`] gives them.
    pub rows: Vec<Scenario>,
    /// the executor every Shikumi build is timed under. its reference builds with the other.
    pub executor: Executor,
    pub additions: Additions,
    /// the memory filesystem the builds' memory root is on, which each round's end sweeps.
    pub memory: PathBuf,
    /// the isolation every Cargo build of the bar runs under, made by the caller from the command
    /// line.
    pub isolation: Isolation,
}

/// whether round `round` may start `since` the first one did, under the bar's `within`. the first
/// always may, and a round once started is never cut short.
fn may_start(round: u32, since: Duration, within: Option<Duration>) -> bool {
    round == 0 || within.is_none_or(|within| since < within)
}

/// what becomes of the store paths a bar's rounds added.
#[derive(Debug, Clone)]
pub enum Additions {
    /// the bar deletes them as it ends, in one call.
    Deleted {
        /// the disk no round may fill to, if there is one. room is made by deleting what the rounds
        /// so far added.
        stop: Option<DiskStop>,
    },
    /// they stay in the store, unrooted, each in its round's list, for a caller whose one delete
    /// takes them with its other paths.
    Left,
}

impl Additions {
    fn stop(&self) -> Option<&DiskStop> {
        match self {
            Self::Deleted { stop } => stop.as_ref(),
            Self::Left => None,
        }
    }
}

/// the disk the bar stops on. no round starts that would take the filesystem `at` is on to
/// `used` bytes in use, as `df` counts them, from what `read` says of it, [`blocks_at`] for a
/// bar.
#[derive(Debug, Clone)]
pub struct DiskStop {
    pub at: PathBuf,
    pub used: u64,
    pub read: fn(&Path) -> Result<Blocks, String>,
}

/// a filesystem's blocks, as statvfs counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocks {
    pub total: u64,
    pub free: u64,
    /// what an unprivileged writer may still use, which is fewer than `free` by what the
    /// filesystem keeps back.
    pub available: u64,
    /// one block's bytes.
    pub size: u64,
}

impl Blocks {
    /// the bytes in use, as `df` gives its used: the blocks less the free ones.
    fn in_use(self) -> u64 {
        self.total
            .saturating_sub(self.free)
            .saturating_mul(self.size)
    }
}

/// the blocks of the filesystem `path` is on, read now.
pub fn blocks_at(path: &Path) -> Result<Blocks, String> {
    let stat = rustix::fs::statvfs(path)
        .map_err(|e| format!("reading the space on {}: {e}", path.display()))?;
    Ok(Blocks {
        total: stat.f_blocks,
        free: stat.f_bfree,
        available: stat.f_bavail,
        size: stat.f_frsize,
    })
}

/// what a flush before a round freed: the store paths the rounds before it had gathered, and
/// the disk's bytes in use either side of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flush {
    pub paths: usize,
    pub bytes: u64,
    pub used_before: u64,
    pub used_after: u64,
}

impl DiskStop {
    /// whether round `round`, expected to add `expected` bytes, may start, the disk read now.
    /// where it would reach the stop, `flush` deletes what the rounds before it gathered, giving
    /// how many paths and bytes that was, and the disk is read again. the round is refused only if
    /// it would still reach the stop. a flush pays the daemon's sweep of the store's links, so the
    /// bar flushes only when the disk needs it, and ends with its one delete otherwise.
    async fn before<F>(
        &self,
        round: u32,
        expected: u64,
        flush: impl FnOnce() -> F,
    ) -> Result<Option<Flush>, String>
    where
        F: Future<Output = Result<(usize, u64), String>>,
    {
        let used_before = (self.read)(&self.at)?.in_use();
        if !self.reached(used_before, expected) {
            return Ok(None);
        }
        let (paths, bytes) = flush().await?;
        let used_after = (self.read)(&self.at)?.in_use();
        if self.reached(used_after, expected) {
            return Err(format!(
                "round {round} doesn't start: {} has {used_after} bytes in use after deleting the {paths} \
                 store paths the rounds before it added, and the round is expected to add {expected}, \
                 reaching the stop at {}",
                self.at.display(),
                self.used
            ));
        }
        Ok(Some(Flush {
            paths,
            bytes,
            used_before,
            used_after,
        }))
    }

    /// the disk's bytes in use, read now, if they're at the stop or past it.
    pub(crate) fn passed(&self) -> Result<Option<u64>, String> {
        let used = (self.read)(&self.at)?.in_use();
        Ok(self.reached(used, 0).then_some(used))
    }

    /// whether `used` bytes in use and `expected` more reach the stop.
    fn reached(&self, used: u64, expected: u64) -> bool {
        used.saturating_add(expected) >= self.used
    }
}

/// the bytes the store paths `paths` take on disk, each file's blocks counted once. a path
/// that's gone counts nothing.
fn store_bytes(paths: &[String]) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let mut seen = std::collections::HashSet::new();
    let mut bytes = 0;
    let mut pending: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    while let Some(path) = pending.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if seen.insert((meta.dev(), meta.ino())) {
            bytes += meta.blocks().saturating_mul(512);
        }
        if meta.is_dir()
            && let Ok(entries) = std::fs::read_dir(&path)
        {
            pending.extend(entries.filter_map(|entry| entry.ok().map(|entry| entry.path())));
        }
    }
    bytes
}

/// the rows a bar whose builds run under `executor` times, of those `chosen`, or every row it has
/// where none is. the rows in copies of their own measure an owner's work and the memory root,
/// which a build of derivations has neither of, so it has none of them.
pub fn rows_under(executor: Executor, chosen: &[Scenario]) -> Result<Vec<Scenario>, String> {
    let rows = rows_chosen(chosen)?;
    let own = |row: &&Scenario| OWN_COPY.contains(*row);
    match executor {
        Executor::OwnedSandbox => Ok(rows),
        Executor::Derivation => match rows.iter().find(own).filter(|_| !chosen.is_empty()) {
            Some(row) => Err(format!(
                "{} measures what only the owned sandbox has, so a bar of derivations doesn't run \
                 it",
                row.name()
            )),
            None => Ok(rows.iter().filter(|row| !own(row)).copied().collect()),
        },
    }
}

/// the rows a round times, from those `chosen`, in [`ROWS`]' order, or every row where none is
/// chosen. a row in the round's own copy starts from what the rows before it left there, so one
/// may be chosen only with every row before it in that copy. the cold row always runs, since the
/// rows in a copy of their own measure against it, a short-memory row sizing its filesystem from
/// its sessions.
fn rows_chosen(chosen: &[Scenario]) -> Result<Vec<Scenario>, String> {
    if chosen.is_empty() {
        return Ok(ROWS
            .iter()
            .copied()
            .filter(|row| !ON_REQUEST.contains(row))
            .collect());
    }
    let shared = ROWS.iter().filter(|row| !OWN_COPY.contains(row));
    // the first row of the round's copy that wasn't chosen, once one is passed.
    let mut before: Option<Scenario> = None;
    for row in shared {
        let taken = *row == Scenario::Cold || chosen.contains(row);
        match (before, taken) {
            (Some(missing), true) => {
                return Err(format!(
                    "{} builds on the rows before it in the round's copy, so it runs only with {} \
                     and every row before that",
                    row.name(),
                    missing.name()
                ));
            }
            (None, false) => before = Some(*row),
            _ => {}
        }
    }
    // a short-memory row is sized from its control, a row of the round's own copy.
    if let Some(short) = chosen.iter().find(|row| row.short_memory().is_some()) {
        return Err(format!(
            "{} is sized from its control's edited sessions, so it runs only when no row is named",
            short.name()
        ));
    }
    Ok(ROWS
        .iter()
        .copied()
        .filter(|row| *row == Scenario::Cold || chosen.contains(row))
        .collect())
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

/// the bar's fixture as its rounds use it. a checkout carries what every round shares.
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
    copies: Copies,
    /// what each of its packages' units' names begin with.
    prefixes: Vec<String>,
    /// the workspace's root, from the repository's.
    workspace: PathBuf,
    source: Source,
}

/// how a round's copies are written.
struct Copies {
    /// writes one copy of the fixture, unsalted.
    write: Writer,
    /// whether a Shikumi copy's `Cargo.lock` is written for it, as a generated workspace's is.
    lock: bool,
    /// every crate root, from the repository's root, where each Shikumi build's salt goes.
    roots: Vec<String>,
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
    /// the copies a row in a copy of its own builds, written before any of its builds. there's
    /// one for each candidate and one for each Shikumi build's reference, the reference with the
    /// row's edits in it already.
    Copy(Scenario),
}

/// what round `number` does with `shikumi` Shikumi builds over `rows`, in order: each row's
/// edit, or its copies for a row in a copy of its own, then each candidate's build, each right
/// after a flush.
fn round_steps(number: u32, shikumi: usize, rows: &[Scenario]) -> Vec<RoundStep> {
    let mut steps = Vec::new();
    for (index, &scenario) in rows.iter().enumerate() {
        if scenario.edit().is_some() {
            steps.push(RoundStep::Edit(scenario));
        }
        if scenario.own_copy().is_some() {
            steps.push(RoundStep::Copy(scenario));
        }
        for side in order(number, index, shikumi) {
            steps.extend([RoundStep::Flush, RoundStep::Time(scenario, side)]);
        }
    }
    steps
}

/// marks part of round `number` as a job step on stderr, ended when the mark is dropped, so a job
/// recorded with `shikumi-bench cores` breaks down by round and by build. the round itself is
/// marked with no `part`.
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

shikumi_closed::closed_set! {
    /// a part of a round outside its builds, marked as a job step inside the round.
    enum RoundPart (name: &'static str) {
        /// the round's copies written, salted, locked and committed.
        Write => { name: "write" },
        /// the copies' roots found and a placed run's directories placed, before the first build.
        Prepare => { name: "prepare" },
        /// the round's Shikumi states read for an output two builds share, and a placed run's
        /// placement checked.
        Check => { name: "check" },
        /// a reference copy's state, which a reference is planned of, copied before an edit changes
        /// it, inside the step that edits it.
        Copy => { name: "reference copy" },
        /// the round's reference builds, side by side, once its timed builds are done, and its
        /// records finished with their digests.
        References => { name: "references" },
        /// the round's records, counts and Cargo paths written out.
        Records => { name: "records" },
        /// the round's trees removed and what its builds added deleted.
        Clean => { name: "clean" },
    }
}

shikumi_closed::closed_set! {
    /// a part of a bar outside its rounds, marked as a job step of its own.
    pub enum BarPart (name: &'static str) {
        /// the command line read into a bar: the fixture generated, and each checkout's build of
        /// Shikumi and its toolchain found.
        Setup => { name: "bar setup" },
        /// the checkout's snapshot taken, Cargo's version read and each build's session opened.
        Open => { name: "bar open" },
        /// each build's session closed.
        Close => { name: "bar close" },
    }
}

impl BarPart {
    /// marks the part as a job step, ended when the mark is dropped.
    pub fn mark(self) -> crate::cores::Marked {
        crate::cores::Marked::start(Text::new(self.name()).expect("a bar part's name isn't blank"))
    }
}

shikumi_closed::closed_set! {
    /// a part of one timed build's step, marked as a job step inside it, so a reading names where
    /// the step's wall went beside the build's own timer. `measured` is what the time rule counts
    /// the part's wall as: the build a record times, the owner's work after it, the lead build its
    /// scenario needs first, or none of them, the job's own cost.
    pub(crate) enum Part (name: &'static str, measured: Option<crate::cores::Measured>) {
        /// a back-to-back row's lead edit written to the candidate's copy.
        LeadEdit => { name: "lead edit", measured: None },
        /// a back-to-back row's first build, untimed.
        Lead => { name: "lead build", measured: Some(crate::cores::Measured::Lead) },
        /// a back-to-back row's timed edit written to the copy and the reference copy, the
        /// reference copy's state copied first if a reference is planned of it, the file checked as
        /// the build starts, and its digests kept.
        TimedEdit => { name: "timed edit", measured: None },
        /// a cold row's start: Cargo's extracted sources removed, and the fixture's downloads put
        /// in Shikumi's store.
        ColdStart => { name: "cold start", measured: None },
        /// the timed build: its timer's window, and what starts and ends the command around it.
        Timed => { name: "timed build", measured: Some(crate::cores::Measured::Timed) },
        /// the wait after the timer for the worktree's owner to add what the build handed it.
        OwnerWait => { name: "owner wait", measured: Some(crate::cores::Measured::OwnerWait) },
        /// the build's trace, its work products and its owners' adds read into the record's parts.
        Trace => { name: "trace", measured: None },
        /// a copy of the build's state database read for its outputs.
        Outputs => { name: "outputs", measured: None },
        /// Cargo's compiled crates and incremental state checked against the scenario.
        CargoCheck => { name: "cargo check", measured: None },
        /// the record made and checked.
        Record => { name: "record", measured: None },
        /// Cargo's untimed `--timings` builds of a copy of its own.
        Timings => { name: "timings", measured: None },
        /// the build's trace, and its lead's, kept beside the job's traces, and what the lead
        /// added.
        Keep => { name: "keep", measured: None },
    }
}

/// what the time rule counts the job step named `name` as: a build's part, by the name
/// [`part_name`] gives it, or none for every other step.
pub fn measured(name: &str) -> Option<crate::cores::Measured> {
    let (_, part) = name.rsplit_once(": ")?;
    Part::find_by(Part::name, part)?.measured()
}

/// the row, round and candidate of a timed build's job step, as [`step_part`] and [`part_name`]
/// name it, `round <n> build <row> <candidate>: timed build`. none for every other step.
pub fn timed_build(name: &str) -> Option<(String, u32, String)> {
    let (step, part) = name.rsplit_once(": ")?;
    if part != Part::Timed.name() {
        return None;
    }
    let rest = step.strip_prefix("round ")?;
    let mut words = rest.splitn(4, ' ');
    let (Some(round), Some("build"), Some(row), Some(candidate)) =
        (words.next(), words.next(), words.next(), words.next())
    else {
        return None;
    };
    Some((row.to_owned(), round.parse().ok()?, candidate.to_owned()))
}

/// what `part` of the build step named `step` is named as a job step.
fn part_name(step: &Text, part: Part) -> Text {
    Text::new(format!("{step}: {}", part.name())).expect("a part's name isn't blank")
}

/// the parts of one build step, marked in turn. the step moves from part to part, so a part ends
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
        RoundStep::Copy(scenario) => format!("copy {}", scenario.name()),
        RoundStep::Flush => "flush".to_owned(),
        RoundStep::Time(scenario, side) => format!("build {} {}", scenario.name(), candidate(side)),
    }
}

/// the order the candidates run in, Cargo and `shikumi` Shikumi builds, for a scenario at `index`
/// of `round`'s sequence. it's their one order, rotated by both, so each goes first, and each
/// follows each other, as often as any.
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
    crate::placement::Placement::distinct(
        bar.shikumi
            .iter()
            .filter_map(|shikumi| shikumi.run.placement.as_ref()),
    )?;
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
            let (checkout, commit, building) = (checkout.clone(), commit.clone(), manifest.clone());
            let (snapshot, edits) = shikumi_parallel::blocking(move || {
                let snapshot = checkout.snapshot(&commit, &building)?;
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
    let isolation = bar.isolation.clone().with_tools(&bar.cargo);
    let cargo =
        Candidate::cargo(baseline::cargo_version(&bar.cargo.cargo).map_err(|e| e.to_string())?);
    // each build plans with its own toolchain, so each locks its copy with its own session.
    let mut sessions = Vec::new();
    for one in &shikumi {
        sessions.push(Session::open(one, &bar.work_dir).await?);
    }
    let job = crate::cores::JobVar::from_env();
    if job.is_none() {
        say(format_args!(
            "bar: not under `cores record`, so no build is counted in a cgroup of its own"
        ));
    }
    drop(opening);
    // every round's store paths go together once the rounds end, whether they finished or returned
    // an error, unless the disk stop needs them gone sooner. a panic unwinds past that and leaves
    // them, in the lists of the rounds before it.
    let lists = kept_in(bar.traces.as_deref(), &bar.work_dir)?;
    let mut gathered = crate::store::Gathered::default();
    // what the next round is expected to add to the store: the most any round before it did.
    let mut expected = 0;
    let rounds = async {
        let began = Instant::now();
        for round in 0..bar.rounds + bar.counted_rounds {
            let since = began.elapsed();
            if !may_start(round, since, bar.start_within) {
                say(format_args!(
                    "bar: round {round} doesn't start, {} s after the first did, so the bar ends \
                     with {round} of its {} rounds",
                    since.as_secs(),
                    bar.rounds + bar.counted_rounds
                ));
                break;
            }
            if let Some(stop) = bar.additions.stop() {
                let gathered = &mut gathered;
                let flushing = move || async move {
                    let paths = gathered.added().to_vec();
                    let bytes = shikumi_parallel::blocking(move || store_bytes(&paths)).await;
                    Ok((gathered.flush().await?, bytes))
                };
                if let Some(flush) = stop.before(round, expected, flushing).await? {
                    say(format_args!(
                        "bar: before round {round}, {} had {} bytes in use with {expected} more \
                         expected, reaching the stop at {}: deleted the {} store paths the rounds \
                         before it added, {} bytes, leaving {} in use",
                        stop.at.display(),
                        flush.used_before,
                        stop.used,
                        flush.paths,
                        flush.bytes,
                        flush.used_after
                    ));
                }
            }
            let counted = round >= bar.rounds;
            let dir = bar.work_dir.join(format!("round-{round}"));
            let trees = Trees::new(&dir, shikumi.len(), bar.cargo_paths && !counted, 0);
            let _round = mark(round, counted, None);
            let part = |part: RoundPart| mark(round, counted, Some(part.name()));
            // a round's trees are its own once they're written, since writing refuses a directory
            // that isn't empty. from there it's cleaned however it ends.
            let written = {
                let _write = part(RoundPart::Write);
                write_round(bar, &sessions, &trees, &mut measuring, round).await?
            };
            let mut ran = crate::store::Ran::sweeping(&bar.memory);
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
                for (at, one) in shikumi.iter().enumerate() {
                    if let Some(placement) = &one.run.placement {
                        placement.check(round, &trees.state[at])?;
                    }
                }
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
            // the round went.
            let clean = part(RoundPart::Clean);
            let before = gathered.added().len();
            let ended =
                crate::store::end_round(&dir, measured, ran, &mut gathered, bar.additions.stop())
                    .await;
            let placements: Vec<crate::placement::Placement> = shikumi
                .iter()
                .filter_map(|one| one.run.placement.clone())
                .collect();
            let placed = shikumi_parallel::blocking(move || {
                placements
                    .iter()
                    .try_for_each(|placement| placement.clean(round))
            })
            .await
            .map_err(|e| format!("removing round {round}'s placed directories: {e}"));
            drop(clean);
            let added = gathered.added()[before..].to_vec();
            let (list, kept) = list_added(lists, round, &added);
            let paths = added.len();
            let bytes = shikumi_parallel::blocking(move || store_bytes(&added)).await;
            expected = expected.max(bytes);
            say(format_args!(
                "bar: round {round} added {paths} store paths, {bytes} bytes, listed in {}",
                list.display()
            ));
            ended?;
            placed?;
            kept?;
        }
        Ok::<_, String>(())
    }
    .await;
    // the sessions close before the delete: a session holds what it's asked to as temporary roots
    // on its daemon connection (`WorkerStore::hold`), which keep a path live until the connection
    // closes, and the delete skips a live path.
    let closing = BarPart::Close.mark();
    let mut closed = Ok(());
    for session in sessions {
        if let Err(error) = session.close().await {
            closed = closed.and(Err(error));
        }
    }
    drop(closing);
    let ending = (gathered, &bar.additions, lists);
    end_bar(rounds, ending, shikumi_cleanup::delete_command()).await?;
    closed
}

/// where a bar keeps its rounds' lists: beside its `traces`, or in `work` where it keeps none. the
/// traces' directory is made here, before the first round, since a build's output is written there
/// only once it's been timed.
fn kept_in<'a>(traces: Option<&'a Path>, work: &'a Path) -> Result<&'a Path, String> {
    if let Some(traces) = traces {
        crate::overhead::made(traces)?;
    }
    Ok(traces.unwrap_or(work))
}

/// keeps the store paths round `round` added in a list of its own in `lists`, beside its traces, so
/// whatever is left of them can be named and freed after the bar. returns where the list is and
/// whether it was written.
fn list_added(lists: &Path, round: u32, added: &[String]) -> (PathBuf, Result<(), String>) {
    let list = lists.join(format!("round-{round}-added.txt"));
    let lines: String = added.iter().map(|path| format!("{path}\n")).collect();
    let kept = std::fs::write(&list, lines).map_err(|e| {
        format!(
            "keeping round {round}'s store paths in {}: {e}",
            list.display()
        )
    });
    (list, kept)
}

/// ends a bar whose rounds went as `rounds` says: what they `gathered` goes where `additions`
/// says, a delete running `command`, and the bar says so, with where `lists` keeps each round's.
async fn end_bar(
    rounds: Result<(), String>,
    (gathered, additions, lists): (crate::store::Gathered, &Additions, &Path),
    command: std::process::Command,
) -> Result<(), String> {
    let ended = gathered.end(additions, command).await;
    if let Ok(ended) = &ended {
        say(format_args!(
            "bar: {ended}, each round's listed in {}/round-<n>-added.txt",
            lists.display()
        ));
    }
    match (rounds, ended) {
        (rounds, Ok(_)) => rounds,
        (Ok(()), Err(deleting)) => Err(deleting),
        (Err(error), Err(deleting)) => Err(format!(
            "{error}; and deleting what its rounds added: {deleting}"
        )),
    }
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
            let base = Arc::new(workspace.render());
            let fixture = Fixture::RustWorkspace {
                seed: workspace.seed(),
                parameters: workspace.params().clone(),
                digest: base.digest(),
            };
            let write: Writer = Arc::new(move |tree: &Path| {
                base.write_new(tree)
                    .map_err(|e| format!("writing the workspace to {}: {e}", tree.display()))
            });
            let copies = Copies {
                write,
                lock: true,
                roots: workspace
                    .crate_graph()
                    .into_iter()
                    .map(|(name, _)| format!("crates/{name}/src/lib.rs"))
                    .collect(),
            };
            write_copies(&copies, sessions, trees).await?;
            Round {
                fixture,
                copies,
                prefixes: workspace.unit_prefixes(),
                workspace: PathBuf::new(),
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
            let write: Writer = Arc::new(move |tree: &Path| {
                snapshot
                    .write_new(tree, salt)
                    .map_err(|e| format!("writing the checkout to {}: {e}", tree.display()))
            });
            let workspace = Path::new(manifest)
                .parent()
                .map(Path::to_owned)
                .unwrap_or_default();
            let copies = Copies {
                write,
                lock: false,
                roots: prepared.snapshot.roots().map(str::to_owned).collect(),
            };
            write_copies(&copies, sessions, trees).await?;
            // read from the first round's copy, and the same for every round after it.
            let graph = match &mut prepared.graph {
                Some(graph) => &*graph,
                None => &*prepared.graph.insert(
                    plan(
                        &bar.cargo.cargo,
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
                copies,
                prefixes: graph.prefixes.clone(),
                workspace,
                source: Source::Checkout {
                    snapshot: prepared.snapshot.clone(),
                    edits: prepared.edits.clone(),
                    salt,
                },
            }
        }
    };
    Ok(round)
}

/// writes the round's fixture to each of `trees`' copies, side by side, with each Shikumi copy's
/// `Cargo.lock` where the round writes one, its salt at every crate root, and each copy a
/// committed Git repository.
async fn write_copies(copies: &Copies, sessions: &[Session], trees: &Trees) -> Result<(), String> {
    let write = copies.write.clone();
    trees.write(move |tree| write(tree)).await?;
    if copies.lock {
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
    }
    trees.salt(&copies.roots).await?;
    side_by_side(trees.all().map(|tree| {
        let tree = tree.to_owned();
        async move { repository(&tree).await }
    }))
    .await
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
        let mut command = std::process::Command::new(cargo);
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
    let read = |command: std::process::Command, what: &'static str| async move {
        let output = shikumi_parallel::process::output(command)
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

/// where the trace of the `index`th untimed build that led to a timed build is kept, beside the
/// timed build's kept at `kept_at`, as [`kept_as`] names it.
pub(crate) fn lead_kept_as(kept_at: &str, index: usize) -> PathBuf {
    PathBuf::from(match index {
        0 => format!("{kept_at}-lead.jsonl"),
        _ => format!("{kept_at}-lead-{index}.jsonl"),
    })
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
        sessions: _,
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
    for (at, one) in shikumi.iter().enumerate() {
        let Some(placement) = one.run.placement.clone() else {
            continue;
        };
        let state = trees.state[at].clone();
        shikumi_parallel::blocking(move || placement.place(number, &state))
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
    // what Cargo's rows say of the run: the first build's run, with no Shikumi build named and
    // nothing placed, since a placement is a Shikumi build's.
    let cargo_run = crate::record::RunIdentity {
        built: None,
        placement: None,
        ..shikumi[0].run.clone()
    };
    let mut applied = Edits::default();
    let copying = || mark(number, counted, Some(RoundPart::Copy.name()));
    // the back-to-back scenario whose items each build's reference copy has.
    let mut referenced: Vec<Option<Scenario>> = vec![None; shikumi.len()];
    // each row in a copy of its own's copies, once written.
    let mut own_rows: Vec<(Scenario, OwnRow)> = Vec::new();
    // what each Shikumi build's sessions took on disk after the round's cold build.
    let mut edited_sessions: Vec<Option<u64>> = vec![None; shikumi.len()];
    for step in round_steps(number, shikumi.len(), &bar.rows) {
        let candidate = |side: Side| match side {
            Side::Cargo => "cargo".to_owned(),
            Side::Shikumi(at) => shikumi[at].run.built.as_ref().map_or_else(
                || at.to_string(),
                |built| crate::placement::candidate(built, shikumi[at].run.placement.as_ref()),
            ),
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
                if round.copies.roots.contains(&written) {
                    trees.salt(std::slice::from_ref(&written)).await?;
                }
                applied = applied.with(edit);
                continue;
            }
            RoundStep::Copy(scenario) => {
                let _step = crate::cores::Marked::start(name);
                let own = OwnRow::write(run, round, trees, scenario).await?;
                ran.worktrees
                    .extend(own.roots.iter().chain(&own.reference_roots).cloned());
                own_rows.push((scenario, own));
                continue;
            }
            RoundStep::Flush => {
                crate::measure::flush_step(name).await;
                continue;
            }
            RoundStep::Time(scenario, side) => (scenario, side),
        };
        // under `cores record` a timed build is counted in a cgroup of its own, which the reading
        // gives an exact row. its start and end write to the cgroup filesystem, so both run on
        // the blocking pool.
        let mut parts = Parts::of(&name);
        let step = match run.job.cloned() {
            Some(job) => {
                shikumi_parallel::blocking(move || crate::cores::Marked::counted(name, &job)).await
            }
            None => crate::cores::Marked::start(name),
        };
        let built = async {
            let candidate_name = candidate(side);
            let kept_at = match &bar.traces {
                Some(traces) => kept_as(traces, counted, number, scenario, &candidate_name),
                None => kept_as(&trees.dir, counted, number, scenario, &candidate_name),
            };
            let timing = Timing {
                run,
                round,
                model: &model,
                number,
                counted,
                kept_at: &kept_at,
                cargo_run: &cargo_run,
            };
            if let Some((_, own)) = own_rows.iter().find(|(row, _)| *row == scenario) {
                let taken = own
                    .step(&timing, scenario, side, &edited_sessions, &mut parts, ran)
                    .await?;
                take_row(
                    &mut rows,
                    &mut counts,
                    round,
                    shikumi[0].selection,
                    scenario,
                    taken,
                );
                return Ok(());
            }
            let mut leads = Vec::new();
            // a back-to-back row's first build follows an edit of this candidate's copy, and its
            // timed build follows another at once. each adds an item to the edit's file the
            // workspace never had, so neither is of a state an earlier build made, which Shikumi
            // would reuse. the file's digest is kept after each edit. an edit the file doesn't
            // show, or a write between the timed edit and its build, stops the job, which keeps
            // the round.
            if let Some(edit) = scenario.back_to_back() {
                let (path, _) = round.source.patch(edit, applied);
                let tree = match side {
                    Side::Cargo => &trees.cargo,
                    Side::Shikumi(at) => &trees.shikumi[at],
                };
                let file = tree.join(&path);
                parts.next(Part::LeadEdit);
                let lead_edit = match append(&file, &item(edit, scenario, ItemFor::Lead(0))).await {
                    Ok(digest) => digest,
                    Err(error) => return Err(kept(ran, trees, error)),
                };
                parts.next(Part::Lead);
                match side {
                    Side::Cargo => lead_cargo(bar, isolation, &cargo_root, scenario).await?,
                    Side::Shikumi(at) => {
                        let name = crate::record::Scenario::name(scenario);
                        let trace = trees.dir.join(format!("trace-{at}-{name}-lead.jsonl"));
                        ran.traces.push(trace.clone());
                        backend::lead(&shikumi[at], &shikumi_roots[at], &trees.state[at], &trace)
                            .await?;
                        leads.push(trace);
                    }
                }
                parts.next(Part::TimedEdit);
                let timed = item(edit, scenario, ItemFor::Timed);
                let timed_edit = match append(&file, &timed).await {
                    Ok(digest) => digest,
                    Err(error) => return Err(kept(ran, trees, error)),
                };
                // each build's reference is built from the state its timed build is of.
                if let Side::Shikumi(at) = side
                    && referenced[at] != Some(scenario)
                {
                    referenced[at] = Some(scenario);
                    ran.worktrees.extend(rows.changing(at, copying).await?);
                    let reference = trees.reference[at].join(&path);
                    append(&reference, &item(edit, scenario, ItemFor::Lead(0))).await?;
                    append(&reference, &timed).await?;
                }
                checked_edits(&file, (lead_edit, timed_edit), &kept_at)
                    .await
                    .map_err(|error| kept(ran, trees, error))?;
            }
            // a cold row's two sides start from the same downloads, with nothing extracted.
            if scenario == Scenario::Cold
                && let Some(home) = run.shikumi[0].cargo_home.as_deref()
            {
                parts.next(Part::ColdStart);
                if let Side::Shikumi(at) = side {
                    refuse_held_sources(
                        &trees.shikumi[at],
                        &round.workspace,
                        // a source is named by its files, whichever toolchain builds it, and this
                        // program plans with the first build's, which is its own checkout's.
                        &run.shikumi[0],
                        home,
                        &trees.dir,
                    )
                    .await?;
                }
                let homes = match side {
                    Side::Shikumi(at) => Some(backend::homes(&trees.state[at])?),
                    Side::Cargo => None,
                };
                ran.added
                    .extend(crate::downloads::start_cold(home, homes).await?);
            }
            let taken = match side {
                Side::Cargo => {
                    let mut taken = time_cargo(&timing, scenario, &cargo_root, &mut parts).await?;
                    if let (Some(timings), Made::Done(_)) = (&trees.timings, &taken.row) {
                        parts.next(Part::Timings);
                        let root = timings.join(&round.workspace);
                        // the copy follows Cargo's own: a back-to-back row's first build, then the
                        // item the timed build was of.
                        if let Some(edit) = scenario.back_to_back() {
                            let (path, _) = round.source.patch(edit, applied);
                            append(
                                &timings.join(&path),
                                &item(edit, scenario, ItemFor::Lead(0)),
                            )
                            .await?;
                            lead_cargo(bar, isolation, &root, scenario).await?;
                            append(&timings.join(&path), &item(edit, scenario, ItemFor::Timed))
                                .await?;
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
                    taken.run = cargo_run.clone();
                    taken
                }
                Side::Shikumi(at) => {
                    let name = crate::record::Scenario::name(scenario);
                    let target = Target {
                        at,
                        root: &shikumi_roots[at],
                        state: &trees.state[at],
                        trace: trees.dir.join(format!("trace-{at}-{name}.jsonl")),
                        lineage: &mut lineages[at],
                        short: None,
                        leads: &leads,
                        trees,
                    };
                    let (pending, counted_by, expected) =
                        time_shikumi(&timing, scenario, target, &mut parts, ran).await?;
                    // a short-memory row's filesystem is sized from what its control's edited
                    // sessions took.
                    if OWN_COPY
                        .iter()
                        .any(|row| row.short_memory().is_some() && row.control() == Some(scenario))
                    {
                        edited_sessions[at] =
                            sessions_bytes(&trees.state[at], &shikumi_roots[at]).await;
                    }
                    let [_, trace] =
                        backend::row_traces(&trees.dir.join(format!("trace-{at}-{name}.jsonl")));
                    let place = Place {
                        state: trees.dir.join(format!("reference-state-{at}-{name}")),
                        trace,
                        copy: trees.dir.join(format!("reference-{at}-{name}")),
                    };
                    Taken {
                        row: Made::Waiting(at, pending, place),
                        counted_by,
                        run: shikumi[at].run.clone(),
                        expected,
                    }
                }
            };
            take_row(
                &mut rows,
                &mut counts,
                round,
                shikumi[0].selection,
                scenario,
                taken,
            );
            Ok::<_, String>(())
        }
        .await;
        // the last part ends inside the step, before its cgroup is read.
        drop(parts);
        shikumi_parallel::blocking(move || step.finish()).await;
        built?;
        // a manifest reads the whole of the worktree's sessions, so it's taken once the step is
        // closed, outside every timer and every step's cgroup.
        if let (Some(to), Side::Shikumi(at), false) = (&bar.session_manifests, side, counted)
            && SEQUENCE.contains(&scenario)
        {
            let left_by = crate::session_files::LeftBy {
                round: number,
                scenario,
                candidate: candidate(side),
            };
            let sessions = crate::backend::sessions_dir(&trees.state[at], &shikumi_roots[at])?;
            manifest(to, sessions, left_by).await?;
        }
    }
    Ok((rows, counts, paths))
}

/// appends to `to` the manifest of the worktree's sessions at `sessions`, as the build `left_by`
/// left them.
async fn manifest(
    to: &Path,
    sessions: PathBuf,
    left_by: crate::session_files::LeftBy,
) -> Result<(), String> {
    let to = to.to_owned();
    shikumi_parallel::blocking(move || {
        let manifest = crate::session_files::take(&sessions, left_by)?.to_json_line();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&to)
            .map_err(|e| format!("opening {}: {e}", to.display()))?;
        std::io::Write::write_all(&mut file, manifest.as_bytes())
            .map_err(|e| format!("writing {}: {e}", to.display()))
    })
    .await
}

/// what the sessions of the worktree at `root`, whose builds' state is `state`, take on disk, at
/// each file once. none where they can't be read.
async fn sessions_bytes(state: &Path, root: &Path) -> Option<u64> {
    let sessions = crate::backend::sessions_dir(state, root).ok()?;
    shikumi_parallel::blocking(move || {
        let reading = crate::memory_fs::sessions_reading(&sessions).ok()?;
        Some(reading.blocks_per_file_bytes)
    })
    .await
}

/// a timed build's row as its step leaves it, with what its counts are of.
struct Taken {
    row: Made,
    counted_by: Option<Counts>,
    run: crate::record::RunIdentity,
    expected: u32,
}

/// takes `taken` into the round: its counts, if its build was counted, then its row.
fn take_row(
    rows: &mut Rows,
    counts: &mut Vec<Counted>,
    round: &Round,
    selection: crate::record::Selection,
    scenario: Scenario,
    taken: Taken,
) {
    if let Some(counted_by) = taken.counted_by {
        let candidate = match &taken.row {
            Made::Done(record) => record.candidate(),
            Made::Waiting(_, pending, _) | Made::WaitingOwn(_, pending, _, _) => {
                pending.candidate()
            }
        };
        counts.push(Counted::new(
            &taken.run,
            round.fixture.clone(),
            selection,
            scenario,
            candidate.clone(),
            taken.expected,
            counted_by,
        ));
    }
    match taken.row {
        Made::Done(record) => rows.done(record),
        Made::Waiting(at, pending, place) => rows.waiting(at, pending, place),
        Made::WaitingOwn(at, pending, place, root) => rows.waiting_own(at, pending, place, root),
    }
}

/// what a timed build takes from its round's step.
struct Timing<'a> {
    run: &'a Run<'a>,
    round: &'a Round,
    model: &'a crate::record::FixtureModel,
    number: u32,
    counted: bool,
    /// where the step's trace is kept, before each file's own ending.
    kept_at: &'a str,
    cargo_run: &'a crate::record::RunIdentity,
}

/// where one Shikumi build's timed build runs, and what's taken in with it.
struct Target<'a> {
    at: usize,
    root: &'a Path,
    state: &'a Path,
    trace: PathBuf,
    /// which outputs, in this copy's builds so far, a seeded run made.
    lineage: &'a mut backend::Lineage,
    short: Option<backend::Short<'a>>,
    /// the traces of the untimed builds before it, whose owners its own wait outlasts.
    leads: &'a [PathBuf],
    /// the trees a refusal keeps.
    trees: &'a Trees,
}

/// Cargo's timed build of `scenario` at `root`, checked, and its record.
async fn time_cargo(
    timing: &Timing<'_>,
    scenario: Scenario,
    root: &Path,
    parts: &mut Parts,
) -> Result<Taken, String> {
    let run = timing.run;
    let expected = scenario
        .expected_built(timing.model, Mechanism::Cargo)
        .expect("every row is a build");
    let (measurement, compiled, counted_by, stderr) = cargo_row(
        run.bar,
        run.isolation,
        root,
        scenario,
        timing.counted,
        parts,
    )
    .await?;
    // what Cargo said, kept beside Shikumi's builds' traces as theirs is, outside the timer. a
    // per-unit comparison reads each rustc's run from it.
    if let Some(traces) = &run.bar.traces {
        let kept = format!(
            "{}.stderr",
            kept_as(traces, timing.counted, timing.number, scenario, "cargo")
        );
        shikumi_parallel::blocking(move || {
            std::fs::write(&kept, stderr).map_err(|e| format!("writing {kept}: {e}"))
        })
        .await?;
    }
    parts.next(Part::CargoCheck);
    cargo_check(root, scenario, compiled, expected).await?;
    parts.next(Part::Record);
    let record = Measured {
        scenario,
        incremental: true,
        iteration: timing.number,
        measurement,
        compiled,
        expected,
    }
    .record(
        &run.shikumi[0].machine,
        timing.cargo_run,
        run.shikumi[0].selection,
        run.cargo,
        &timing.round.fixture,
        timing.model.graph.units,
    )
    .map_err(|e| e.to_string())?;
    Ok(Taken {
        row: Made::Done(record),
        counted_by,
        run: timing.cargo_run.clone(),
        expected,
    })
}

/// Shikumi build `target.at`'s timed build of `scenario`: its record, waiting on the reference
/// its caller plans, its counts and how many units it had to build. its trace and its leads' are
/// kept beside the job's, and what they added goes in `ran`.
async fn time_shikumi(
    timing: &Timing<'_>,
    scenario: Scenario,
    target: Target<'_>,
    parts: &mut Parts,
    ran: &mut crate::store::Ran,
) -> Result<(Pending, Option<Counts>, u32), String> {
    let run = timing.run;
    let expected = scenario
        .expected_built(timing.model, backend::mechanism(run.bar.executor))
        .expect("every row is a build");
    ran.traces.extend(backend::row_traces(&target.trace));
    let job = Job {
        root: target.root,
        state: target.state,
        trace: &target.trace,
        executor: run.bar.executor,
        scenario,
        fixture: &timing.round.fixture,
        crates: &timing.round.prefixes,
        iteration: timing.number,
        counted: timing.counted,
        short: target.short,
    };
    let row = backend::row(
        &run.shikumi[target.at],
        &run.sessions[target.at],
        &job,
        target.lineage,
        parts,
    )
    .await;
    parts.next(Part::Keep);
    if run.bar.traces.is_some() {
        keep_trace(
            &target.trace,
            Path::new(&format!("{}.jsonl", timing.kept_at)),
        )
        .await?;
    }
    let row = match row {
        Ok(row) => row,
        Err(backend::RowError::Refused(why)) => return Err(kept(ran, target.trees, why)),
        Err(other) => return Err(other.into()),
    };
    ran.added.extend(row.added);
    // a cold row compares cold builds, not cold networks. one whose build still fetched started
    // from other downloads than Cargo's, and isn't a comparison.
    if scenario == Scenario::Cold {
        let path = target.trace.clone();
        let text = shikumi_parallel::blocking(move || std::fs::read_to_string(path))
            .await
            .map_err(|e| format!("reading {}: {e}", target.trace.display()))?;
        let lines = crate::traces::read(&text)?.lines;
        if crate::downloads::fetched(&lines) {
            return Err(kept(
                ran,
                target.trees,
                format!(
                    "{}'s Shikumi build fetched a download, so it didn't start from the downloads \
                     Cargo's did",
                    scenario.name()
                ),
            ));
        }
    }
    // the timed build's wait outlasts its leads' owners too, so their traces are whole by now.
    for (index, lead) in target.leads.iter().enumerate() {
        ran.added.extend(backend::added_by(lead).await?);
        if run.bar.traces.is_some() {
            keep_trace(lead, &lead_kept_as(timing.kept_at, index)).await?;
        }
    }
    Ok((row.record, row.counts, expected))
}

/// refuses a timed build whose edited file at `file` isn't what its timed edit left, then keeps
/// the file's digests, as its last untimed build started and after its timed edit, beside the
/// step's kept trace at `kept_at`.
async fn checked_edits(
    file: &Path,
    (lead, timed): (shikumi_contract::Sha256, shikumi_contract::Sha256),
    kept_at: &str,
) -> Result<(), String> {
    unchanged(file, timed).await?;
    keep_edits(Path::new(&format!("{kept_at}.edits.txt")), lead, timed).await
}

/// a row's copies of its own: its trees, each Shikumi copy's workspace root and its reference's,
/// canonical, and Cargo's.
struct OwnRow {
    shape: OwnShape,
    trees: Trees,
    roots: Vec<PathBuf>,
    reference_roots: Vec<PathBuf>,
    cargo_root: PathBuf,
}

impl OwnRow {
    /// writes `scenario`'s copies under the round's directory, each reference copy with the row's
    /// edits already in it, since its build is of the state the row's timed build ends in.
    async fn write(
        run: &Run<'_>,
        round: &Round,
        trees: &Trees,
        scenario: Scenario,
    ) -> Result<Self, String> {
        let shape = scenario
            .own_copy()
            .expect("a copy step is a row in a copy of its own's");
        let own = Trees::own(&trees.dir, scenario, run.shikumi.len());
        shikumi_parallel::blocking({
            let dir = own.dir.clone();
            move || std::fs::create_dir(&dir).map_err(|e| format!("making {}: {e}", dir.display()))
        })
        .await?;
        write_copies(&round.copies, run.sessions, &own).await?;
        let file = |edit: Edit| round.source.patch(edit, Edits::default());
        for (build, reference) in own.reference.iter().enumerate() {
            match shape {
                OwnShape::AfterCold { items, timed } => {
                    for (index, edit) in items.iter().enumerate() {
                        let (path, _) = file(*edit);
                        append(
                            &reference.join(path),
                            &item(*edit, scenario, ItemFor::Lead(index)),
                        )
                        .await?;
                    }
                    if let Some(edit) = timed {
                        let (path, _) = file(edit);
                        append(&reference.join(path), &item(edit, scenario, ItemFor::Timed))
                            .await?;
                    }
                }
                OwnShape::SecondWorktree | OwnShape::NearReserve(None) => {}
                OwnShape::ShortMemory(edit) | OwnShape::NearReserve(Some(edit)) => {
                    let (path, contents) = file(edit);
                    own.write_edit(
                        reference,
                        Some(build),
                        (&path, &contents),
                        &round.copies.roots,
                    )
                    .await?;
                }
            }
        }
        let canonical = |tree: &Path| {
            let workspace = tree.join(&round.workspace);
            async move {
                shikumi_parallel::blocking(move || std::fs::canonicalize(&workspace))
                    .await
                    .map_err(|e| e.to_string())
            }
        };
        let mut roots = Vec::new();
        let mut reference_roots = Vec::new();
        for build in 0..run.shikumi.len() {
            roots.push(canonical(&own.shikumi[build]).await?);
            reference_roots.push(canonical(&own.reference[build]).await?);
        }
        Ok(Self {
            shape,
            cargo_root: own.cargo.join(&round.workspace),
            trees: own,
            roots,
            reference_roots,
        })
    }

    /// times `side`'s build of the row: its untimed builds first, then its timed one, marking
    /// each part in `parts`, and noting in `ran` what it starts and adds. `edited_sessions` is
    /// what a short-memory row's control's sessions took after its edit, for each Shikumi build.
    async fn step(
        &self,
        timing: &Timing<'_>,
        scenario: Scenario,
        side: Side,
        edited_sessions: &[Option<u64>],
        parts: &mut Parts,
        ran: &mut crate::store::Ran,
    ) -> Result<Taken, String> {
        let run = timing.run;
        let (tree, build) = match side {
            Side::Cargo => (&self.trees.cargo, None),
            Side::Shikumi(at) => (&self.trees.shikumi[at], Some(at)),
        };
        let mut root = match side {
            Side::Cargo => self.cargo_root.clone(),
            Side::Shikumi(at) => self.roots[at].clone(),
        };
        let mut leads = Vec::new();
        // the namespace a short-memory row's Shikumi build runs in, held until its owners are done.
        let mut private = None;
        let mut short = None;
        match self.shape {
            OwnShape::AfterCold { items, timed } => {
                // the edited file, for a row that edits, with its digest as each untimed build
                // starts.
                let file = items
                    .first()
                    .copied()
                    .or(timed)
                    .map(|edit| tree.join(timing.round.source.patch(edit, Edits::default()).0));
                parts.next(Part::LeadEdit);
                let mut lead_edit = match &file {
                    Some(file) => Some(digest(file).await?),
                    None => None,
                };
                parts.next(Part::Lead);
                self.cold(run, scenario, (side, &root), (false, None))
                    .await?;
                if let Side::Shikumi(at) = side {
                    leads.push(self.lead_trace(at, 0));
                }
                for (index, edit) in items.iter().enumerate() {
                    parts.next(Part::LeadEdit);
                    let file = file.as_ref().expect("a row with items edits a file");
                    lead_edit =
                        match append(file, &item(*edit, scenario, ItemFor::Lead(index))).await {
                            Ok(digest) => Some(digest),
                            Err(error) => return Err(kept(ran, &self.trees, error)),
                        };
                    parts.next(Part::Lead);
                    match side {
                        Side::Cargo => lead_cargo(run.bar, run.isolation, &root, scenario).await?,
                        Side::Shikumi(at) => {
                            let trace = self.lead_trace(at, index + 1);
                            backend::lead(&run.shikumi[at], &root, &self.trees.state[at], &trace)
                                .await?;
                            leads.push(trace);
                        }
                    }
                }
                parts.next(Part::TimedEdit);
                if let (Some(edit), Some(file), Some(lead_edit)) = (timed, &file, lead_edit) {
                    let timed_edit = match append(file, &item(edit, scenario, ItemFor::Timed)).await
                    {
                        Ok(digest) => digest,
                        Err(error) => return Err(kept(ran, &self.trees, error)),
                    };
                    checked_edits(file, (lead_edit, timed_edit), timing.kept_at)
                        .await
                        .map_err(|error| kept(ran, &self.trees, error))?;
                }
            }
            // the copy's cold build is the timed build, with nothing before it.
            OwnShape::NearReserve(None) => parts.next(Part::TimedEdit),
            // the cold build and its owner done, the edit's build is the timed one. the load is
            // held across that build alone.
            OwnShape::NearReserve(Some(edit)) => {
                parts.next(Part::Lead);
                self.cold(run, scenario, (side, &root), (true, None))
                    .await?;
                if let Side::Shikumi(at) = side {
                    leads.push(self.lead_trace(at, 0));
                }
                parts.next(Part::TimedEdit);
                let (path, contents) = timing.round.source.patch(edit, Edits::default());
                self.trees
                    .write_edit(tree, build, (&path, &contents), &timing.round.copies.roots)
                    .await?;
            }
            OwnShape::SecondWorktree => {
                if let Side::Shikumi(at) = side {
                    parts.next(Part::Lead);
                    self.cold(run, scenario, (side, &root), (true, None))
                        .await?;
                    leads.push(self.lead_trace(at, 0));
                    parts.next(Part::TimedEdit);
                    let second = self.trees.dir.join(format!("second-{at}"));
                    worktree_add(&self.trees.shikumi[at], &second).await?;
                    let workspace = second.join(&timing.round.workspace);
                    root = shikumi_parallel::blocking(move || std::fs::canonicalize(&workspace))
                        .await
                        .map_err(|e| e.to_string())?;
                    ran.worktrees.push(root.clone());
                }
            }
            OwnShape::ShortMemory(edit) => {
                parts.next(Part::Lead);
                match side {
                    Side::Cargo => {
                        self.cold(run, scenario, (side, &root), (false, None))
                            .await?
                    }
                    Side::Shikumi(at) => {
                        let edited = edited_sessions[at].ok_or_else(|| {
                            format!(
                                "{} is sized from its control's edited sessions, and the round \
                                 measured none",
                                scenario.name()
                            )
                        })?;
                        let namespace =
                            crate::memory_fs::Private::start(crate::memory_fs::size_for(edited)?)?;
                        self.cold(run, scenario, (side, &root), (true, Some(&namespace)))
                            .await?;
                        leads.push(self.lead_trace(at, 0));
                        let room = namespace
                            .room()
                            .ok_or("the row's memory filesystem can't be read")?;
                        let filler = crate::memory_fs::filler_for(room);
                        namespace.fill(filler)?;
                        short = Some((edited, filler));
                        private = Some(namespace);
                    }
                }
                parts.next(Part::TimedEdit);
                let (path, contents) = timing.round.source.patch(edit, Edits::default());
                self.trees
                    .write_edit(tree, build, (&path, &contents), &timing.round.copies.roots)
                    .await?;
            }
        }
        let at = match side {
            Side::Cargo => return time_cargo(timing, scenario, &root, parts).await,
            Side::Shikumi(at) => at,
        };
        let short = match (&private, short) {
            (Some(namespace), Some(sized)) => Some(backend::Short {
                namespace,
                memory: self.under_reserve(scenario, namespace, sized, ran)?,
            }),
            _ => None,
        };
        let target = Target {
            at,
            root: &root,
            state: &self.trees.state[at],
            trace: self.trees.dir.join(format!("trace-{at}.jsonl")),
            // the copy's builds are its own, so which of its outputs a seeded run made starts
            // here.
            lineage: &mut backend::Lineage::default(),
            short,
            leads: &leads,
            trees: &self.trees,
        };
        let [_, reference_trace] = backend::row_traces(&target.trace);
        let (pending, counted_by, expected) =
            time_shikumi(timing, scenario, target, parts, ran).await?;
        // what joined the namespace has exited by now, the timed build's owner with the wait.
        drop(private);
        let place = Place {
            state: self.trees.dir.join(format!("reference-state-{at}")),
            trace: reference_trace,
            copy: self.trees.dir.join(format!("reference-copy-{at}")),
        };
        Ok(Taken {
            row: Made::WaitingOwn(at, pending, place, self.reference_roots[at].clone()),
            counted_by,
            run: run.shikumi[at].run.clone(),
            expected,
        })
    }

    /// where Shikumi build `at`'s untimed build at `index` among the row's keeps its trace.
    fn lead_trace(&self, at: usize, index: usize) -> PathBuf {
        self.trees
            .dir
            .join(format!("trace-{at}-lead-{index}.jsonl"))
    }

    /// `side`'s cold build of its copy at `root`, the first build of every shape, its owner waited
    /// for when `waited` says, in `namespace` where it's given. a Shikumi build's trace is its
    /// first lead's.
    async fn cold(
        &self,
        run: &Run<'_>,
        scenario: Scenario,
        (side, root): (Side, &Path),
        (waited, namespace): (bool, Option<&crate::memory_fs::Private>),
    ) -> Result<(), String> {
        let at = match side {
            Side::Cargo => return lead_cargo(run.bar, run.isolation, root, scenario).await,
            Side::Shikumi(at) => at,
        };
        let trace = self.lead_trace(at, 0);
        let state = &self.trees.state[at];
        match waited {
            true => backend::build(
                &run.shikumi[at],
                root,
                Executor::OwnedSandbox,
                state,
                Some(&trace),
                false,
                namespace,
            )
            .await
            .map(drop),
            false => backend::lead(&run.shikumi[at], root, state, &trace).await,
        }
    }

    /// what the row's memory filesystem `namespace` has as its timed build starts, refused
    /// unless it's under the reserve with the copy's sessions and the filler of `filler` bytes in
    /// it. the row is there to time that start and nothing else. `edited` is what the control's
    /// sessions took, which sized it.
    fn under_reserve(
        &self,
        scenario: Scenario,
        namespace: &crate::memory_fs::Private,
        (edited, filler): (u64, u64),
        ran: &mut crate::store::Ran,
    ) -> Result<ShortStart, String> {
        let room = namespace
            .room()
            .ok_or("the row's memory filesystem can't be read")?;
        let mut refused = |why: String| Err(kept(ran, &self.trees, why));
        if room.holds_reserve() {
            return refused(format!(
                "{} would start with {} bytes free of its {}-byte memory filesystem, where the \
                 reserve holds",
                scenario.name(),
                room.free,
                room.size
            ));
        }
        Ok(ShortStart {
            size_bytes: room.size,
            edited_sessions_bytes: edited,
            filler_bytes: filler,
            free_at_start_bytes: room.free,
        })
    }
}

/// adds a Git worktree of the repository at `repository` at `to`, at its commit, with the
/// user's and the system's Git configuration left out, as [`repository`] makes it.
async fn worktree_add(repository: &Path, to: &Path) -> Result<(), String> {
    let mut adding = std::process::Command::new("git");
    adding
        .arg("-C")
        .arg(repository)
        .args(["worktree", "add", "--quiet", "--detach"])
        .arg(to)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::null());
    let output = shikumi_parallel::process::output(adding)
        .await
        .map_err(|e| format!("running git in {}: {e}", repository.display()))?;
    match output.status.success() {
        true => Ok(()),
        false => Err(format!(
            "git worktree add {} in {}: {}",
            to.display(),
            repository.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// a row as its build's step leaves it: Cargo's record, made, or a Shikumi build's at `at`, waiting
/// on its reference, with where that reference would go. for a row in a copy of its own, it also
/// carries the reference copy's root the reference is planned of.
enum Made {
    Done(Record),
    Waiting(usize, Pending, Place),
    WaitingOwn(usize, Pending, Place, PathBuf),
}

/// builds the references `rows` wait on, side by side, and finishes their records, noting what
/// the builds added in `ran`. a record a digest refuses keeps its round, as one refused as it
/// was timed does.
async fn finish_rows(
    shikumi: &[Shikumi],
    mut rows: Rows,
    ran: &mut crate::store::Ran,
    trees: &Trees,
) -> Result<Vec<Record>, String> {
    let cores = std::thread::available_parallelism().unwrap_or(std::num::NonZeroUsize::MIN);
    let (limit, slots) = sharing(cores, rows.unbuilt());
    let (added, built) = rows
        .build(limit, |planned| {
            let shikumi = Shikumi {
                slots,
                ..shikumi[planned.at].clone()
            };
            let planned = planned.clone();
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
    let (marks, checked) = rows.marks(&shikumi[0].socket).await?;
    ran.added.extend(checked);
    match rows.records(&marks) {
        Ok(records) => Ok(records),
        Err(RowError::Refused(why)) => Err(kept(ran, trees, why)),
        Err(other) => Err(other.into()),
    }
}

/// how many of `planned` reference builds run at once and with how many slots each, on `cores`:
/// every one at once, up to the cores, each with an equal share of them. a build opens a daemon
/// connection for each slot it has, so builds side by side with every core's slots each would
/// open the cores' square, past what a daemon's socket takes at once. a socket-activated daemon's
/// unit, under systemd 262, refuses past its `MaxConnections`, 64 unless the unit sets another
/// (systemd.socket(5)), and each refused connection is a reset on the client's side.
fn sharing(
    cores: std::num::NonZeroUsize,
    planned: usize,
) -> (std::num::NonZeroUsize, std::num::NonZeroUsize) {
    let at_once = std::num::NonZeroUsize::new(planned.min(cores.get()))
        .unwrap_or(std::num::NonZeroUsize::MIN);
    let slots = std::num::NonZeroUsize::new(cores.get() / at_once.get())
        .unwrap_or(std::num::NonZeroUsize::MIN);
    (at_once, slots)
}

/// a round's rows in the order they were timed, each Shikumi row's record waiting on the reference
/// build of the state its build was of. the round builds them with [`Rows::build`] once its timed
/// builds are done, so none runs beside one, in a third copy of its own. a build roots its
/// outputs in the worktree it built, so one in Shikumi's copy would change what Shikumi's next
/// build roots. a Shikumi build's reference copy moves on with the round's edits, so the state a
/// reference is planned of is copied before an edit changes it. the reference builds the copy,
/// which is what its timed build saw, whenever it runs.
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
    /// the action index the reference recorded, once it's built.
    side: Option<backend::Side>,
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
                    side: None,
                });
                self.planned.len() - 1
            })
        });
        self.rows.push(Row::Waiting(pending, reference));
    }

    /// the row of a Shikumi build in a copy of its own, whose reference, if it needs one, is
    /// planned of the reference copy at `root`, which nothing changes after.
    fn waiting_own(&mut self, at: usize, pending: Pending, place: Place, root: PathBuf) {
        let reference = pending.needs_reference().then(|| {
            self.planned.push(Planned {
                at,
                root,
                executor: pending.reference_executor(),
                place,
                side: None,
            });
            self.planned.len() - 1
        });
        self.rows.push(Row::Waiting(pending, reference));
    }

    /// readies Shikumi build `at`'s reference copy for a change. the state a reference unbuilt yet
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
        if planned.side.is_some() {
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

    /// how many planned references aren't built yet.
    fn unbuilt(&self) -> usize {
        self.planned
            .iter()
            .filter(|planned| planned.side.is_none())
            .count()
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
        B: Future<Output = Result<(backend::Side, Vec<String>), String>> + Send + 'static,
    {
        let permits = Arc::new(tokio::sync::Semaphore::new(limit.get()));
        let mut running = tokio::task::JoinSet::new();
        for (id, planned) in self.planned.iter().enumerate() {
            if planned.side.is_some() {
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
                Ok((side, paths)) => {
                    self.planned[id].side = Some(side);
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

    /// for each waiting row, the derivations its build and its reference both ran that gave
    /// different outputs, nominated to Shikumi's check against both builds' state databases
    /// through the daemon at `socket`, and what each marks of them. the check runs between the
    /// timed builds and the records, so nothing it builds is timed. returns, by row, what each
    /// side marks, and the outputs the check's builds gave.
    async fn marks(&self, socket: &Path) -> Result<(Vec<backend::Marked>, Vec<String>), String> {
        let mut marks = Vec::with_capacity(self.rows.len());
        let mut added = Vec::new();
        for row in &self.rows {
            let sides = match row {
                Row::Waiting(pending, Some(id)) => {
                    pending.side().zip(self.planned[*id].side.as_ref())
                }
                Row::Waiting(_, None) | Row::Done(_) => None,
            };
            let Some((candidate, reference)) = sides else {
                marks.push(backend::Marked::default());
                continue;
            };
            let nominated = backend::nominated(candidate, reference);
            if nominated.is_empty() {
                marks.push(backend::Marked::default());
                continue;
            }
            let (marked, built) =
                backend::marked(socket, [candidate, reference], &nominated).await?;
            marks.push(marked);
            added.extend(built);
        }
        Ok((marks, added))
    }

    /// every row's record in the order they were timed, each held to its reference's action index
    /// with what `marks` says each side marks, and checked. the first a check refuses is the
    /// error.
    fn records(self, marks: &[backend::Marked]) -> Result<Vec<Record>, RowError> {
        let Self { planned, rows, .. } = self;
        rows.into_iter()
            .zip(marks)
            .map(|(row, marked)| match row {
                Row::Done(record) => Ok(record),
                Row::Waiting(pending, reference) => {
                    let side = reference
                        .map(|id| {
                            planned[id].side.as_ref().ok_or_else(|| {
                                RowError::Failed(format!(
                                    "the reference of {:?} was never built",
                                    pending.scenario()
                                ))
                            })
                        })
                        .transpose()?;
                    pending.finish(side, marked)
                }
            })
            .collect()
    }
}

/// refuses a Shikumi side's cold start, naming them, when the store already holds any of the
/// member sources a plan of its workspace names. the plan is of a copy of the side's `tree`, in
/// `scratch`, made by this program run again with the row's `cargo_home`. planning writes its
/// caches beside the workspace, which would warm the row. it takes Cargo's home from its
/// process's environment, which this one can't set for itself while it runs threads. the copy
/// goes once the plan is made, whatever it found.
async fn refuse_held_sources(
    tree: &Path,
    workspace: &Path,
    shikumi: &Shikumi,
    cargo_home: &Path,
    scratch: &Path,
) -> Result<(), String> {
    let (tree, copy) = (tree.to_owned(), scratch.join("cold-plan"));
    let manifest = copy.join(workspace).join("Cargo.toml");
    let (toolchain, selection, home) = (
        shikumi.toolchain.clone(),
        shikumi.selection,
        cargo_home.to_owned(),
    );
    shikumi_parallel::blocking(move || {
        copy_tree(&tree, &copy)
            .map_err(|e| format!("copying {} to plan it: {e}", tree.display()))?;
        let planned = std::env::current_exe()
            .map_err(|e| format!("finding this program to plan with: {e}"))
            .and_then(|program| {
                std::process::Command::new(program)
                    .arg("member-sources")
                    .arg("--manifest-path")
                    .arg(&manifest)
                    .arg("--toolchain")
                    .arg(&toolchain)
                    .args(["--selection", selection.as_str()])
                    .env("CARGO_HOME", &home)
                    .output()
                    .map_err(|e| format!("planning {}: {e}", manifest.display()))
            });
        let removed = shikumi_tree::remove_tree(&copy)
            .map_err(|e| format!("removing {}: {e}", copy.display()));
        let planned = planned?;
        removed?;
        if !planned.status.success() {
            return Err(format!(
                "planning {} for its member sources failed: {}",
                manifest.display(),
                String::from_utf8_lossy(&planned.stderr).trim()
            ));
        }
        let dir = StoreDir::default();
        let sources = String::from_utf8_lossy(&planned.stdout)
            .lines()
            .map(|line| {
                dir.parse(line)
                    .map_err(|e| format!("the plan printed {line}, not a store path: {e}"))
            })
            .collect::<Result<Vec<_>, String>>()?;
        crate::downloads::refuse_held_in_store(&sources)
    })
    .await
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
        let mut git = std::process::Command::new("git");
        git.arg("-C")
            .arg(tree)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null());
        let output = shikumi_parallel::process::output(git)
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
    /// what each Shikumi build's salt counts from: the round's own copies' from none, and each
    /// row's copies of its own from past every salt before them, so no two copies of a round
    /// share a salt and no build finds another's outputs.
    salt_from: u64,
    cargo: PathBuf,
    shikumi: Vec<PathBuf>,
    state: Vec<PathBuf>,
    reference: Vec<PathBuf>,
    /// the copy Cargo's untimed `--timings` builds are of, when the round makes them.
    timings: Option<PathBuf>,
}

impl Trees {
    fn new(dir: &Path, shikumi: usize, timings: bool, salt_from: u64) -> Self {
        Self {
            dir: dir.to_owned(),
            salt_from,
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

    /// the trees of `scenario`, a row in a copy of its own, under the round's directory `round`,
    /// salted past the round's own copies and every such row's before it.
    fn own(round: &Path, scenario: Scenario, builds: usize) -> Self {
        let at = OWN_COPY
            .iter()
            .position(|own| *own == scenario)
            .expect("a row in a copy of its own is one of OWN_COPY");
        Self::new(
            &round.join(format!("own-{}", scenario.name())),
            builds,
            false,
            (at as u64 + 1) * builds as u64,
        )
    }

    /// the salt Shikumi build `at`'s copies take.
    fn salt_of(&self, at: usize) -> String {
        crate::fixture::salt(
            "SHIKUMI_BENCH_CANDIDATE_SALT",
            self.salt_from + at as u64 + 1,
        )
    }

    /// appends each Shikumi build's salt to every one of `roots` in its copy and its reference
    /// copy, on the blocking pool. Cargo's copy stays as the fixture renders it. builds that share
    /// a toolchain give the same output for the same source, so without its own salt the second
    /// Shikumi build in a round would find the first's outputs in the store. a round whose Shikumi
    /// builds recorded a shared output is refused. a salt changes no dependency edge, so the
    /// graph read once from the first round's copy holds for every round.
    async fn salt(&self, roots: &[String]) -> Result<(), String> {
        let (trees, roots) = (self.clone(), roots.to_vec());
        shikumi_parallel::blocking(move || {
            for (at, (copy, reference)) in trees.shikumi.iter().zip(&trees.reference).enumerate() {
                let salt = trees.salt_of(at);
                for tree in [copy, reference] {
                    for root in &roots {
                        salt_file(&tree.join(root), &salt)?;
                    }
                }
            }
            Ok(())
        })
        .await
    }

    /// writes an edit's file, `path` from the repository's root, whole as `contents` into `tree`,
    /// which is Cargo's copy or one of Shikumi build `at`'s, and salts it again where it's a
    /// crate root and the copy is Shikumi's.
    async fn write_edit(
        &self,
        tree: &Path,
        at: Option<usize>,
        (path, contents): (&str, &[u8]),
        roots: &[String],
    ) -> Result<(), String> {
        let file = tree.join(path);
        let salt = at
            .filter(|_| roots.iter().any(|root| root == path))
            .map(|at| self.salt_of(at));
        let contents = contents.to_vec();
        shikumi_parallel::blocking(move || {
            std::fs::write(&file, contents)
                .map_err(|e| format!("writing the edit to {}: {e}", file.display()))?;
            match salt {
                Some(salt) => salt_file(&file, &salt),
                None => Ok(()),
            }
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

/// appends `salt` to the file at `path`.
fn salt_file(path: &Path, salt: &str) -> Result<(), String> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .and_then(|mut file| file.write_all(salt.as_bytes()))
        .map_err(|e| format!("salting {}: {e}", path.display()))
}

/// marks the round `trees` holds as one its job keeps, its candidates' states with it, as
/// [`crate::store::end_job`] keeps a round that failed on what a build did, and gives back
/// `error`.
fn kept(ran: &mut crate::store::Ran, trees: &Trees, error: String) -> String {
    ran.kept = Some(trees.state.clone());
    error
}

/// which build an item a row adds is before: its untimed builds' by their place among the row's
/// items, or its timed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ItemFor {
    Lead(usize),
    Timed,
}

/// the item a row adds to `edit`'s file before the build `which` says: a private function for
/// the leaf's edit, which changes nothing a dependent reads, and a public one for the hub's,
/// which changes its interface as the edit does.
fn item(edit: Edit, scenario: Scenario, which: ItemFor) -> String {
    let which = match which {
        ItemFor::Lead(0) => "lead".to_owned(),
        ItemFor::Lead(index) => format!("lead_{index}"),
        ItemFor::Timed => "timed".to_owned(),
    };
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
/// the pool has the bytes rather than the file. a build started on that return can read the file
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

/// whether `after` is `before` with `text` appended, as the file an append wrote has to read. a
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

/// the digest of the file at `path` as it reads now.
async fn digest(path: &Path) -> Result<shikumi_contract::Sha256, String> {
    let reading = path.to_owned();
    let now = shikumi_parallel::blocking(move || std::fs::read(reading))
        .await
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    Ok(shikumi_contract::Sha256::of(&now))
}

/// refuses a timed build whose edited file isn't what its timed edit left, `timed`. another
/// write between the edit and the build would make it measure another state.
async fn unchanged(path: &Path, timed: shikumi_contract::Sha256) -> Result<(), String> {
    match digest(path).await? == timed {
        true => Ok(()),
        false => Err(format!(
            "{} changed between its timed edit and its timed build",
            path.display()
        )),
    }
}

/// a back-to-back row's first Cargo build of `tree`, incremental on, unmeasured and unchecked.
/// the row is the build after it.
async fn lead_cargo(
    bar: &Bar,
    isolation: &Isolation,
    tree: &Path,
    scenario: Scenario,
) -> Result<(), String> {
    let (cargo, tree, isolation) = (bar.cargo.cargo.clone(), tree.to_owned(), isolation.clone());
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
    let (cargo, tree, isolation) = (bar.cargo.cargo.clone(), tree.to_owned(), isolation.clone());
    let selection = bar.shikumi[0].selection;
    shikumi_parallel::blocking(move || {
        baseline::timings(&cargo, &tree, selection, scenario, &isolation)
    })
    .await
    .map_err(|e: baseline::BaselineError| e.to_string())
}

/// one Cargo build of `tree`, incremental on, measured as the baseline measures one: its
/// measurement, the crates it compiled and its counts. it runs on the blocking pool, alone. its
/// CPU comes from `RUSAGE_CHILDREN`, which no other child is reaped into while no other job runs.
async fn cargo_row(
    bar: &Bar,
    isolation: &Isolation,
    tree: &Path,
    scenario: Scenario,
    counted: bool,
    parts: &mut Parts,
) -> Result<(crate::measure::Measurement, u32, Option<Counts>, String), String> {
    let (cargo, tree, isolation) = (bar.cargo.cargo.clone(), tree.to_owned(), isolation.clone());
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
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    /// the rows a round times in the copies the round writes for every row, the bar's eight,
    /// which the planted rounds below walk.
    const IN_THE_ROUND_S_COPY: &[Scenario] = ROWS.split_at(SEQUENCE.len() + BACK_TO_BACK.len()).0;

    // a bar piped into a reader that stops early writes its lines to a pipe no one reads. a line
    // it can't write mustn't end it, since a bar that ends before its rounds' close leaves what
    // they added in the store. the pipe's read end is closed before the bar starts, so its first
    // line always fails to write.
    #[test]
    fn a_line_no_one_reads_leaves_the_bar_running() {
        let (read, write) = rustix::pipe::pipe().unwrap();
        drop(read);
        let ran = shikumi_testing::rerun("bar::tests::a_line_no_one_reads_inside")
            .stderr(std::process::Stdio::from(write))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&ran.stdout);
        assert!(
            ran.status.success() && stdout.contains("1 passed"),
            "the bar ended at a line it couldn't write, {}:\n{stdout}",
            ran.status
        );
    }

    #[test]
    #[ignore = "run with its stderr closed by a_line_no_one_reads_leaves_the_bar_running"]
    fn a_line_no_one_reads_inside() {
        say(format_args!("bar: a line no one reads"));
    }

    // the references of a round share the cores: as many at once as there are, up to the cores,
    // each with an equal share, so their slots, and the daemon connections a build opens for
    // each, never come to more than the cores together.
    #[test]
    fn references_share_the_cores_so_their_connections_stay_within_them() {
        let n = |value: usize| std::num::NonZeroUsize::new(value).unwrap();
        for cores in [1, 2, 7, 16, 64] {
            for planned in 0..=80 {
                let (at_once, slots) = sharing(n(cores), planned);
                assert!(
                    at_once.get() * slots.get() <= cores,
                    "{cores} cores, {planned} planned"
                );
                assert!(at_once.get() <= planned.max(1));
            }
        }
        assert_eq!(sharing(n(16), 3), (n(3), n(5)));
        assert_eq!(sharing(n(16), 40), (n(16), n(1)));
        assert_eq!(sharing(n(16), 1), (n(1), n(16)));
    }

    // the bar's rows are the only place a Rust-build scenario is run from, so one missing from
    // them would compile and never be measured.
    #[test]
    fn the_rows_hold_every_rust_build_scenario_once() {
        let builds: Vec<Scenario> = every_scenario()
            .into_iter()
            .filter(|scenario| scenario.compiles())
            .collect();
        for scenario in &builds {
            let times = ROWS.iter().filter(|row| *row == scenario).count();
            assert_eq!(times, 1, "{scenario:?} is in the bar's rows {times} times");
        }
        assert_eq!(ROWS.len(), builds.len());
    }

    /// every scenario the record contract names, from its own schema, so a check over them holds
    /// whatever's added to it.
    fn every_scenario() -> Vec<Scenario> {
        let schema = serde_json::to_value(schemars::schema_for!(Scenario)).unwrap();
        let variants = schema["oneOf"].as_array().unwrap();
        variants
            .iter()
            .map(|variant| serde_json::from_value(variant["const"].clone()).unwrap())
            .collect()
    }

    // a bar whose caller deletes runs no delete of its own, whether its rounds finished or one
    // failed. every path they added is still there and in a list, the failed round's too. a bar
    // that deletes runs the same command, so the stand-in would show it.
    #[test]
    fn a_bar_that_leaves_its_paths_deletes_none_and_lists_each() {
        shikumi_testing::passes_with_memory(
            "bar::tests::a_bar_that_leaves_its_paths_deletes_none_and_lists_each_inside",
            64 << 20,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_bar_that_leaves_its_paths_deletes_none_and_lists_each"]
    fn a_bar_that_leaves_its_paths_deletes_none_and_lists_each_inside() {
        shikumi_testing::in_memory_of_its_own();
        let left = Additions::Left;
        let deleted = Additions::Deleted { stop: None };
        for (additions, fails) in [(&left, false), (&left, true), (&deleted, false)] {
            let directory = tempfile::tempdir().unwrap();
            let lists = directory.path();
            let (ran, mut gathered) = (lists.join("ran"), crate::store::Gathered::default());
            let (mut planted, mut rounds) = (Vec::new(), Ok(()));
            for round in 0..2 {
                let tree = lists.join(format!("round-{round}"));
                std::fs::create_dir(&tree).unwrap();
                let path = lists.join(format!("added-{round}"));
                std::fs::write(&path, "").unwrap();
                planted.push(path.to_string_lossy().into_owned());
                let failed = fails && round == 1;
                let outcome = if failed {
                    Err("the round failed".to_owned())
                } else {
                    Ok(())
                };
                let round_ran = crate::store::Ran {
                    added: vec![planted[round].clone()],
                    ..crate::store::Ran::sweeping(Path::new(shikumi_testing::MEMORY))
                };
                let before = gathered.added().len();
                rounds = block_on(crate::store::end_round(
                    &tree,
                    outcome,
                    round_ran,
                    &mut gathered,
                    additions.stop(),
                ));
                let added = gathered.added()[before..].to_vec();
                list_added(lists, u32::try_from(round).unwrap(), &added)
                    .1
                    .unwrap();
                assert!(!tree.exists(), "the round's tree stayed");
            }
            // it says it ran, and deletes what it's told to.
            let mut command = std::process::Command::new("sh");
            command.args(["-c", "touch \"$0\"; xargs rm --", &ran.to_string_lossy()]);
            let ended = block_on(end_bar(rounds, (gathered, additions, lists), command));
            assert_eq!(ended.is_err(), fails, "{ended:?}");
            let leaves = matches!(additions, Additions::Left);
            assert_eq!(ran.exists(), !leaves, "{additions:?}");
            for (round, path) in planted.iter().enumerate() {
                assert_eq!(Path::new(path).exists(), leaves, "{additions:?}: {path}");
                let list = lists.join(format!("round-{round}-added.txt"));
                assert_eq!(std::fs::read_to_string(list).unwrap(), format!("{path}\n"));
            }
        }
    }

    // /home's reading as statvfs gave it when the stand-in stopped: df's used is 664.6 GB, under
    // the stop, while the size less what's available is 706 GB, past it.
    fn home(_: &Path) -> Result<Blocks, String> {
        Ok(Blocks {
            total: 243_923_968,
            free: 81_658_635,
            available: 71_513_131,
            size: 4096,
        })
    }

    // a disk that's grown past the stop by df's count.
    fn past(_: &Path) -> Result<Blocks, String> {
        Ok(Blocks {
            total: 243_923_968,
            free: 70_000_000,
            available: 60_000_000,
            size: 4096,
        })
    }

    fn stop_at(read: fn(&Path) -> Result<Blocks, String>) -> DiskStop {
        DiskStop {
            at: PathBuf::from("/home"),
            used: 690_000_000_000,
            read,
        }
    }

    // a round's store paths, as a stand-in round added them.
    const ROUND_PATHS: usize = 9413;
    const ROUND_BYTES: u64 = 2_503_106_560;

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    // the stop counts in use as df does: a disk under it by df's count, with a round's growth
    // still under it, starts its round without a flush, though its size less what's available
    // is past it.
    #[test]
    fn a_round_under_the_stop_as_df_counts_it_starts_without_a_flush() {
        let flush = || async { panic!("a disk under the stop was flushed") };
        assert_eq!(
            block_on(stop_at(home).before(0, ROUND_BYTES, flush)),
            Ok(None)
        );
    }

    // a round that would reach the stop, here past it, has the rounds before it deleted first,
    // and starts once that leaves the disk under the stop with the round's growth.
    #[test]
    fn a_round_that_would_reach_the_stop_starts_once_a_flush_takes_the_disk_under_it() {
        static FLUSHED: AtomicBool = AtomicBool::new(false);
        fn read(path: &Path) -> Result<Blocks, String> {
            match FLUSHED.load(Ordering::SeqCst) {
                true => home(path),
                false => past(path),
            }
        }
        let flush = || async {
            FLUSHED.store(true, Ordering::SeqCst);
            Ok((ROUND_PATHS, ROUND_BYTES))
        };
        let flushed = block_on(stop_at(read).before(7, ROUND_BYTES, flush));
        let in_use =
            |read: fn(&Path) -> Result<Blocks, String>| read(Path::new("/home")).unwrap().in_use();
        assert_eq!(
            flushed,
            Ok(Some(Flush {
                paths: ROUND_PATHS,
                bytes: ROUND_BYTES,
                used_before: in_use(past),
                used_after: in_use(home),
            }))
        );
    }

    // a round still past the stop once the rounds before it are deleted is refused, naming the
    // round, what the flush deleted and the stop.
    #[test]
    fn a_round_still_past_the_stop_after_a_flush_is_refused() {
        static FLUSHED: AtomicBool = AtomicBool::new(false);
        let flush = || async {
            FLUSHED.store(true, Ordering::SeqCst);
            Ok((ROUND_PATHS, ROUND_BYTES))
        };
        let refused = block_on(stop_at(past).before(4, ROUND_BYTES, flush)).unwrap_err();
        assert!(
            FLUSHED.load(Ordering::SeqCst),
            "no flush before refusing: {refused}"
        );
        assert!(
            refused.contains("round 4")
                && refused.contains(&format!("the {ROUND_PATHS} store paths"))
                && refused.contains("690000000000"),
            "{refused}"
        );
    }

    // a bar given a trace directory that isn't there makes it before its first round, rather than
    // lose the round to it once a build has been timed.
    #[test]
    fn a_bar_makes_the_directory_it_keeps_its_traces_in() {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path().join("work");
        let traces = directory.path().join("kept/traces");
        assert_eq!(kept_in(Some(&traces), &work).unwrap(), traces);
        let (_, kept) = list_added(&traces, 0, &[]);
        kept.unwrap();
        assert_eq!(kept_in(None, &work).unwrap(), work);
        assert!(
            !work.exists(),
            "a bar that keeps no traces made its work directory"
        );
    }

    // a bar under a limit still times its first round and starts a later one only before the limit.
    // with none it starts them all.
    #[test]
    fn a_round_starts_only_within_the_bar_s_limit_and_the_first_always() {
        let within = Some(Duration::from_secs(900));
        assert!(may_start(0, Duration::from_secs(900), within));
        assert!(may_start(1, Duration::from_millis(899_999), within));
        assert!(!may_start(1, Duration::from_secs(900), within));
        assert!(may_start(4, Duration::MAX, None));
    }

    // a bar of derivations times the rows of the round's own copy, and one asked for a row only the
    // owned sandbox has says so by name rather than time something else.
    #[test]
    fn a_bar_of_derivations_has_no_row_in_a_copy_of_its_own() {
        let rows = rows_under(Executor::Derivation, &[]).unwrap();
        assert!(rows.contains(&Scenario::Cold) && rows.contains(&Scenario::OneFunctionEdit));
        assert!(rows.iter().all(|row| !OWN_COPY.contains(row)), "{rows:?}");
        let refused = rows_under(Executor::Derivation, &[Scenario::EditAfterCold]).unwrap_err();
        assert!(
            refused.contains(&Scenario::EditAfterCold.name()),
            "{refused}"
        );
        assert_eq!(rows_under(Executor::OwnedSandbox, &[]), rows_chosen(&[]));
    }

    // chosen rows run in the round's order with the cold row they measure against, no choice runs
    // every row but those run only on request, and a row of the round's own copy runs only with
    // every row before it there, since it builds on them: one chosen without them is refused,
    // naming the first missing. a row on request runs once it's named, with its cold control.
    #[test]
    fn a_chosen_row_runs_with_the_cold_row_and_every_row_before_it_in_the_round_s_copy() {
        let unasked: Vec<Scenario> = ROWS
            .iter()
            .copied()
            .filter(|row| {
                ![
                    Scenario::ColdNearReserve,
                    Scenario::PublicSignatureNearReserve,
                ]
                .contains(row)
            })
            .collect();
        assert_eq!(rows_chosen(&[]).unwrap(), unasked);
        assert_eq!(
            rows_chosen(&[Scenario::ColdNearReserve]).unwrap(),
            [Scenario::Cold, Scenario::ColdNearReserve]
        );
        assert_eq!(
            rows_chosen(&[Scenario::PublicSignatureNearReserve]).unwrap(),
            [Scenario::Cold, Scenario::PublicSignatureNearReserve]
        );
        assert_eq!(
            rows_chosen(&[Scenario::NoOpAfterCold, Scenario::EditAfterCold]).unwrap(),
            [
                Scenario::Cold,
                Scenario::EditAfterCold,
                Scenario::NoOpAfterCold
            ]
        );
        // a short-memory row is refused whenever it's named, even with every row beside it, so
        // the refusal says it runs only when no row is named.
        let every: Vec<Scenario> = ROWS.to_vec();
        for chosen in [&[Scenario::PublicSignatureShortMemory][..], &every[..]] {
            let refused = rows_chosen(chosen).unwrap_err();
            assert!(
                refused.contains("runs only when no row is named"),
                "{refused}"
            );
        }
        assert_eq!(rows_chosen(&[Scenario::Cold]).unwrap(), [Scenario::Cold]);
        let refused = rows_chosen(&[Scenario::OneFunctionEdit]).unwrap_err();
        assert!(
            refused.contains(&Scenario::OneFunctionEdit.name())
                && refused.contains(&Scenario::NoOp.name()),
            "{refused}"
        );
        // the rows of the round's copy up to one, with every row before it, are a choice.
        assert_eq!(
            rows_chosen(&[
                Scenario::NoOp,
                Scenario::OneFunctionEdit,
                Scenario::PublicSignatureEdit,
                Scenario::SecondWorktreeCold,
            ])
            .unwrap(),
            [
                Scenario::Cold,
                Scenario::NoOp,
                Scenario::OneFunctionEdit,
                Scenario::PublicSignatureEdit,
                Scenario::SecondWorktreeCold
            ]
        );
    }

    // a row is in `OWN_COPY` exactly when its kind builds a copy of its own, and in
    // `BACK_TO_BACK` exactly when its kind is a back-to-back row's, so a list can't drift from
    // what the record says of a scenario.
    #[test]
    fn each_row_list_holds_exactly_the_scenarios_of_its_kind() {
        for scenario in every_scenario() {
            assert_eq!(
                OWN_COPY.contains(&scenario),
                scenario.own_copy().is_some(),
                "{scenario:?}"
            );
            assert_eq!(
                BACK_TO_BACK.contains(&scenario),
                scenario.back_to_back().is_some(),
                "{scenario:?}"
            );
        }
    }

    // every row in a copy of its own comes after the rows of the round's own copy, writes its
    // copies in a step of its own before its builds, times each candidate after a flush, and is
    // held beside a control among the bar's sequence.
    #[test]
    fn every_own_copy_row_writes_its_copies_then_times_each_candidate() {
        for scenario in OWN_COPY {
            let at = ROWS.iter().position(|row| *row == scenario).unwrap();
            assert!(at >= SEQUENCE.len() + BACK_TO_BACK.len(), "{scenario:?}");
            for builds in [1, 2] {
                let steps = round_steps(0, builds, &ROWS);
                let copy = steps
                    .iter()
                    .position(|step| *step == RoundStep::Copy(scenario))
                    .unwrap_or_else(|| panic!("{scenario:?} writes no copies of its own"));
                for side in 0..=builds {
                    assert_eq!(steps[copy + 1 + 2 * side], RoundStep::Flush);
                    assert!(matches!(
                        steps[copy + 2 + 2 * side],
                        RoundStep::Time(timed, _) if timed == scenario
                    ));
                }
            }
            let control = scenario
                .control()
                .expect("a row in a copy of its own has a control");
            assert!(
                SEQUENCE.contains(&control),
                "{scenario:?}'s control {control:?}"
            );
        }
    }

    // no two copies of a round share a salt: each row in a copy of its own counts past every
    // build's salt before it, so no build finds another copy's outputs.
    #[test]
    fn every_copy_of_a_round_takes_a_salt_of_its_own() {
        for builds in [1usize, 2, 3] {
            let mut salts = std::collections::BTreeSet::new();
            let dir = Path::new("/round");
            let copies = std::iter::once(Trees::new(dir, builds, false, 0))
                .chain(OWN_COPY.map(|scenario| Trees::own(dir, scenario, builds)));
            for trees in copies {
                for at in 0..builds {
                    assert!(salts.insert(trees.salt_of(at)), "{builds} builds");
                }
            }
        }
    }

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
            let steps = round_steps(3, 2, &ROWS);
            let mut names: Vec<Text> = std::iter::once(step_name(3, counted, None))
                .chain(
                    RoundPart::ALL
                        .iter()
                        .map(|part| step_name(3, counted, Some(part.name()))),
                )
                .chain(
                    steps
                        .iter()
                        .map(|&step| step_name(3, counted, Some(&step_part(step, &candidate)))),
                )
                .collect();
            for name in &names {
                for &edge in <Edge as clap::ValueEnum>::value_variants() {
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
        for &part in RoundPart::ALL {
            names.insert(step_name(0, false, Some(part.name())));
        }
        for step in round_steps(0, 2, &ROWS) {
            let RoundStep::Time(..) = step else { continue };
            let build = step_name(0, false, Some(&step_part(step, &candidate)));
            names.insert(build.clone());
            for &part in Part::ALL {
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
            for &part in Part::ALL {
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
            let steps = round_steps(number, shikumi, &ROWS);
            let timed = steps
                .iter()
                .filter(|step| matches!(step, RoundStep::Time(..)))
                .count();
            assert_eq!(timed, (1 + shikumi) * ROWS.len(), "round {number}");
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

    // within a round, the items the rows add, lead and timed for each row and each of a row's
    // leads, differ from each other, so each of those builds is of a state of its own. only the
    // hub's are public.
    #[test]
    fn back_to_back_builds_each_add_an_item_of_their_own() {
        let items = [
            item(
                Edit::OneFunction,
                Scenario::BackToBackLeafEdit,
                ItemFor::Lead(0),
            ),
            item(
                Edit::OneFunction,
                Scenario::BackToBackLeafEdit,
                ItemFor::Timed,
            ),
            item(
                Edit::PublicItem,
                Scenario::BackToBackHubEdit,
                ItemFor::Lead(0),
            ),
            item(
                Edit::PublicItem,
                Scenario::BackToBackHubEdit,
                ItemFor::Timed,
            ),
            item(
                Edit::OneFunction,
                Scenario::EditBesideOwnerCopy,
                ItemFor::Lead(1),
            ),
        ];
        let distinct: std::collections::BTreeSet<&String> = items.iter().collect();
        assert_eq!(distinct.len(), items.len());
        assert!(!items[0].contains("pub fn") && items[2].contains("pub fn"));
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
        let to = lead_kept_as(&kept_at, 0);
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
        let trees = Trees::new(directory.path(), 2, true, 0);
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
            conditions: None,
            short_memory: None,
            beside_owner: None,
            load: None,
        }
    }

    shikumi_closed::closed_set! {
        /// when a planted round builds its references: after each row, inside the row's step,
        /// the control, or once its timed builds are done, as the bar does.
        enum Order {
            EachRow,
            AfterTimed,
        }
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
                let side = match wrong {
                    true => one_action(b"planted wrong"),
                    false => one_action(&read),
                };
                Ok((side, Vec::new()))
            }
        };
        let mut planned = 0;
        for (iteration, step) in (0u32..).zip(round_steps(0, builds, IN_THE_ROUND_S_COPY)) {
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
                RoundStep::Copy(scenario) => {
                    unreachable!("{scenario:?} isn't a row of the round's copy")
                }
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
                    let outputs = one_action(&std::fs::read(trees[at].join("lib.rs")).unwrap());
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
        let marks = vec![crate::backend::Marked::default(); rows.rows.len()];
        rows.records(&marks).map_err(String::from)
    }

    /// an action index of one action whose output is named for `bytes`, so other bytes give
    /// another output.
    fn one_action(bytes: &[u8]) -> crate::backend::Side {
        let name = |what: &str| {
            shikumi_derivation::StorePath::from_base_name(&format!(
                "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{what}"
            ))
            .unwrap()
        };
        let digest = shikumi_contract::Sha256::of(bytes).to_string();
        crate::backend::Side {
            entries: vec![(name("unit.drv"), name(&digest[..16]))],
            state: PathBuf::new(),
        }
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
    // one as the control's reference, built in its row's step, does, and they run side by side.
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
        // the control, a reference built inside its row's step: it starts before the round's
        // later timed builds, which wait for it.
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
    // in its row's step gives: the same fields, its digest included, which is its timed build's
    // own, since each reference builds the state its timed build saw, copied before an edit
    // changed it.
    #[test]
    fn records_held_to_references_built_after_the_timed_builds_equal_those_built_after_each_row() {
        let (each_row, _) = run_planted(Order::EachRow, planting());
        let (after, _) = run_planted(Order::AfterTimed, planting());
        let after = after.unwrap();
        assert_eq!(each_row.unwrap(), after);
        let shikumi = round_steps(0, 2, IN_THE_ROUND_S_COPY)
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
        for &order in Order::ALL {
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
