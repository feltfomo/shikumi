//! the owned sandbox as an executor. a unit's program runs in one of the build's slots, in
//! Shikumi's own sandbox, seeing exactly what a daemon's Linux sandbox would show the action's
//! derivation's builder. its output is addressed by content and kept in Shikumi's cache, asserted
//! as docs/architecture/provenance.md says. sandbox.md beside it says what a run sees, its slot's
//! view and what bounds the view. this file also owns:
//!
//! - the run directories, [`Staging`], and each run's placement
//! - running a fused pair's codegen unit with a [`Release`]
//! - the engine's jobserver

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use shikumi_action::{Action, OUTPUT, builder};
use shikumi_derivation::{
    Hashing, ReferenceScanner, References, Sha256, SourceAddress, StoreDerivation, StoreDir,
    StorePath,
};
use shikumi_parallel::blocking;
use shikumi_sandbox::{Bind, Entries, Entry, Full, Sandbox, Slot, Spec, View, Watch, WatchLimit};
use shikumi_state::memory::Machine;
use shikumi_trace::{Chain, Moment, Resource, SetupPart, Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::StoreTransport;
use tokio::sync::{mpsc, oneshot};

use crate::closure::Closure;
use crate::jobserver::{self, Jobserver};
use crate::queue::Holder;
use crate::reserve::Reserve;
use crate::warm::{WarmDir, WarmStore};
use crate::workdir::{Claim, WorkDir};
use crate::{Core, EngineError};

/// the trace's part for each of [`shikumi_sandbox::SETUP_STEPS`] after the first, the unmounts,
/// which [`Trace::unmounts`] records with what it took down, in its order. the array's type holds
/// the two to one length.
const SANDBOX_PARTS: [SetupPart; shikumi_sandbox::SETUP_STEPS.len() - 1] = [
    SetupPart::StaleFiles,
    SetupPart::Files,
    SetupPart::Binds,
    SetupPart::Output,
    SetupPart::Scratch,
    SetupPart::ViewCopy,
    SetupPart::ScratchBinds,
    SetupPart::Links,
    SetupPart::Watch,
];

/// records `run`'s parts around its tool in `trace`: from the program's exec at `exec` to its
/// first step, each step from the one before, the steps after the tool from its exit, and the
/// program's exit after its last step at `exit`.
fn program_parts(trace: &Trace, unit: &UnitName, run: &crate::ToolRun, exec: u64, exit: u64) {
    if run.steps.is_empty() {
        return;
    }
    let mut from = exec;
    for &(part, end) in &run.steps {
        if end > run.start_ns && from < run.end_ns {
            from = run.end_ns;
        }
        trace.part(unit, part, from, end);
        from = end;
    }
    trace.part(unit, SetupPart::ProgramExit, from, exit);
    if let Some((read, released)) = run.release {
        trace.part(unit, SetupPart::Release, read, released);
    }
}

/// a run's step, recorded as stopped at the moment it's dropped unless the run's own span was
/// recorded first. a failed build drops the units still running, and a run whose sandbox fails
/// never reads its program's exit. an output released part way through a run names a span of that
/// run's step, which the trace refuses to be without.
struct Stopping<'a> {
    trace: &'a Trace,
    step: Step,
    unit: &'a UnitName,
    released: Vec<shikumi_trace::Release>,
    start: Moment,
    recorded: bool,
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        if !self.recorded {
            let (step, unit, end) = (self.step, Some(self.unit), self.trace.now());
            self.trace
                .record_stopped(step, unit, &self.released, self.start, end);
        }
    }
}

/// the device nodes a builder gets.
const DEVICES: [&str; 5] = ["null", "zero", "full", "random", "urandom"];

#[derive(Debug)]
pub(crate) struct Owned {
    sandbox: Sandbox,
    /// where each run's directory and jobserver is made.
    work: crate::WorkPlace<WorkDir>,
    next: AtomicU64,
    /// what every run is given whatever its unit: the builder's `/etc` files and the devices.
    files: Vec<(PathBuf, Vec<u8>)>,
    devices: Vec<Bind>,
    /// where units' warm directories come from and go to.
    pub(crate) warm: WarmStore,
    /// a token per core the process may use.
    tokens: usize,
    /// where the machine's available memory is read while runs write in a work directory in
    /// memory.
    machine: Option<Machine>,
    /// the pool everything running on the engine shares, while anything does.
    pool: Mutex<Weak<Jobserver>>,
}

/// one unit as the owned sandbox runs it.
pub(crate) struct Running<'a> {
    pub(crate) unit: &'a UnitName,
    pub(crate) action: &'a Action,
    /// what the program sees at named paths, by entry name. they're the action's named inputs and
    /// those of every node it reads.
    pub(crate) named: BTreeMap<OsString, StorePath>,
    pub(crate) drv: &'a StoreDerivation,
    /// the warm directory the program keeps, bound at its fixed path, if it keeps one.
    pub(crate) warm: Option<&'a WarmDir>,
    /// the program's output path, the derivation's own.
    pub(crate) out: String,
    /// the program's whole environment.
    pub(crate) env: std::collections::BTreeMap<String, String>,
    /// the plan, for what it says of its program's tool. that's the line that says when it ran,
    /// and whether the program takes the tool's token itself.
    pub(crate) tool: &'a dyn Tool,
}

/// [`crate::Plan::tool_ran`] and [`crate::Plan::takes_tokens`], for a run that holds its plan
/// without knowing its type.
pub(crate) trait Tool: Sync {
    fn tool_ran(&self, line: &str) -> Option<crate::ToolRun>;
    fn takes_tokens(&self) -> bool;
}

impl<P: crate::Plan> Tool for P {
    fn tool_ran(&self, line: &str) -> Option<crate::ToolRun> {
        crate::Plan::tool_ran(self, line)
    }

    fn takes_tokens(&self) -> bool {
        crate::Plan::takes_tokens(self)
    }
}

/// what a unit's program printed for the user, from its whole `log`. the line a pair's program says
/// to release its metadata unit, `released`, and the one it says its tool ran in are the engine's.
/// `ran` is given each run of its tool that it says.
pub(crate) fn for_the_user(
    log: &str,
    released: Option<&str>,
    tool: &dyn Tool,
    mut ran: impl FnMut(crate::ToolRun),
) -> String {
    let mut kept = String::with_capacity(log.len());
    for line in log.split_inclusive('\n') {
        let bare = line.trim_end_matches('\n');
        if released == Some(bare) {
            continue;
        }
        match tool.tool_ran(bare) {
            Some(run) => ran(run),
            None => kept.push_str(line),
        }
    }
    kept
}

/// what a fused pair's codegen unit hands its metadata unit.
#[derive(Debug)]
pub(crate) enum Handoff {
    /// the released files, alone in a run directory of the metadata unit's own, under
    /// [`RELEASED`], and the span that copied them there, which releases the metadata unit where
    /// the trace kept it.
    Released {
        number: u64,
        dir: PathBuf,
        said: Option<shikumi_trace::SpanId>,
    },
    /// a file couldn't be copied out, or the program ended without saying its metadata was
    /// written.
    Failed(crate::Unreleased),
    /// the codegen unit runs without the metadata unit, which then builds its own. that's so
    /// under derivations, where each unit is a derivation of its own.
    Alone,
    /// the pair is reused whole on what the metadata unit offered, as decided once `said` had
    /// released the codegen unit.
    Reused { said: shikumi_trace::Chain },
}

/// where in a released run directory the files wait, until the metadata unit names them after its
/// own output.
const RELEASED: &str = "released";

/// a running codegen unit's promise to its metadata unit. when its program writes `line`, `files`
/// inside its output are complete and stay as they are. a pair releases once. a run that fails in
/// memory for want of room before it released tells the metadata unit so, and its run again on
/// disk releases on a clone of `to`. one that released first leaves the metadata unit with that
/// release, and its run again has no `to`.
#[derive(Debug, Clone)]
pub(crate) struct Release {
    pub(crate) line: String,
    pub(crate) files: Vec<String>,
    pub(crate) to: Option<mpsc::Sender<Handoff>>,
    /// set once a run of the pair has handed its metadata unit a release, shared by every clone.
    pub(crate) handed: Arc<AtomicBool>,
}

/// a run in the owned sandbox that failed, and whether its program's tool had finished by then,
/// so what failed was the program's own work after the tool, such as placing what it made.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) error: EngineError,
    pub(crate) finished: bool,
}

impl From<EngineError> for Failed {
    fn from(error: EngineError) -> Self {
        Self {
            error,
            finished: false,
        }
    }
}

/// what a pair's channel holds at once. that's a run's word that it failed in memory, and its run
/// again's release.
pub(crate) const HANDOFFS: usize = 2;

/// an owned unit's output, addressed, and where its bytes are on disk, which its run directory
/// keeps until the build hands it to the cache.
#[derive(Debug)]
pub(crate) struct Staged {
    pub(crate) address: SourceAddress,
    pub(crate) nar_hash: Sha256,
    pub(crate) nar_size: u64,
    /// the output as the program wrote it, in a run directory the staging keeps until it's handed
    /// over.
    pub(crate) written: PathBuf,
}

impl Owned {
    pub(crate) fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }

    /// the owned sandbox over the engine's work directory `work`, after removing what engines
    /// that have ended left there.
    pub(crate) fn new(
        sandbox: Sandbox,
        work: &crate::WorkPlace,
        mut warm: WarmStore,
        (tokens, machine): (usize, Option<Machine>),
    ) -> std::io::Result<Self> {
        // the one on disk is claimed with the one in memory before any unit starts, so the sweep
        // of ended engines' leftovers there is file work at the build's start, never beside a
        // compiler.
        let work = work.try_map(|dir| WorkDir::claim_in(dir))?;
        warm.work_in(work.map(|dir| dir.own("warm")));
        warm.make_dirs()?;
        Ok(Self {
            sandbox,
            work,
            warm,
            tokens,
            machine,
            pool: Mutex::new(Weak::new()),
            next: AtomicU64::new(0),
            files: builder::files()
                .into_iter()
                .map(|(target, contents)| (PathBuf::from(target), contents.into_bytes()))
                .collect(),
            devices: devices(),
        })
    }
}

/// a bind for each of [`DEVICES`].
pub(crate) fn devices() -> Vec<Bind> {
    DEVICES
        .iter()
        .map(|device| {
            let node = PathBuf::from(format!("/dev/{device}"));
            Bind {
                source: node.clone(),
                target: node,
                writable: true,
            }
        })
        .collect()
}

/// what one slot's view may hold: its entries' mountpoints, a run's sorted copies, which take half
/// of this at most ([`shikumi_witness::copy::COPY_BYTES`]), and whatever a program writes beside
/// its output. docs/architecture/sandbox.md, "The view", says why a program's output isn't in it.
const VIEW_SIZE: std::num::NonZeroU64 = std::num::NonZeroU64::new(64 << 20).expect("64 MiB");

/// a slot's view, at the store's directory `store`.
pub(crate) fn view(store: &str) -> View {
    View {
        target: PathBuf::from(store),
        size: VIEW_SIZE,
    }
}

/// why a program failed that reached `full`, one of its slot's `view`'s bounds. it says what the
/// view holds, and that its output isn't counted in it.
fn view_filled(view: &View, full: Full) -> String {
    let bound = match full {
        Full::Bytes => format!("more than {} MiB", view.size.get() >> 20),
        Full::Inodes => format!("more than {} files, directories and links", view.inodes()),
    };
    format!(
        "\nit wrote {bound} into the store directory beside its output, which the owned sandbox \
         keeps in memory and bounds at that; its output, a run directory the engine binds there, \
         isn't counted"
    )
}

/// what a build lends each owned unit it runs: its run directories and its slots, and the unit's
/// claims on what bounds its run.
#[derive(Debug)]
pub(crate) struct Lending<'a, 'p> {
    pub(crate) staging: &'a Staging,
    /// where the run's directory goes, which its warm directory was seeded for.
    pub(crate) placement: Placement,
    pub(crate) slots: &'a Slots,
    /// the engine's pool of tokens, which the build holds while it runs.
    pub(crate) jobserver: &'a Jobserver,
    /// the unit's claim on a build slot, taken just before its process starts and given back
    /// when it exits.
    pub(crate) build_slot: crate::queue::Claim<'a>,
    /// the unit's place for unit work, given back as it queues for its build slot and taken again
    /// as its process exits. a fused pair's metadata unit has none.
    pub(crate) place: Option<&'a mut crate::queue::Place<'p>>,
    /// the unit's admission, given back as its build slot is granted.
    pub(crate) admitted: &'a mut crate::queue::Admission<'p>,
    /// the run's place against the machine's reserve, for a run that writes in memory, counted
    /// while its process holds the build slot.
    pub(crate) counted: Option<&'a crate::reserve::InMemory<'a>>,
}

/// `closures` ordered by how many paths each differs from `closure` by, fewest first. that's the
/// bind and unmount count a run on a slot that last had it would cost. each comparison walks both
/// in order and stops once it's past the best so far.
fn nearest_first(closures: Vec<Arc<Closure>>, closure: &Closure) -> Vec<Arc<Closure>> {
    let mut best = usize::MAX;
    let mut scored: Vec<(usize, Arc<Closure>)> = closures
        .into_iter()
        .map(|had| {
            let differs = differing(&had, closure, best);
            best = best.min(differs);
            (differs, had)
        })
        .collect();
    scored.sort_by_key(|(differs, _)| *differs);
    scored.into_iter().map(|(_, had)| had).collect()
}

/// how many paths are in one of `a` and `b` and not the other, counted no further than past
/// `bound`.
fn differing(a: &Closure, b: &Closure, bound: usize) -> usize {
    let (mut a, mut b) = (a.iter().peekable(), b.iter().peekable());
    let mut differs = 0;
    while differs <= bound {
        match (a.peek(), b.peek()) {
            (None, None) => break,
            (Some(_), None) => {
                differs += a.len();
                break;
            }
            (None, Some(_)) => {
                differs += b.len();
                break;
            }
            (Some(x), Some(y)) => match x.cmp(y) {
                std::cmp::Ordering::Equal => {
                    a.next();
                    b.next();
                }
                std::cmp::Ordering::Less => {
                    differs += 1;
                    a.next();
                }
                std::cmp::Ordering::Greater => {
                    differs += 1;
                    b.next();
                }
            },
        }
    }
    differs
}

/// a build's slots that no unit holds now. a slot is made when a unit finds none free. a unit
/// takes one as it sets up and gives it back once its process has ended. so a build has at most
/// one for each unit admitted and each unit in a build slot, three times its engine's build
/// slots. every one goes with the build.
#[derive(Debug, Default)]
pub(crate) struct Slots {
    free: Mutex<Vec<Lent>>,
    /// the first inotify limit a run in any of them said it ran into.
    unwatched: std::sync::OnceLock<WatchLimit>,
}

/// a slot's sandbox, whose view is the store's directory in every run it makes, and the engine's
/// claim on its work directory, held until the slot's processes are gone.
#[derive(Debug)]
pub(crate) struct Lent {
    /// only ever taken by the drop.
    slot: Option<Slot>,
    claim: Arc<Claim>,
    handed: Handed,
}

/// what a slot's next entries are the difference from. that's the closure its runs were last
/// handed, where each staged path of it was bound from, and how many runs took entries. a slot
/// whose run failed goes with its lent slot, so this is only ever what the slot has.
#[derive(Debug, Default)]
struct Handed {
    closure: Arc<Closure>,
    staged: HashMap<StorePath, PathBuf>,
    /// the named inputs' entries, by entry name, each with where it was bound from.
    named: BTreeMap<OsString, PathBuf>,
    /// what of the closure the last run was shown as sorted copies, which are no entries.
    sorted: BTreeSet<StorePath>,
    runs: u64,
}

impl Handed {
    /// the entries that make `closure`, less what of it is `sorted`, and the `named` entries, bound
    /// from `sources`, of what the slot has. a run whose closure is the last one's compares nothing
    /// of it. a path bound from another place than before, as one the store has taken since, goes
    /// and comes again, as does a named entry whose input changed, which is the one bind an edit
    /// that rebuilt it costs.
    fn entries(
        &self,
        closure: &Arc<Closure>,
        sorted: &BTreeSet<StorePath>,
        sources: &OnDisk,
        named: &BTreeMap<OsString, PathBuf>,
    ) -> Entries {
        let (mut removed, mut added): (Vec<&StorePath>, Vec<&StorePath>) = (Vec::new(), Vec::new());
        if !Arc::ptr_eq(&self.closure, closure) {
            removed.extend(self.closure.difference(closure));
            added.extend(closure.difference(&self.closure));
            removed.retain(|path| !self.sorted.contains(*path));
            added.retain(|path| !sorted.contains(*path));
        }
        for path in self.sorted.symmetric_difference(sorted) {
            if self.closure.contains(path) && closure.contains(path) {
                if sorted.contains(path) {
                    removed.push(path);
                } else {
                    added.push(path);
                }
            }
        }
        let moved = self
            .staged
            .iter()
            .filter(|(path, was)| sources.staged.get(*path) != Some(*was))
            .map(|(path, _)| path)
            .chain(
                sources
                    .staged
                    .keys()
                    .filter(|path| !self.staged.contains_key(*path)),
            )
            .filter(|path| self.closure.contains(path) && closure.contains(path))
            .filter(|path| !self.sorted.contains(*path) && !sorted.contains(*path));
        for path in moved {
            removed.push(path);
            added.push(path);
        }
        let mut removed: Vec<OsString> = removed
            .into_iter()
            .map(|path| OsString::from(path.base_name()))
            .collect();
        let mut added: Vec<Entry> = added
            .into_iter()
            .map(|path| Entry {
                name: OsString::from(path.base_name()),
                source: sources.of(path),
            })
            .collect();
        for (name, had) in &self.named {
            if named.get(name) != Some(had) {
                removed.push(name.clone());
            }
        }
        for (name, source) in named {
            if self.named.get(name) != Some(source) {
                added.push(Entry {
                    name: name.clone(),
                    source: source.clone(),
                });
            }
        }
        Entries {
            after: self.runs,
            removed,
            added,
        }
    }
}

impl Lent {
    fn slot(&mut self) -> &mut Slot {
        self.slot
            .as_mut()
            .expect("a lent slot is held until it's dropped")
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        // only a slot a unit held as it failed or was dropped gets here with its sandbox. the
        // build's end takes every other one's out first. the claim goes only once the slot's
        // processes have, since a program still running may write what it was bound.
        let Some(slot) = self.slot.take() else {
            return;
        };
        let claim = self.claim.clone();
        shikumi_sandbox::after_drop(move || {
            Slot::end_all([slot]);
            drop(claim);
        });
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        let lent = std::mem::take(
            self.free
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if lent.is_empty() {
            return;
        }
        // the build's slots end together in one job, which frees what each held as well. a job
        // for each, queued at once from a worker, starts a blocking thread for each the pool has
        // none idle for, under the pool's lock the next job's start then waits on (tokio 1.54.1,
        // runtime/blocking/pool.rs, `Spawner::spawn_task`).
        shikumi_sandbox::after_drop(move || {
            let mut claims = Vec::with_capacity(lent.len());
            let slots: Vec<Slot> = lent
                .into_iter()
                .filter_map(|mut lent| {
                    claims.push(Arc::clone(&lent.claim));
                    lent.slot.take()
                })
                .collect();
            Slot::end_all(slots);
            drop(claims);
        });
    }
}

impl Slots {
    /// the free slot whose last closure differs least from `closure`, since a run binds and
    /// unmounts the difference, or a new one whose view is at the store's directory `store`. the
    /// comparison grows with the closures, so it runs off the runtime's workers, on the closures
    /// the free slots had when it began. one another unit took meanwhile is passed over.
    async fn take(&self, owned: &Owned, store: &str, closure: &Arc<Closure>) -> Lent {
        let had: Vec<Arc<Closure>> = self
            .free
            .lock()
            .expect("no panic holds the slots")
            .iter()
            .map(|lent| Arc::clone(&lent.handed.closure))
            .collect();
        let ranked = match had.len() {
            0 => Vec::new(),
            1 => had,
            _ => {
                let closure = Arc::clone(closure);
                blocking(move || nearest_first(had, &closure)).await
            }
        };
        {
            let mut free = self.free.lock().expect("no panic holds the slots");
            let chosen = ranked.iter().find_map(|wanted| {
                free.iter()
                    .position(|lent| Arc::ptr_eq(&lent.handed.closure, wanted))
            });
            if let Some(at) = chosen.or_else(|| free.len().checked_sub(1)) {
                return free.swap_remove(at);
            }
        }
        Lent {
            slot: Some(owned.sandbox.slot(view(store))),
            claim: owned.work.dir.claim(),
            handed: Handed::default(),
        }
    }

    fn give_back(&self, lent: Lent) {
        self.free
            .lock()
            .expect("no panic holds the slots")
            .push(lent);
    }

    /// the inotify limit a run in the build's slots ran into, if one did.
    pub(crate) fn unwatched(&self) -> Option<WatchLimit> {
        self.unwatched.get().copied()
    }
}

/// the run directories of one build's owned units, all in one directory of the build's own. it
/// holds the outputs in them that dependents bind, and moves those that staged an output into the
/// cache's front tier. docs/architecture/execution.md says when each directory goes, and
/// memory-root.md how a run is placed. no directory that staged an output goes while the build
/// runs, so no removal is beside a unit's compile. the plan's inputs kept on disk are shown from
/// their trees, which the plan keeps, and are never removed here.
#[derive(Debug)]
pub(crate) struct Staging {
    state: Mutex<StagingState>,
    /// the build's one lease on the cache's copies, which keeps every copy a [`HeldBy::Found`]
    /// names until the build's units are done.
    leasing: Arc<shikumi_cache::Leasing>,
    /// the build's directories, for a build on the owned sandbox.
    dirs: Option<crate::WorkPlace<BuildDir>>,
    /// whether the memory filesystem filled during the build. every run that starts after goes
    /// to disk. it's the build's alone, so the next build decides afresh.
    filled: std::sync::atomic::AtomicBool,
    /// the machine's reserve, for a build whose work directory is in memory and whose engine
    /// reads the machine.
    reserve: Option<crate::reserve::Reserve>,
    /// the claims on the work directories the run directories are in, held by their removal
    /// when the staging is dropped, so each engine directory goes after them.
    claim: Vec<Arc<Claim>>,
}

/// a build's directory in one of the engine's work directories, and that work directory, which
/// it's set aside in once the build returns.
#[derive(Debug)]
struct BuildDir {
    dir: PathBuf,
    root: PathBuf,
}

#[derive(Debug, Default)]
struct StagingState {
    /// every run directory, by the run's number.
    runs: HashMap<u64, Run>,
    /// what holds each path the build has outside the store.
    held: HashMap<StorePath, HeldBy>,
    /// what the build has put in the store of its own, or found there as it went to.
    exported: HashSet<StorePath>,
}

/// what holds a path for a build, outside the store. of two holders of one path, whose bytes are
/// the same, the one earlier here is the one every reader is given.
#[derive(Debug, Clone)]
pub(crate) enum HeldBy {
    /// the run that staged it, by its number.
    Run(u64),
    /// the cache, which was its home before the build and whose copy holds. units bind it from
    /// there, and the build's result names it.
    Found(shikumi_cache::Cached),
    /// a tree the plan keeps, for the input at `input` among the plan's.
    Tree { at: PathBuf, input: usize },
    /// the cache, which the build hands its downloads to.
    Downloaded(shikumi_cache::Cached),
}

impl HeldBy {
    fn rank(&self) -> u8 {
        match self {
            Self::Run(_) => 0,
            Self::Found(_) => 1,
            Self::Tree { .. } => 2,
            Self::Downloaded(_) => 3,
        }
    }
}

#[derive(Debug)]
struct Run {
    dir: PathBuf,
    /// the output staged from it and where it is inside `dir`, once the program wrote one and it
    /// was addressed; [`StagingState::held`] names this run for that path for as long.
    staged: Option<(StorePath, PathBuf)>,
    placement: Placement,
    /// whether a run's work may still write in the directory, from its start until the run that
    /// began it returns or is dropped.
    running: bool,
}

/// a run's directory while its run may still write there, which says it has ended once dropped,
/// whether its run returned or was stopped part way.
struct Begun<'a> {
    staging: &'a Staging,
    number: u64,
}

impl Drop for Begun<'_> {
    fn drop(&mut self) {
        if let Some(run) = self.staging.lock().runs.get_mut(&self.number) {
            run.running = false;
        }
    }
}

/// what staging a run's output did.
#[derive(Debug, PartialEq, Eq)]
enum Stage {
    /// it's the build's copy of those bytes.
    New,
    /// another run staged the same bytes first. `kept` is that run's output, which dependents
    /// bind, and this run's directory goes once the reserve has drained it, or with the
    /// build's.
    Same { kept: PathBuf },
}

/// where outputs' bytes are on disk: where what holds each for the build has it, and in the store
/// for every other.
#[derive(Debug)]
pub(crate) struct OnDisk {
    staged: HashMap<StorePath, PathBuf>,
    dir: StoreDir,
}

impl OnDisk {
    pub(crate) fn of(&self, path: &StorePath) -> PathBuf {
        self.staged
            .get(path)
            .cloned()
            .unwrap_or_else(|| PathBuf::from(self.dir.display(path)))
    }
}

/// where a run's directory goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placement {
    /// in the engine's work directory.
    Work,
    /// on disk, since the memory filesystem the work directory is on filled.
    Disk,
}

/// the most free space a memory filesystem keeps for a run's directory, and the share of the
/// filesystem's size it keeps where that's less. with less free, a run that starts goes to disk,
/// and a run that fails is taken to have failed for want of room. a run's output and its
/// program's scratch are what it holds, so this is a generous run's worth, not a bound on what
/// the build keeps there.
pub(crate) const RUN_ROOM: u64 = 256 << 20;
const RUN_ROOM_SHARE: u64 = 2;

/// whether the memory filesystem the work directory `work` is on has less free than a run's
/// room, none where it can't be read.
fn short_of_room(work: &Path) -> Option<bool> {
    let room = shikumi_state::memory::space_at(work)?;
    Some(room.free < RUN_ROOM.min(room.size / RUN_ROOM_SHARE))
}

/// what says `error`, a run's that wrote at `dir`, failed for want of room on the memory
/// filesystem `dir` is on. that's its own words, or less free than a run's room as it failed. a
/// compile error a run would have hit anyway, caught by the second, costs a run again that fails
/// the same way.
fn ran_out_at(error: &EngineError, dir: &Path) -> Option<shikumi_trace::RanOut> {
    if names_no_space(error) {
        return Some(shikumi_trace::RanOut::NoSpace);
    }
    short_of_room(dir)
        .filter(|short| *short)
        .map(|_| shikumi_trace::RanOut::FreeSpace)
}

/// what the C library calls `ENOSPC` in the C locale, which every program in the owned sandbox
/// runs in. the sandbox's environment names no locale, its view holds no locale data, and rustc
/// never sets one. it's how a compiler's error says it ran out of room, the `ENOSPC`
/// entry of glibc 2.44's sysdeps/gnu/errlist.h, which Rust's `io::Error` and LLVM both print.
pub const NO_SPACE: &str = "No space left on device";

impl Staging {
    /// the run directories of a build of `units` on `owned`, or of one that runs nothing in the
    /// owned sandbox, beside `trees`, the plan's inputs shown from disk, each with its holder, with
    /// the build's lease on the cache. its maps start with room for a run and an output a unit, so
    /// a build whose units each run once grows neither.
    pub(crate) fn new(
        owned: Option<&Owned>,
        trees: HashMap<StorePath, HeldBy>,
        leasing: Arc<shikumi_cache::Leasing>,
        units: usize,
    ) -> Self {
        let dirs = owned.map(|owned| {
            let number = owned.next.fetch_add(1, Ordering::Relaxed);
            owned.work.map(|work| BuildDir {
                dir: work.build_dir(number),
                root: work.root().to_owned(),
            })
        });
        // a build whose runs are in memory writes there, and keeps the machine's reserve while it
        // does.
        let in_memory = dirs
            .as_ref()
            .is_some_and(|dirs: &crate::WorkPlace<BuildDir>| dirs.disk.is_some());
        let reserve = owned
            .and_then(|owned| owned.machine.clone())
            .filter(|_| in_memory)
            .map(crate::reserve::Reserve::of_build);
        Self {
            state: Mutex::new(StagingState {
                runs: HashMap::with_capacity(units),
                held: {
                    let mut held = HashMap::with_capacity(units + trees.len());
                    held.extend(trees);
                    held
                },
                ..StagingState::default()
            }),
            leasing,
            dirs,
            filled: std::sync::atomic::AtomicBool::new(false),
            reserve,
            claim: owned
                .map(|owned| owned.work.iter().map(WorkDir::claim).collect())
                .unwrap_or_default(),
        }
    }

    /// where the next run goes. it's on disk once the build has filled, once the memory filesystem
    /// has less free than a run's room, or once the machine's reserve wouldn't hold with the run
    /// in memory, each of which fills it for the rest of the build. it's the work directory
    /// otherwise, and always for a build whose work directory isn't in memory. both readings are
    /// file reads, taken in one job on the blocking pool, so a slow `/proc` or filesystem holds
    /// this placement and never a worker.
    pub(crate) async fn placement(&self) -> Placement {
        let machine = self.reserve.as_ref().and_then(Reserve::to_read);
        let work = self
            .in_memory()
            .filter(|_| !self.filled())
            .map(Path::to_owned);
        let (available, short) = match (machine, work) {
            (None, None) => (None, None),
            (machine, work) => {
                blocking(move || {
                    (
                        machine.and_then(|machine| machine.available()),
                        work.and_then(|work| short_of_room(&work)),
                    )
                })
                .await
            }
        };
        let admitted = self
            .reserve
            .as_ref()
            .is_none_or(|reserve| reserve.admits(available));
        if self.in_memory().is_none() {
            return Placement::Work;
        }
        if self.filled() {
            return Placement::Disk;
        }
        if short == Some(true) || !admitted {
            self.fill();
            return Placement::Disk;
        }
        Placement::Work
    }

    /// whether a run placed at `placement` makes its directory in memory.
    pub(crate) fn writes_in_memory(&self, placement: Placement) -> bool {
        placement == Placement::Work && self.in_memory().is_some()
    }

    /// the machine's reserve, for a build whose runs it keeps.
    pub(crate) fn reserve(&self) -> Option<&Reserve> {
        self.reserve.as_ref()
    }

    /// whether the build stopped placing runs in memory, the machine's memory near its reserve or
    /// unreadable.
    pub(crate) fn drained(&self) -> bool {
        self.reserve.as_ref().is_some_and(Reserve::drained)
    }

    /// why the build stopped placing runs in memory, if it did.
    pub(crate) fn why_drained(&self) -> Option<crate::Drained> {
        self.reserve.as_ref().and_then(Reserve::why_drained)
    }

    /// the work directory the build's runs start in, for a build whose work directory is in
    /// memory, with one on disk beside it.
    fn in_memory(&self) -> Option<&Path> {
        let dirs = self.dirs.as_ref()?;
        dirs.disk.as_ref()?;
        Some(&dirs.dir.root)
    }

    /// whether the memory filesystem filled during the build.
    pub(crate) fn filled(&self) -> bool {
        self.filled.load(Ordering::SeqCst)
    }

    /// sends every run that starts from now to disk.
    pub(crate) fn fill(&self) {
        self.filled.store(true, Ordering::SeqCst);
    }

    /// what says `error`, a run's in the memory filesystem, failed for want of room there, as
    /// [`ran_out_at`] reads it, or failed once the machine's memory neared its reserve, as a run
    /// the reserve stopped does. none for a build whose work directory isn't in memory.
    pub(crate) fn ran_out(&self, error: &EngineError) -> Option<shikumi_trace::RanOut> {
        ran_out_at(error, self.in_memory()?)
            .or_else(|| self.drained().then_some(shikumi_trace::RanOut::Memory))
    }

    /// sets the build's directory aside whole, every run directory in it, for a remover off every
    /// unit's path. it's one rename, on the build's return, once nothing it ran reads the
    /// directory.
    pub(crate) fn set_aside(&self) -> std::io::Result<()> {
        let Some(dirs) = &self.dirs else {
            return Ok(());
        };
        let mut state = self.lock();
        crate::aside::set_aside(&dirs.dir.root, &dirs.dir.dir)?;
        if let Some(disk) = &dirs.disk
            && disk.dir.exists()
        {
            crate::aside::set_aside(&disk.root, &disk.dir)?;
        }
        // what failed to go aside stays recorded, for the staging's drop to remove.
        state.runs.clear();
        state
            .held
            .retain(|_, holder| !matches!(holder, HeldBy::Run(_)));
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StagingState> {
        self.state.lock().expect("no panic holds the staging")
    }

    /// records run `number` of the build, in the directory `placement` puts it in, and gives that
    /// directory.
    fn begin(&self, number: u64, placement: Placement) -> PathBuf {
        let dir = self
            .dirs
            .as_ref()
            .expect("only a build on the owned sandbox makes run directories")
            .at(placement)
            .dir
            .join(number.to_string());
        let run = Run {
            dir: dir.clone(),
            staged: None,
            placement,
            running: true,
        };
        let mut state = self.lock_with_room(|state| &mut state.runs);
        in_room(&mut state.runs, number, run);
        dir
    }

    /// the staging's lock, with room in the map `of` picks for one more entry. a full map is
    /// grown into a table allocated with the lock let go, which goes in under the lock in place of
    /// the old, freed after. only a run retried or a download
    /// takes more than the room [`Staging::new`] makes.
    fn lock_with_room<K: std::hash::Hash + Eq, V>(
        &self,
        of: fn(&mut StagingState) -> &mut HashMap<K, V>,
    ) -> std::sync::MutexGuard<'_, StagingState> {
        loop {
            let mut state = self.lock();
            let map = of(&mut state);
            if map.len() < map.capacity() {
                return state;
            }
            let wanted = (map.capacity() * 2).max(64);
            drop(state);
            let mut bigger = HashMap::with_capacity(wanted);
            let mut state = self.lock();
            let map = of(&mut state);
            if map.capacity() < wanted {
                bigger.extend(map.drain());
                std::mem::swap(map, &mut bigger);
            }
            drop(state);
            drop(bigger);
        }
    }

    /// removes the directory of each run in memory that ended without staging an output, such
    /// as one the machine's reserve stopped, so its memory goes back now rather than with the
    /// build's directory.
    pub(crate) async fn free_ended(&self) {
        if self.in_memory().is_none() {
            return;
        }
        let dirs: Vec<PathBuf> = {
            let mut state = self.lock();
            let ended: Vec<u64> = state
                .runs
                .iter()
                .filter(|(_, run)| {
                    run.placement == Placement::Work && !run.running && run.staged.is_none()
                })
                .map(|(&number, _)| number)
                .collect();
            ended
                .into_iter()
                .filter_map(|number| state.runs.remove(&number))
                .map(|run| run.dir)
                .collect()
        };
        if !dirs.is_empty() {
            blocking(move || remove_dirs(&dirs)).await;
        }
    }

    /// the build's lease, which every read of the cache's rows the build makes adds to.
    pub(crate) fn leasing(&self) -> Arc<shikumi_cache::Leasing> {
        Arc::clone(&self.leasing)
    }

    /// says `holder` has `path`, unless one a reader is given before it does.
    fn hold(&self, path: StorePath, holder: HeldBy) {
        let mut state = self.lock_with_room(|state| &mut state.held);
        let had = state.held.get(&path).map(HeldBy::rank);
        if had.is_none_or(|had| holder.rank() < had) {
            in_room(&mut state.held, path, holder);
        }
    }

    /// says the build downloaded what `row` names.
    pub(crate) fn fetched(&self, row: shikumi_cache::Cached) {
        self.hold(row.path.clone(), HeldBy::Downloaded(row));
    }

    /// adds `rows`, read under the build's lease, to the outputs the build binds from the cache.
    pub(crate) fn cache(&self, rows: HashMap<StorePath, shikumi_cache::Cached>) {
        for (path, row) in rows {
            self.hold(path, HeldBy::Found(row));
        }
    }

    /// the rows of every output the build found in the cache, once its units are done, and the
    /// lease on their copies let go, since nothing binds them any more.
    pub(crate) fn take_cached(&self) -> HashMap<StorePath, shikumi_cache::Cached> {
        let held = std::mem::take(&mut self.lock().held);
        self.leasing.release();
        held.into_iter()
            .filter_map(|(path, holder)| match holder {
                HeldBy::Found(row) => Some((path, row)),
                HeldBy::Run(_) | HeldBy::Tree { .. } | HeldBy::Downloaded(_) => None,
            })
            .collect()
    }

    /// where each of `paths` is on disk, in the store `dir` unless something of the build's holds
    /// it. a staged output is read from its run directory, which stays as long as the build does,
    /// and a cached one from the copy its lease keeps.
    pub(crate) fn located<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a StorePath>,
        dir: &StoreDir,
    ) -> OnDisk {
        let state = self.lock();
        let staged = paths
            .into_iter()
            .filter_map(|path| {
                let at = match state.held.get(path)? {
                    HeldBy::Run(_) => state.staged_at(path)?.1.clone(),
                    HeldBy::Found(row) | HeldBy::Downloaded(row) => row.copy(self.leasing.dir()),
                    HeldBy::Tree { at, .. } => at.clone(),
                };
                Some((path.clone(), at))
            })
            .collect();
        OnDisk {
            staged,
            dir: dir.clone(),
        }
    }

    /// stages a run's output for the units that read it to bind. an output another run of the
    /// build already staged has the same bytes, so dependents bind that one, and this is where.
    fn stage(&self, number: u64, path: StorePath, output: PathBuf) -> Stage {
        let named = path.clone();
        let mut state = self.lock_with_room(|state| &mut state.held);
        if let Some((_, kept)) = state.staged_at(&path) {
            return Stage::Same { kept: kept.clone() };
        }
        let run = state
            .runs
            .get_mut(&number)
            .expect("a run is begun before it's staged");
        run.staged = Some((named, output));
        in_room(&mut state.held, path, HeldBy::Run(number));
        Stage::New
    }

    /// whether the build has seen `path` into the store.
    pub(crate) fn is_exported(&self, path: &StorePath) -> bool {
        self.lock().exported.contains(path)
    }

    /// what holds `path` for the build, where the store may lack it.
    pub(crate) fn to_export(&self, path: &StorePath) -> Option<HeldBy> {
        self.lock().to_export(path).cloned()
    }

    /// which of `paths` the store may lack, since something of the build's holds them.
    pub(crate) fn unexported<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a StorePath>,
    ) -> Vec<StorePath> {
        let state = self.lock();
        paths
            .into_iter()
            .filter(|path| state.to_export(path).is_some())
            .cloned()
            .collect()
    }

    /// marks `paths` as in the store.
    pub(crate) fn export(&self, paths: impl IntoIterator<Item = StorePath>) {
        self.lock().exported.extend(paths);
    }

    /// where each of `paths` that's staged is once [`Staging::hand_over`] has moved the build's
    /// directory on its run's filesystem to the one `to` names for that filesystem. one a publish
    /// put in the store is handed over too. its home is the cache, and the store's copy is an
    /// export. docs/architecture/execution.md, "The hand-over", says what a crash part way leaves.
    pub(crate) fn handable(
        &self,
        paths: &[StorePath],
        to: &crate::WorkPlace,
    ) -> Vec<(StorePath, PathBuf)> {
        let Some(dirs) = &self.dirs else {
            return Vec::new();
        };
        let state = self.lock();
        paths
            .iter()
            .filter_map(|path| {
                let (number, output) = state.staged_at(path)?;
                let run = state.runs.get(&number)?;
                let inside = output
                    .strip_prefix(&dirs.at(run.placement).dir)
                    .expect("a run stages its outputs in its own directory, in the build's");
                Some((path.clone(), to.at(run.placement).join(inside)))
            })
            .collect()
    }

    /// moves each run directory that staged an output to the one `to` names for its filesystem,
    /// with one rename each, so the front tier holds what the cache's rows name and nothing a run
    /// that failed or gave bytes another run staged first left. then it sets the build's
    /// directory aside with what's left in it, for its engine's remover.
    pub(crate) fn hand_over(&self, to: &crate::WorkPlace) -> Result<(), (PathBuf, std::io::Error)> {
        let Some(dirs) = &self.dirs else {
            return Ok(());
        };
        let mut state = self.lock();
        for to in to.iter() {
            std::fs::create_dir_all(to).map_err(|error| (to.clone(), error))?;
        }
        let StagingState { runs, held, .. } = &mut *state;
        for (&number, run) in runs.iter() {
            // a run stages one output, whose holder is the run that staged it first.
            let first = run.staged.as_ref().is_some_and(
                |(path, _)| matches!(held.get(path), Some(HeldBy::Run(first)) if *first == number),
            );
            if !first {
                continue;
            }
            let into = to.at(run.placement).join(number.to_string());
            std::fs::rename(&run.dir, &into).map_err(|error| (run.dir.clone(), error))?;
        }
        state.runs.clear();
        state
            .held
            .retain(|_, holder| !matches!(holder, HeldBy::Run(_)));
        drop(state);
        crate::aside::set_aside(&dirs.dir.root, &dirs.dir.dir)
            .map_err(|error| (dirs.dir.dir.clone(), error))?;
        if let Some(disk) = &dirs.disk
            && disk.dir.exists()
        {
            crate::aside::set_aside(&disk.root, &disk.dir)
                .map_err(|error| (disk.dir.clone(), error))?;
        }
        Ok(())
    }
}

/// inserts into one of the staging's maps under its lock, which the map already has room for. a
/// table grown there would allocate with every unit's task waiting on the lock, and where
/// transparent huge pages are on, a fresh page can fault in a huge page as it does (Linux v7.3.1,
/// mm/huge_memory.c, `do_huge_pmd_anonymous_page`).
fn in_room<K: std::hash::Hash + Eq, V>(map: &mut HashMap<K, V>, key: K, value: V) {
    debug_assert!(
        map.len() < map.capacity(),
        "a staging map grew under its lock, at {} entries",
        map.len()
    );
    map.insert(key, value);
}

impl StagingState {
    /// the run `path` is staged from, and where its output is.
    fn staged_at(&self, path: &StorePath) -> Option<(u64, &PathBuf)> {
        let Some(&HeldBy::Run(number)) = self.held.get(path) else {
            return None;
        };
        let (_, output) = self.runs.get(&number)?.staged.as_ref()?;
        Some((number, output))
    }

    fn to_export(&self, path: &StorePath) -> Option<&HeldBy> {
        self.held
            .get(path)
            .filter(|_| !self.exported.contains(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let state = self.state.get_mut().expect("no panic holds the staging");
        let dirs: Vec<PathBuf> = state.runs.drain().map(|(_, run)| run.dir).collect();
        // only a build that failed or was dropped leaves directories here. one that returned set
        // its directory aside.
        if !dirs.is_empty() {
            let claim = std::mem::take(&mut self.claim);
            shikumi_sandbox::after_drop(move || {
                remove_dirs(&dirs);
                drop(claim);
            });
        }
    }
}

/// removes run directories, which hold only what their programs wrote, however
/// they left it. one left behind by a failure here is scratch, never anything a later build reads.
fn remove_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = shikumi_tree::remove_tree(dir);
    }
}

impl Owned {
    /// the engine's pool of a token per core. builds and confirmations running at once share one,
    /// so together they stay within the machine's cores. the first to need it makes it, and it
    /// goes once the last lets it go.
    pub(crate) fn pool(&self) -> Result<Arc<Jobserver>, EngineError> {
        let mut shared = self.pool.lock().expect("no panic holds the engine's pool");
        if let Some(pool) = shared.upgrade() {
            return Ok(pool);
        }
        let path = self
            .work
            .dir
            .jobserver(self.next.fetch_add(1, Ordering::Relaxed));
        let pool = Arc::new(
            Jobserver::new(&path, self.tokens)
                .map_err(|source| EngineError::Io { path, source })?,
        );
        *shared = Arc::downgrade(&pool);
        Ok(pool)
    }

    /// copies `files` out of a running unit's output, `from`, into a new run directory, for its
    /// metadata unit. the process goes on while the copy runs. what keeps the copy whole is the
    /// program's promise, a pair's, never to write the files again once it has said its line,
    /// which the Rust builder keeps (its `move_outputs`). the program can still change the output
    /// under the copy, so it's copied without following a link on the way, and a file that isn't
    /// a regular file is refused, so the metadata unit gets nothing its inputs don't give it.
    async fn hand(
        &self,
        staging: &Staging,
        from: Writing<'_>,
        files: &[String],
    ) -> Result<(u64, PathBuf), crate::Unreleased> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let dir = staging.begin(number, staging.placement().await);
        let (released, files, written) = (dir.join(RELEASED), files.to_vec(), from.dir);
        let copied = blocking(move || {
            use std::os::fd::AsFd;
            let output = std::fs::File::open(&written).map_err(|error| (None, error))?;
            for file in files {
                let to = released.join(&file);
                let parent = to.parent().expect("a released file is under its directory");
                std::fs::create_dir_all(parent)
                    .and_then(|()| {
                        shikumi_tree::copy_out(output.as_fd(), std::path::Path::new(&file), &to)
                    })
                    .map_err(|error| (Some(file), error))?;
            }
            Ok(())
        })
        .await;
        if let Err((file, error)) = copied {
            let name = from.name;
            return Err(crate::Unreleased {
                what: match file {
                    Some(file) => format!("copying {file} out of {name}: {error}"),
                    None => format!("opening {name} to copy out of it: {error}"),
                },
                errno: error.raw_os_error(),
            });
        }
        Ok((number, dir))
    }
}

/// a running unit's output as [`Owned::hand`] copies out of it. it's the run directory its
/// program writes, and the output's name, for a failure to give.
#[derive(Debug)]
struct Writing<'a> {
    dir: PathBuf,
    name: &'a str,
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// runs a unit's action in the owned sandbox and addresses its output, staging it for the
    /// units that read it directly. with a `release`, it also hands the released file over as
    /// soon as the program says it's written. its steps are `chain`'s sequence. what the program
    /// printed comes back beside its output, for the build to show, with why each source it lists
    /// that had no sorted copy was shown as found.
    pub(crate) async fn run_owned(
        &self,
        owned: &Owned,
        lent: Lending<'_, '_>,
        running: Running<'_>,
        release: Option<Release>,
        trace: &Arc<Trace>,
        chain: &mut Chain,
    ) -> Result<(Staged, Vec<u8>, Vec<shikumi_witness::AsFound>), Failed> {
        let Running {
            unit,
            action,
            named,
            drv,
            warm,
            out,
            env,
            tool,
        } = running;
        let mut printed = Vec::new();
        let mut as_found = Vec::new();
        let Lending {
            staging,
            placement,
            slots,
            jobserver,
            build_slot,
            mut place,
            admitted,
            counted,
        } = lent;
        let dir = &self.dir;
        let path = drv
            .output(OUTPUT)
            .expect("an action's derivation has its one output")
            .clone();
        // working out the run, its closure, run directory, slot and binds, is the first of its
        // sandbox's setup. a query the closure makes is a step inside it.
        let setting_up = trace.now();
        let mut at = setting_up.ns();
        let mut step = |part: SetupPart| {
            let now = monotonic_ns();
            trace.part(unit, part, at, now);
            at = now;
        };
        let closure = self
            .closures
            .of(
                self.store.as_ref(),
                action.inputs(),
                trace,
                unit,
                &mut chain.clone(),
            )
            .await?;
        step(SetupPart::Closure);
        let number = owned.next.fetch_add(1, Ordering::Relaxed);
        let run_dir = staging.begin(number, placement);
        let _begun = Begun { staging, number };
        let making = run_dir.clone();
        blocking(move || std::fs::create_dir_all(&making))
            .await
            .map_err(|source| EngineError::Io {
                path: run_dir.clone(),
                source,
            })?;
        step(SetupPart::RunDirectory);
        let mut lent = slots.take(owned, dir.as_str(), &closure).await;
        step(SetupPart::SlotChoice);
        // the program writes its output into this run directory, bound at its output path in
        // the slot's view for the run.
        let written = run_dir.join(path.base_name());
        let making = written.clone();
        if let Err(source) = blocking(move || std::fs::create_dir(&making)).await {
            return Err(EngineError::Io {
                path: written,
                source,
            }
            .into());
        }
        step(SetupPart::OutputDirectory);
        let sources = staging.located(closure.iter(), dir);
        let shown_sorted: Vec<Entry> = action
            .sorted_inputs()
            .iter()
            .map(|path| Entry {
                name: OsString::from(path.base_name()),
                source: sources.of(path),
            })
            .collect();
        let (handed, sources, named, entries) = {
            let (handed, closure) = (std::mem::take(&mut lent.handed), Arc::clone(&closure));
            let sorted = action.sorted_inputs().clone();
            // the difference from the slot's last run, which grows with the closure.
            blocking(move || {
                let named: BTreeMap<OsString, PathBuf> = named
                    .into_iter()
                    .map(|(entry, path)| (entry, sources.of(&path)))
                    .collect();
                let entries = handed.entries(&closure, &sorted, &sources, &named);
                (handed, sources, named, entries)
            })
            .await
        };
        lent.handed = handed;
        step(SetupPart::Entries);
        let mut binds = Vec::with_capacity(owned.devices.len() + 2);
        binds.extend(owned.devices.iter().cloned());
        // the session is shown where its program works in it, inside the run's own scratch, so
        // nothing of the session's moves for the run and it stays on its own filesystem.
        if let Some(warm) = warm {
            binds.push(Bind {
                source: warm.session(),
                target: warm.bound_at().to_owned(),
                writable: true,
            });
        }
        binds.push(Bind {
            source: jobserver.path().to_owned(),
            target: PathBuf::from(jobserver::IN_SANDBOX),
            writable: true,
        });
        let spec = Spec {
            program: PathBuf::from(action.program().absolute(dir)),
            arg0: OsString::from(action.program().arg0()),
            args: action.args(&out).into_iter().map(OsString::from).collect(),
            env: env
                .into_iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value)))
                .collect(),
            binds,
            entries: Some(entries),
            output: Some(Entry {
                name: OsString::from(path.base_name()),
                source: written.clone(),
            }),
            sorted: shown_sorted,
            files: owned.files.clone(),
            dirs: vec![PathBuf::from(builder::BUILD_DIR)],
            cwd: PathBuf::from(builder::BUILD_DIR),
            hostname: builder::HOSTNAME.to_owned(),
            uid: builder::UID,
            gid: builder::GID,
            file_bytes: None,
        };
        trace.step(
            chain,
            Step::SandboxSetup,
            Some(unit),
            setting_up,
            trace.now(),
        );
        // docs/architecture/scheduling.md says what the slot, the place and the admission each
        // cover, and why each goes back where it does here.
        let holder = Holder { trace, unit };
        if let Some(place) = place.as_deref_mut() {
            place.give_back();
        }
        let build_slot = build_slot.take(Resource::BuildSlot, chain, holder).await;
        admitted.give_back();
        let writing = counted.map(crate::reserve::InMemory::writing);
        // a program whose plan says it takes its tool's token itself holds one only while its tool
        // runs, so the slot's setup and its own work around the tool hold no core. any other holds
        // one for as long as it runs. either way it's taken after the slot, in the one order
        // everything that takes both keeps.
        let token = if tool.takes_tokens() {
            None
        } else {
            let asked = trace.now();
            let token = jobserver.take().await.map_err(|source| EngineError::Io {
                path: jobserver.path().to_owned(),
                source,
            })?;
            let granted = trace.now();
            chain.queued(Resource::Core, asked, granted);
            Some(holder.held(token, Resource::Core, granted.ns()))
        };
        let mut handed_span = None;
        let mut stopping = Stopping {
            trace,
            step: action.work().step(),
            unit,
            released: chain.released().to_vec(),
            start: trace.now(),
            recorded: false,
        };
        // the line a pair's program says to release its metadata unit, and the one it says its
        // tool ran in, are the engine's, not something it printed for the user. they leave the
        // log as soon as the run ends, before anything shows it, and the tool's run goes to the
        // trace.
        let said_line = release.as_ref().map(|release| release.line.clone());
        // whether the program said its tool finished, and so whether a failure is its own work's.
        let finished = AtomicBool::new(false);
        let engine_s = |mut ran: shikumi_sandbox::Ran| {
            let log = String::from_utf8_lossy(&ran.log);
            let kept = for_the_user(&log, said_line.as_deref(), tool, |run| {
                finished.store(run.finished, Ordering::Relaxed);
                trace.tool(unit, run.start_ns, run.end_ns);
                program_parts(trace, unit, &run, ran.times.setup_end_ns, ran.times.exit_ns);
            });
            ran.log = kept.into_bytes();
            ran
        };
        let ran = match release {
            None
            | Some(Release {
                line: _, to: None, ..
            }) => lent.slot().run(spec, None).await.map(engine_s),
            Some(Release {
                line,
                files,
                to: Some(to),
                handed: handing_over,
            }) => {
                let (seen, said) = oneshot::channel();
                let watch = Watch {
                    line: line.into_bytes(),
                    seen,
                };
                let from = Writing {
                    dir: written.clone(),
                    name: path.base_name(),
                };
                let partway = (action.work().step(), unit.clone());
                // the copy is the metadata unit's output, released part way through the program's
                // run. the run's end is joined with it, so the output's permissions are given
                // back only once it's done.
                let handing = async move {
                    // a program that ends without its line drops the watch. the release is kept
                    // to say why, once the run's end says it.
                    if let Ok(at) = said.await {
                        let handed = owned.hand(staging, from, &files).await;
                        let span = trace.record(
                            Step::OutputAdd,
                            Some(&partway.1),
                            &[partway.1.partway(partway.0, at)],
                            at,
                            monotonic_ns(),
                        );
                        let handed = match handed {
                            Ok((number, dir)) => {
                                handing_over.store(true, Ordering::Release);
                                Handoff::Released {
                                    number,
                                    dir,
                                    said: span,
                                }
                            }
                            Err(why) => Handoff::Failed(why),
                        };
                        let _ = to.try_send(handed);
                        (None, span)
                    } else {
                        (Some(to), None)
                    }
                };
                let (ran, (unsent, handed)) =
                    tokio::join!(lent.slot().run(spec, Some(watch)), handing);
                let ran = ran.map(engine_s);
                handed_span = handed;
                if let Some(to) = unsent {
                    let why = match &ran {
                        Ok(ran) if ran.exit.success() => crate::Unreleased {
                            what: "its program finished without saying its metadata was written"
                                .to_owned(),
                            errno: None,
                        },
                        Ok(ran) => crate::Unreleased {
                            what: format!(
                                "its program ended with {}:\n{}",
                                ran.exit,
                                String::from_utf8_lossy(&ran.log)
                            ),
                            errno: None,
                        },
                        Err(error) => crate::Unreleased {
                            what: error.to_string(),
                            errno: error.raw_os_error(),
                        },
                    };
                    let _ = to.try_send(Handoff::Failed(why));
                }
                ran
            }
        };
        drop(token);
        drop(writing);
        drop(build_slot);
        // the wait for the place goes on the unit's chain once the run's own steps are recorded,
        // since they started before it.
        let mut retaken = Chain::of(Vec::new());
        if let Some(place) = place {
            place
                .take_again(crate::queue::Stage::Finishing, &mut retaken)
                .await;
        }
        // giving the owner back what the program took off its output is the first of addressing
        // it.
        let addressing_start = trace.now();
        // the output is the owner's again before anything reads it, however the run ended.
        let output = written.clone();
        let reclaimed = blocking(move || shikumi_tree::reclaim(&output)).await;
        // a slot whose run couldn't set up, or ended any other way than its program's, has ended,
        // and goes. one whose program failed is lent again.
        let ran = match ran {
            Ok(ran) => {
                if let Some(limit) = ran.unwatched {
                    let _ = slots.unwatched.set(limit);
                }
                // a program that failed for want of room in the view failed for its bound.
                let full = ran.full.filter(|_| !ran.exit.success());
                match reclaimed {
                    Err(source) => Err(EngineError::Io {
                        path: written.clone(),
                        source,
                    }),
                    Ok(()) => {
                        lent.handed = Handed {
                            closure: Arc::clone(&closure),
                            staged: sources.staged,
                            named,
                            sorted: action.sorted_inputs().clone(),
                            runs: lent.handed.runs + 1,
                        };
                        slots.give_back(lent);
                        Ok((ran, full))
                    }
                }
            }
            Err(error) => Err(error.into()),
        };
        let addressing = async {
            match ran {
                Ok((ran, full)) => {
                    let t = ran.times;
                    printed = ran.log.clone();
                    as_found = ran.as_found.iter().map(|(_, why)| *why).collect();
                    // the slot's setup on this side, working out the binds and emptying its view,
                    // and then in its process, either side of the process taking the run.
                    let of = Some(unit);
                    trace.part(unit, SetupPart::SlotProcess, t.prepare_ns, t.live_ns);
                    trace.part(unit, SetupPart::Plan, t.live_ns, t.planned_ns);
                    trace.part(unit, SetupPart::Send, t.planned_ns, t.spawn_ns);
                    trace.part(unit, SetupPart::ProcessStart, t.spawn_ns, t.setup_start_ns);
                    // the sandbox's count is copied rather than shared, since the sandbox doesn't
                    // know the trace's contract.
                    let unmounted = shikumi_trace::Unmounted {
                        entries: t.unmounts.entries,
                        cpu_ns: t.unmounts.cpu_ns,
                    };
                    trace.unmounts(unit, t.setup_start_ns, t.setup_steps[0], unmounted);
                    let mut from = t.setup_steps[0];
                    for (part, &end) in SANDBOX_PARTS.into_iter().zip(&t.setup_steps[1..]) {
                        trace.part(unit, part, from, end);
                        from = end;
                    }
                    trace.part(unit, SetupPart::FirstProcess, from, t.setup_end_ns);
                    trace.step(chain, Step::SandboxSetup, of, t.prepare_ns, t.spawn_ns);
                    trace.step(chain, Step::ProcessStart, of, t.spawn_ns, t.setup_start_ns);
                    let setup = (t.setup_start_ns, t.setup_end_ns);
                    trace.step(chain, Step::SandboxSetup, of, setup.0, setup.1);
                    trace.step(chain, action.work().step(), of, t.setup_end_ns, t.exit_ns);
                    stopping.recorded = true;
                    if let Some(span) = handed_span {
                        chain.wait_for(span);
                    }
                    chain.join(&retaken);
                    if ran.exit.success() {
                        let read = (written.clone(), path, addressing_start);
                        self.address(unit, read, &closure, trace, chain)
                            .await
                            .map_err(Failed::from)
                    } else {
                        let mut detail = format!(
                            "its program ended with {} in the owned sandbox:\n{}",
                            ran.exit,
                            String::from_utf8_lossy(&ran.log)
                        );
                        if let Some(full) = full {
                            detail.push_str(&view_filled(&view(dir.as_str()), full));
                        }
                        // only the program's own failure after its tool finished is placing's to
                        // finish, never the engine's addressing of an output it made.
                        Err(Failed {
                            error: EngineError::Unit {
                                unit: unit.to_string(),
                                detail,
                            },
                            finished: finished.load(Ordering::Relaxed),
                        })
                    }
                }
                Err(error) => Err(Failed::from(error)),
            }
        };
        let staged = addressing.await?;
        Ok((stage(staging, number, staged), printed, as_found))
    }

    /// the environment a program runs with in the owned sandbox. the jobserver is what a program
    /// here is told that a daemon's builder isn't, which tokens its threads count against. it
    /// changes how fast a program runs, never what it writes.
    pub(crate) fn owned_env(
        &self,
        action: &Action,
        out: &str,
    ) -> std::collections::BTreeMap<String, String> {
        let mut env = action.environment(&self.dir, out, self.cores.get());
        env.insert("CARGO_MAKEFLAGS".to_owned(), Jobserver::makeflags());
        env
    }

    /// takes a released run directory as `running`'s output: the released files, alone in a
    /// directory at the unit's own output path, addressed and staged as if the unit had run.
    pub(crate) async fn adopt(
        &self,
        staging: &Staging,
        running: Running<'_>,
        number: u64,
        dir: PathBuf,
        trace: &Trace,
        chain: &mut Chain,
    ) -> Result<Staged, EngineError> {
        let Running {
            unit, action, drv, ..
        } = running;
        let path = drv
            .output(OUTPUT)
            .expect("an action's derivation has its one output")
            .clone();
        let written = dir.join(path.base_name());
        // naming the released files as the output and working out what its references can be
        // are the first of addressing it. a query the closure makes is a step inside it.
        let start = trace.now();
        let adopted = async {
            let (released, naming) = (dir.join(RELEASED), written.clone());
            blocking(move || std::fs::rename(released, naming))
                .await
                .map_err(|source| EngineError::Io {
                    path: written.clone(),
                    source,
                })?;
            let closure = self
                .closures
                .of(
                    self.store.as_ref(),
                    action.inputs(),
                    trace,
                    unit,
                    &mut chain.clone(),
                )
                .await?;
            let read = (written.clone(), path, start);
            self.address(unit, read, &closure, trace, chain).await
        };
        match adopted.await {
            Ok(staged) => Ok(stage(staging, number, staged)),
            Err(error) => Err(error),
        }
    }

    /// writes a node into a run directory of its own and stages it, as a run's output is, for
    /// the units that read it to bind while the build runs. it names what it refers to, so
    /// nothing asks the store about its closure.
    pub(crate) async fn write_node(
        &self,
        owned: &Owned,
        staging: &Staging,
        written: &crate::schedule::Written,
    ) -> Result<Staged, EngineError> {
        let number = owned.next.fetch_add(1, Ordering::Relaxed);
        let run_dir = staging.begin(number, staging.placement().await);
        let file = run_dir.join("node");
        let (node, at) = (Arc::clone(&written.node), file.clone());
        let wrote = blocking(move || {
            std::fs::create_dir_all(&run_dir)?;
            std::fs::write(&at, &node.text)
        })
        .await;
        if let Err(source) = wrote {
            return Err(EngineError::Io { path: file, source });
        }
        let address = written.address.clone();
        self.closures
            .insert(address.path().clone(), address.references());
        let staged = Staged {
            nar_hash: written.nar.hash,
            nar_size: written.nar.bytes.len() as u64,
            address,
            written: file,
        };
        Ok(stage(staging, number, staged))
    }

    /// addresses the output a program wrote at `written`, the derivation's output `path`, on the
    /// blocking pool, where its NAR is read through a buffer and hashed and scanned as it goes.
    /// the step started at `start`, with whatever made `written` ready.
    async fn address(
        &self,
        unit: &UnitName,
        (written, path, start): (PathBuf, StorePath, Moment),
        closure: &Arc<Closure>,
        trace: &Trace,
        chain: &mut Chain,
    ) -> Result<Staged, EngineError> {
        let addressed = {
            // the closure is shared, not copied, since a unit's reaches thousands of paths.
            let (dir, named, closure) = (self.dir.clone(), unit.clone(), Arc::clone(closure));
            blocking(move || {
                let read =
                    read_output(&written, &path, &closure).map_err(|error| EngineError::Unit {
                        unit: named.to_string(),
                        detail: if error.kind() == std::io::ErrorKind::NotFound {
                            format!("its program wrote no output at {}", dir.display(&path))
                        } else {
                            format!("reading its output: {error}")
                        },
                    })?;
                address(&dir, &named, read, path, written)
            })
            .await
        };
        trace.step(chain, Step::OutputAdd, Some(unit), start, trace.now());
        let staged = addressed?;
        self.closures
            .insert(staged.address.path().clone(), staged.address.references());
        Ok(staged)
    }
}

/// what reading an output's NAR found: its hash, its size, and the paths of the closure, or the
/// output's own path, its bytes name.
struct Read {
    hash: Sha256,
    size: u64,
    found: BTreeSet<StorePath>,
}

/// hashes and scans a NAR as it streams by, in chunks of [`shikumi_parallel::POOL_FROM`], the size
/// that repays waking the pool. each full chunk is hashed and scanned side by side, and only the
/// last, shorter one has its two passes run one after the other. the reading gathers the chunks
/// itself because the NAR's writer hands it pieces of whatever size its copy loop reads, and a
/// `BufWriter` in between would flush short of its capacity whenever the next piece doesn't fit
/// (Rust 1.99.0 and 1.100.0, library/alloc/src/io/buffered/bufwriter.rs, `BufWriter::write_cold`
/// and `write_all_cold`), sending those short chunks down the serial path.
///
/// from the first full chunk on, the passes run on a thread of
/// their own while this one reads the next chunk. an output shorter than a chunk, as most are,
/// starts no thread.
struct Reading<'scope, 'env, H, S> {
    scope: shikumi_parallel::thread::Scope<'scope, 'env>,
    /// what the passes' thread is started from.
    thread: fn() -> shikumi_parallel::thread::Spec,
    chunk: Vec<u8>,
    passes: Passes<'scope, H, S>,
}

/// where a reading's chunks are hashed and scanned.
enum Passes<'scope, H, S> {
    /// on the reading's own thread, while no chunk has filled.
    Here(H, S),
    Ahead(Ahead<'scope, H, S>),
}

/// a reading's passes on their own thread, and the chunks going round between the two. one is
/// being filled, one waiting and one being passed, so the reading holds [`CHUNKS`] of them
/// whatever the output's size.
struct Ahead<'scope, H, S> {
    filled: std::sync::mpsc::SyncSender<Vec<u8>>,
    passed: std::sync::mpsc::Receiver<Vec<u8>>,
    /// how many chunks the reading has made.
    made: usize,
    passing: std::thread::ScopedJoinHandle<'scope, std::io::Result<(H, S)>>,
}

/// where a reading sends its two sides to the thread that passes its chunks.
type Sides<H, S> = std::sync::mpsc::SyncSender<(H, S)>;

impl<'scope, H, S> Ahead<'scope, H, S>
where
    H: std::io::Write + Send + 'scope,
    S: std::io::Write + Send + 'scope,
{
    /// starts the passes' thread, which takes the two sides from the sender this returns before
    /// its first chunk. a thread that can't start leaves them with the reading.
    fn start<'env>(
        scope: shikumi_parallel::thread::Scope<'scope, 'env>,
        thread: shikumi_parallel::thread::Spec,
    ) -> std::io::Result<(Self, Sides<H, S>)> {
        let (sides, taken) = std::sync::mpsc::sync_channel::<(H, S)>(1);
        let (filled, to_pass) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        let (give_back, passed) = std::sync::mpsc::channel();
        let passing = thread.scoped(scope, move || {
            let (mut hashing, mut scanner) = taken.recv().map_err(|_| stopped())?;
            for mut chunk in to_pass {
                pass(&mut hashing, &mut scanner, &chunk)?;
                chunk.clear();
                // a reading that has ended needs no chunk back.
                let _ = give_back.send(chunk);
            }
            Ok((hashing, scanner))
        })?;
        // the chunk handed over first and the one the reading takes in its place.
        let ahead = Self {
            filled,
            passed,
            made: 2,
            passing,
        };
        Ok((ahead, sides))
    }

    /// an empty chunk to fill. it's a new one while fewer than [`CHUNKS`] are made, or else the
    /// next the thread gives back, waiting for it.
    fn empty(&mut self) -> std::io::Result<Vec<u8>> {
        if self.made < CHUNKS {
            self.made += 1;
            Ok(Vec::with_capacity(shikumi_parallel::POOL_FROM))
        } else {
            self.passed.recv().map_err(|_| stopped())
        }
    }
}

/// how many chunks a reading whose passes run ahead holds.
const CHUNKS: usize = 3;

fn pass<H: std::io::Write + Send, S: std::io::Write + Send>(
    hashing: &mut H,
    scanner: &mut S,
    bytes: &[u8],
) -> std::io::Result<()> {
    if bytes.len() >= shikumi_parallel::POOL_FROM {
        let (hashed, scanned) =
            shikumi_parallel::rayon::join(|| hashing.write_all(bytes), || scanner.write_all(bytes));
        hashed.and(scanned)
    } else {
        hashing.write_all(bytes)?;
        scanner.write_all(bytes)
    }
}

/// what a reading's own thread is told when the thread passing its chunks has stopped. why it
/// stopped is that thread's to say, which [`Reading::finish`] gives back.
fn stopped() -> std::io::Error {
    std::io::Error::other("the output's passes stopped before its end")
}

impl<'scope, 'env, H, S> Reading<'scope, 'env, H, S>
where
    H: std::io::Write + Send + 'scope,
    S: std::io::Write + Send + 'scope,
{
    fn new(
        scope: shikumi_parallel::thread::Scope<'scope, 'env>,
        thread: fn() -> shikumi_parallel::thread::Spec,
        hashing: H,
        scanner: S,
    ) -> Self {
        Self {
            scope,
            thread,
            chunk: Vec::with_capacity(shikumi_parallel::POOL_FROM),
            passes: Passes::Here(hashing, scanner),
        }
    }

    /// hands the full chunk to the passes' thread, started at the first one, and takes an empty
    /// one to fill.
    fn hand_over(&mut self) -> std::io::Result<()> {
        match &mut self.passes {
            Passes::Ahead(ahead) => {
                let empty = ahead.empty()?;
                let full = std::mem::replace(&mut self.chunk, empty);
                ahead.filled.send(full).map_err(|_| stopped())
            }
            Passes::Here(..) => {
                let (ahead, sides) = Ahead::start(self.scope, (self.thread)())?;
                let full = std::mem::replace(
                    &mut self.chunk,
                    Vec::with_capacity(shikumi_parallel::POOL_FROM),
                );
                ahead.filled.send(full).map_err(|_| stopped())?;
                if let Passes::Here(hashing, scanner) =
                    std::mem::replace(&mut self.passes, Passes::Ahead(ahead))
                {
                    // a thread that stopped without them says why when it's joined.
                    let _ = sides.send((hashing, scanner));
                }
                Ok(())
            }
        }
    }

    /// passes the last chunk and gives back the two sides, or why a pass failed.
    fn finish(self) -> std::io::Result<(H, S)> {
        match self.passes {
            Passes::Here(mut hashing, mut scanner) => {
                pass(&mut hashing, &mut scanner, &self.chunk)?;
                Ok((hashing, scanner))
            }
            Passes::Ahead(ahead) => {
                // a thread that has stopped takes no chunk, and says why below.
                let _ = ahead.filled.send(self.chunk);
                drop(ahead.filled);
                match ahead.passing.join() {
                    Ok(passed) => passed,
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
        }
    }
}

impl<'scope, H, S> std::io::Write for Reading<'scope, '_, H, S>
where
    H: std::io::Write + Send + 'scope,
    S: std::io::Write + Send + 'scope,
{
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let taken = (shikumi_parallel::POOL_FROM - self.chunk.len()).min(bytes.len());
        self.chunk.extend_from_slice(&bytes[..taken]);
        if self.chunk.len() == shikumi_parallel::POOL_FROM {
            self.hand_over()?;
        }
        Ok(taken)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// streams the NAR of the output at `written` through a reading into `hashing` and `scanner`.
/// a pass that fails stops the reading, and its error is the one that comes back.
fn read_through<H: std::io::Write + Send, S: std::io::Write + Send>(
    written: &std::path::Path,
    thread: fn() -> shikumi_parallel::thread::Spec,
    hashing: H,
    scanner: S,
) -> std::io::Result<(H, S)> {
    shikumi_parallel::thread::beside(|scope| {
        let mut reading = Reading::new(scope, thread, hashing, scanner);
        let dumped = shikumi_derivation::dump_into(written, &mut reading);
        let sides = reading.finish()?;
        dumped.map(|()| sides)
    })
}

/// reads the output at `written` as a NAR, a buffer at a time, without keeping it.
fn read_output(
    written: &std::path::Path,
    own: &StorePath,
    closure: &Closure,
) -> std::io::Result<Read> {
    let (hashing, scanner) = read_through(
        written,
        || shikumi_parallel::thread::named("output"),
        Hashing::new(std::io::sink()),
        ReferenceScanner::new(closure.iter().chain([own])),
    )?;
    let (hash, size, _) = hashing.finish();
    Ok(Read {
        hash,
        size,
        found: scanner.finish(),
    })
}

/// the output's content address: its name, the hash of its bytes and the paths of the closure its
/// bytes name. an output that names its own path can't be addressed by content.
fn address(
    dir: &StoreDir,
    unit: &UnitName,
    read: Read,
    own: StorePath,
    written: PathBuf,
) -> Result<Staged, EngineError> {
    let Read { hash, size, found } = read;
    let references = References::of(&own, found);
    if references.has_self_reference() {
        return Err(EngineError::Unit {
            unit: unit.to_string(),
            detail: format!(
                "its output refers to its own path {}, and a content-addressed output can't, so a unit whose output does has to be a leaf",
                dir.display(&own)
            ),
        });
    }
    let address = dir
        .source_address(&own.store_name(), hash, references)
        .map_err(|error| EngineError::self_reference(unit.as_str(), error))?;
    Ok(Staged {
        address,
        nar_hash: hash,
        nar_size: size,
        written,
    })
}

/// stages a run's addressed output. an output another run already staged has the same bytes, so
/// the one kept is the one handed over.
fn stage(staging: &Staging, number: u64, mut staged: Staged) -> Staged {
    let path = staged.address.path().clone();
    if let Stage::Same { kept } = staging.stage(number, path, staged.written.clone()) {
        staged.written = kept;
    }
    staged
}

/// whether `error` says, in its own words, that a filesystem was full.
fn names_no_space(error: &EngineError) -> bool {
    match error {
        EngineError::Io { source, .. } => source.raw_os_error() == Some(libc::ENOSPC),
        EngineError::Unit { detail, .. } => detail.contains(NO_SPACE),
        EngineError::Unreleased { why, .. } => {
            why.errno == Some(libc::ENOSPC) || why.what.contains(NO_SPACE)
        }
        EngineError::Warned { error, .. } => names_no_space(error),
        other => other.to_string().contains(NO_SPACE),
    }
}

#[cfg(test)]
mod tests {
    // a program's own steps go on its line as parts that tile its run: from its exec to its first
    // step, each from the one before, the first after its tool from the tool's exit, and its exit
    // from its last step, so nothing of the program's own time is left out or counted twice. a
    // fused pair's release, inside the tool's run, goes on beside them as a part of its own.
    #[test]
    fn a_program_s_steps_tile_its_run_around_its_tool() {
        use shikumi_trace::{Line, SetupPart};
        let trace = Trace::starting_at(0);
        let unit = shikumi_trace::UnitName::new("a").unwrap();
        trace.unit(&unit, shikumi_trace::Outcome::Reused);
        let run = crate::ToolRun {
            start_ns: 40,
            end_ns: 90,
            steps: vec![
                (SetupPart::ProgramStart, 15),
                (SetupPart::Reach, 30),
                (SetupPart::Token, 40),
                (SetupPart::MoveOutputs, 95),
                (SetupPart::NamedLink, 99),
            ],
            release: Some((50, 60)),
            finished: true,
        };
        super::program_parts(&trace, &unit, &run, 10, 120);
        let mut written = Vec::new();
        trace.finish().unwrap().write(&mut written).unwrap();
        let text = String::from_utf8(written).unwrap();
        let parts = shikumi_trace::read(&text)
            .unwrap()
            .into_iter()
            .find_map(|line| match line {
                Line::Unit(unit) => Some(unit.parts),
                _ => None,
            })
            .unwrap();
        let tiles: Vec<(SetupPart, u64, u64)> = parts
            .iter()
            .map(|part| (part.part(), part.start_ns(), part.end_ns()))
            .collect();
        assert_eq!(
            tiles,
            [
                (SetupPart::ProgramStart, 10, 15),
                (SetupPart::Reach, 15, 30),
                (SetupPart::Token, 30, 40),
                (SetupPart::MoveOutputs, 90, 95),
                (SetupPart::NamedLink, 95, 99),
                (SetupPart::ProgramExit, 99, 120),
                (SetupPart::Release, 50, 60),
            ]
        );
    }

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    #[test]
    fn a_ready_unit_goes_to_the_slot_whose_last_closure_differs_least() {
        let set =
            |names: &[&str]| Arc::new(names.iter().map(|name| path(name)).collect::<Closure>());
        let (near, far, empty) = (set(&["a", "b", "c"]), set(&["x", "y"]), set(&[]));
        let wanted = set(&["a", "b", "d"]);
        assert_eq!(differing(&near, &wanted, usize::MAX), 2);
        assert_eq!(differing(&far, &wanted, usize::MAX), 5);
        let ranked = nearest_first(vec![far.clone(), empty.clone(), near.clone()], &wanted);
        assert!(
            Arc::ptr_eq(&ranked[0], &near),
            "the nearest slot wasn't first"
        );
        assert!(Arc::ptr_eq(&ranked[1], &empty));
        // a comparison stops once it's past the best so far, and still ranks after it.
        assert!(differing(&far, &wanted, 0) > 0);
    }

    // a run is handed what changed since its slot's last: the paths that came and went, and a
    // path bound from another place than before, which goes and comes again. a run with the last
    // one's closure and sources is handed nothing, and every run counts the ones before it.
    #[test]
    fn a_run_is_handed_what_changed_since_its_slot_s_last() {
        let dir = StoreDir::default();
        let names = |names: &[OsString]| -> Vec<String> {
            names
                .iter()
                .map(|name| {
                    let base = name.to_str().expect("a store path's base name is UTF-8");
                    StorePath::from_base_name(base).unwrap().name().to_owned()
                })
                .collect()
        };
        let closure = |paths: &[&str]| Arc::new(paths.iter().map(|name| path(name)).collect());
        let on_disk = |staged: &[(&str, &str)]| OnDisk {
            staged: staged
                .iter()
                .map(|(name, at)| (path(name), PathBuf::from(at)))
                .collect(),
            dir: dir.clone(),
        };
        let added = |entries: &Entries| -> Vec<String> {
            let named: Vec<OsString> = entries.added.iter().map(|e| e.name.clone()).collect();
            names(&named)
        };
        let mut handed = Handed::default();
        let first = closure(&["a", "b", "c"]);
        let none = BTreeMap::new();
        let all = handed.entries(
            &first,
            &BTreeSet::new(),
            &on_disk(&[("b", "/run/0/b")]),
            &none,
        );
        assert_eq!((all.after, all.removed.len()), (0, 0));
        assert_eq!(added(&all), ["a", "b", "c"]);
        assert_eq!(all.added[1].source, PathBuf::from("/run/0/b"));
        handed = Handed {
            closure: Arc::clone(&first),
            staged: on_disk(&[("b", "/run/0/b")]).staged,
            named: BTreeMap::new(),
            sorted: BTreeSet::new(),
            runs: 1,
        };
        let same = handed.entries(
            &first,
            &BTreeSet::new(),
            &on_disk(&[("b", "/run/0/b")]),
            &none,
        );
        assert!(same.removed.is_empty() && same.added.is_empty() && same.after == 1);
        // `b` is in the store now, `a` went and `d` came.
        let next = closure(&["b", "c", "d"]);
        // a path the last run had as an entry that's shown as a sorted copy now goes, and one that
        // came as a copy is no entry.
        let copied = |names: &[&str]| -> BTreeSet<StorePath> {
            names.iter().map(|name| path(name)).collect()
        };
        let sorted = handed.entries(&next, &copied(&["b", "d"]), &on_disk(&[]), &none);
        assert_eq!(names(&sorted.removed), ["a", "b"]);
        assert!(sorted.added.is_empty());
        let changed = handed.entries(&next, &copied(&[]), &on_disk(&[]), &none);
        assert_eq!(names(&changed.removed), ["a", "b"]);
        assert_eq!(added(&changed), ["d", "b"]);
        assert_eq!(
            changed.added[1].source,
            PathBuf::from(dir.display(&path("b")))
        );
    }

    // a named input's entry stays while its input does, and an edit that rebuilt the input is one
    // entry gone and come again under the same name, whatever else the closure holds. one no
    // longer named goes.
    #[test]
    fn a_named_entry_follows_its_input_by_its_name() {
        let dir = StoreDir::default();
        let closure: Arc<Closure> = Arc::new([path("a")].into_iter().collect());
        let on_disk = OnDisk {
            staged: HashMap::new(),
            dir: dir.clone(),
        };
        let named = |entries: &[(&str, &str)]| -> BTreeMap<OsString, PathBuf> {
            entries
                .iter()
                .map(|(name, at)| (OsString::from(*name), PathBuf::from(at)))
                .collect()
        };
        let before = named(&[(".shikumi-lib", "/nix/store/x-lib"), (".shikumi-old", "/o")]);
        let handed = Handed {
            closure: Arc::clone(&closure),
            staged: HashMap::new(),
            named: before.clone(),
            sorted: BTreeSet::new(),
            runs: 3,
        };
        let same = handed.entries(&closure, &BTreeSet::new(), &on_disk, &before);
        assert!(same.removed.is_empty() && same.added.is_empty());
        let rebuilt = named(&[(".shikumi-lib", "/nix/store/y-lib")]);
        let changed = handed.entries(&closure, &BTreeSet::new(), &on_disk, &rebuilt);
        let mut removed: Vec<&OsString> = changed.removed.iter().collect();
        removed.sort();
        assert_eq!(removed, [".shikumi-lib", ".shikumi-old"]);
        assert_eq!(changed.added.len(), 1);
        assert_eq!(changed.added[0].name, ".shikumi-lib");
        assert_eq!(changed.added[0].source, PathBuf::from("/nix/store/y-lib"));
    }

    /// a build's lease on a cache with nothing in it, with the directory its database is in.
    fn leasing() -> (tempfile::TempDir, Arc<shikumi_cache::Leasing>) {
        let directory = tempfile::tempdir().unwrap();
        let database =
            shikumi_state::Database::open(&directory.path().join("state.sqlite")).unwrap();
        let cache = shikumi_cache::CacheDir::new(directory.path().join("cache"));
        let leasing = shikumi_cache::Leasing::new(shikumi_cache::Cache::new(cache, database));
        (directory, Arc::new(leasing))
    }

    // a build's runs and outputs never grow the staging's maps under its lock, however many there
    // are. every unit's task waits on that lock, and a table grown there allocates, which can fault
    // in a huge page with the lock held, as `in_room` says.
    #[test]
    fn staging_many_runs_grows_no_map_under_the_lock() {
        let (_database, leasing) = leasing();
        let mut staging = Staging::new(None, HashMap::new(), leasing, 3);
        staging.dirs = Some(crate::WorkPlace::on_disk(BuildDir {
            dir: PathBuf::from("/run"),
            root: PathBuf::from("/"),
        }));
        for number in 0..3000 {
            staging.begin(number, Placement::Work);
            let output = path(&format!("o{number}"));
            assert_eq!(
                staging.stage(number, output, PathBuf::from(format!("/run/{number}/o"))),
                Stage::New
            );
        }
        let state = staging.lock();
        assert_eq!((state.runs.len(), state.held.len()), (3000, 3000));
    }

    // an output a publish put in the store is handed over as any other. its home stays the cache,
    // whose row the hand-over makes from where it hands the run, and the store's copy is an
    // export. a run that staged nothing new isn't handed.
    #[test]
    fn a_published_output_is_handed_over_as_the_cache_s() {
        let (_database, leasing) = leasing();
        let mut staging = Staging::new(None, HashMap::new(), leasing, 3);
        staging.dirs = Some(crate::WorkPlace::on_disk(BuildDir {
            dir: PathBuf::from("/run"),
            root: PathBuf::from("/"),
        }));
        let (a, b) = (path("a"), path("b"));
        staging.begin(0, Placement::Work);
        staging.begin(1, Placement::Work);
        staging.begin(2, Placement::Work);
        staging.stage(0, a.clone(), PathBuf::from("/run/0/a"));
        staging.stage(1, b.clone(), PathBuf::from("/run/1/b"));
        staging.stage(2, a.clone(), PathBuf::from("/run/2/a"));
        staging.export([a.clone()]);
        let to = crate::WorkPlace::on_disk(PathBuf::from("/handed"));
        let mut handed = staging.handable(&[a.clone(), b.clone()], &to);
        handed.sort();
        assert_eq!(
            handed,
            vec![
                (a, PathBuf::from("/handed/0/a")),
                (b, PathBuf::from("/handed/1/b")),
            ],
            "a published output was left without its cache row"
        );
    }

    // a staged output is read from its run directory by every reader, whether the store has it yet
    // or not, since no run directory that staged one goes while the build runs. one staged twice is
    // read from the first.
    #[test]
    fn a_staged_output_is_read_from_its_run_directory_until_the_build_returns() {
        let (_database, leasing) = leasing();
        let mut staging = Staging::new(None, HashMap::new(), leasing, 3);
        staging.dirs = Some(crate::WorkPlace::on_disk(BuildDir {
            dir: PathBuf::from("/run"),
            root: PathBuf::from("/"),
        }));
        let a = path("a");
        assert_eq!(staging.begin(0, Placement::Work), PathBuf::from("/run/0"));
        staging.begin(1, Placement::Work);
        assert_eq!(
            staging.stage(0, a.clone(), PathBuf::from("/run/0/a")),
            Stage::New
        );
        assert_eq!(
            staging.stage(1, a.clone(), PathBuf::from("/run/1/a")),
            Stage::Same {
                kept: PathBuf::from("/run/0/a")
            }
        );
        let dir = StoreDir::default();
        staging.export([a.clone()]);
        assert_eq!(
            staging.located([&a], &dir).of(&a),
            PathBuf::from("/run/0/a")
        );
    }

    // a build that returns moves its directory, every run directory in it, into the work
    // directory's set-aside in one rename, and a remover takes it from there.
    #[test]
    fn a_returning_build_sets_its_run_directories_aside_whole() {
        let work = tempfile::tempdir().unwrap();
        let build = work.path().join("engines/e/staging/0");
        let (_database, leasing) = leasing();
        let mut staging = Staging::new(None, HashMap::new(), leasing, 3);
        staging.dirs = Some(crate::WorkPlace::on_disk(BuildDir {
            dir: build.clone(),
            root: work.path().to_owned(),
        }));
        let run = staging.begin(3, Placement::Work);
        std::fs::create_dir_all(run.join("out")).unwrap();
        std::fs::write(run.join("out/file"), "x").unwrap();
        staging.set_aside().unwrap();
        assert!(!build.exists(), "the build's directory stayed where it was");
        assert!(crate::aside::has_set_aside(work.path()));
        assert_eq!(crate::aside::remove_set_aside(work.path()).unwrap(), 1);
        assert!(!crate::aside::has_set_aside(work.path()));
    }

    // a placement reads the machine's memory through a file, which can wait on a busy machine. it
    // reads off the runtime's workers, so its worker runs other tasks meanwhile. the planted
    // meminfo is a FIFO that gives its text only once another task on the runtime has run.
    #[test]
    fn a_placement_reads_the_machine_off_the_runtime_s_workers() {
        use std::sync::atomic::AtomicBool;
        let directory = tempfile::tempdir().unwrap();
        let meminfo = directory.path().join("meminfo");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &meminfo,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        let (_database, leasing) = leasing();
        let mut staging = Staging::new(None, HashMap::new(), leasing, 3);
        staging.dirs = Some(crate::WorkPlace::on_disk(BuildDir {
            dir: directory.path().join("build"),
            root: directory.path().to_owned(),
        }));
        staging.reserve = Some(crate::reserve::Reserve::new(
            shikumi_state::memory::Machine::at(&meminfo),
            1 << 20,
        ));
        let staging = Arc::new(staging);
        // the writer gives the reading its text once the other task says it ran, or after five
        // seconds without that, so a held runtime ends the test as a failure, not a hang.
        let (ran, told) = std::sync::mpsc::channel::<()>();
        let written = Arc::new(AtomicBool::new(false));
        let writer = std::thread::spawn({
            let (meminfo, written) = (meminfo.clone(), Arc::clone(&written));
            move || {
                let _ = told.recv_timeout(std::time::Duration::from_secs(5));
                written.store(true, Ordering::SeqCst);
                std::fs::write(
                    &meminfo,
                    "MemTotal: 67108864 kB\nMemAvailable: 33554432 kB\n",
                )
                .unwrap();
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (placement, ran_while_reading) = runtime.block_on(async {
            let placing = tokio::spawn({
                let staging = Arc::clone(&staging);
                async move { staging.placement().await }
            });
            let other = tokio::spawn({
                let written = Arc::clone(&written);
                async move {
                    let reading = !written.load(Ordering::SeqCst);
                    let _ = ran.send(());
                    reading
                }
            });
            (placing.await.unwrap(), other.await.unwrap())
        });
        writer.join().unwrap();
        assert!(matches!(placement, Placement::Work));
        assert!(
            ran_while_reading,
            "the placement read the machine on a runtime worker, so no other task ran until the \
             reading ended"
        );
    }

    // a program that fills its view is told which of the view's bounds it reached, and that its
    // output isn't counted.
    #[test]
    fn a_view_s_failure_names_its_bound() {
        let view = view("/nix/store");
        for (full, bound) in [
            (Full::Bytes, "64 MiB".to_owned()),
            (Full::Inodes, format!("{} files", view.inodes())),
        ] {
            let told = view_filled(&view, full);
            assert!(
                told.contains(&bound) && told.contains("isn't counted"),
                "{told}"
            );
        }
    }

    /// what [`survivor_probe`] does, when the test below runs this test binary as a slot's program:
    /// where it is, so it can exec itself again.
    const PROBE: &str = "SHIKUMI_ENGINE_SURVIVOR";

    // a lent slot's claim on the engine's directory goes when the slot does, and a program still
    // running could write what it was bound. so the claim goes only once nothing of the slot's runs
    // is left. the program here clears the death signal it was started with and writes its view
    // until it's killed, so nothing ends it but its slot's end.
    #[test]
    fn a_lent_slot_s_claim_goes_only_once_its_programs_have() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let marker = format!("shikumi-engine-survivor-{}", std::process::id());
        let output = directory.path().join("output");
        std::fs::create_dir(&output).unwrap();
        let exe = std::env::current_exe().unwrap();
        let exe_dir = exe.parent().unwrap().to_owned();
        let bind = |source: &std::path::Path, target: &str, writable| Bind {
            source: source.to_owned(),
            target: PathBuf::from(target),
            writable,
        };
        let spec = Spec {
            program: exe.clone(),
            arg0: OsString::from("survivor"),
            args: shikumi_testing::only_ignored("owned::tests::survivor_probe")
                .iter()
                .map(OsString::from)
                .collect(),
            env: vec![
                (OsString::from(PROBE), exe.clone().into_os_string()),
                (
                    OsString::from(shikumi_testing::MARKER),
                    OsString::from(&marker),
                ),
            ],
            binds: vec![
                bind(std::path::Path::new("/nix/store"), "/nix/store", false),
                Bind {
                    source: exe_dir.clone(),
                    target: exe_dir,
                    writable: false,
                },
                bind(std::path::Path::new("/dev/null"), "/dev/null", true),
            ],
            entries: None,
            output: Some(Entry {
                name: OsString::from("out"),
                source: output.clone(),
            }),
            sorted: Vec::new(),
            files: Vec::new(),
            dirs: vec![PathBuf::from("/build")],
            cwd: PathBuf::from("/build"),
            hostname: "localhost".to_owned(),
            uid: 1000,
            gid: 100,
            file_bytes: None,
        };
        let engines = directory
            .path()
            .join("work")
            .join(crate::workdir::layout::ENGINES);
        let work = WorkDir::claim_in(&directory.path().join("work")).unwrap();
        let view = View {
            target: PathBuf::from("/view"),
            size: std::num::NonZeroU64::new(64 << 20).unwrap(),
        };
        let lent = Lent {
            slot: Some(Sandbox::new(root).slot(view)),
            claim: work.claim(),
            handed: Handed::default(),
        };
        drop(work);
        let claimed = || std::fs::read_dir(&engines).unwrap().count() > 0;
        shikumi_testing::runtime().block_on(async {
            let ready = || output.join("ready").exists();
            {
                let run = async move {
                    let mut lent = lent;
                    lent.slot().run(spec, None).await
                };
                tokio::pin!(run);
                let started = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    shikumi_testing::while_running(run, ready),
                )
                .await;
                assert!(started.is_ok(), "the probe never started writing its view");
            }
        });
        // the run and its slot are dropped. the slot ends on the blocking pool, which the
        // runtime's end waited for, and the claim goes after it.
        let ended = shikumi_testing::within(std::time::Duration::from_secs(10), || {
            !claimed() && shikumi_testing::running(&marker).is_empty()
        });
        let left = shikumi_testing::running(&marker);
        for pid in &left {
            // SAFETY: kill only sends a signal. the pid is a process this test's slot started.
            unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
        }
        assert!(
            ended,
            "the slot's claim or its programs outlived it: claimed {}, processes {left:?}",
            claimed()
        );
    }

    /// a program that outlives its slot if it can. it execs itself so the thread it runs on, which
    /// has no death signal, is its process's own, then writes its view until it's killed.
    #[test]
    #[ignore = "run by a_lent_slot_s_claim_goes_only_once_its_programs_have inside a slot"]
    fn survivor_probe() {
        // run on its own, as `--run-ignored` would, it has nothing to do, and passing then
        // would vouch for nothing.
        let exe = std::env::var_os(PROBE).expect(
            "a_lent_slot_s_claim_goes_only_once_its_programs_have runs this; it's no test alone",
        );
        shikumi_testing::exec_again(&exe);
        std::fs::write("/view/out/ready", "").unwrap();
        let mut written = 0u64;
        loop {
            let _ = std::fs::create_dir_all(format!("/view/alive-{}/below", written % 64));
            written += 1;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    // a build's end lets go of all its slots at once, from a worker. they end in the
    // job one blocking thread runs, with every view they free, so however many slots the build
    // had, the end starts no blocking thread while the pool has one idle. the slots here are more
    // than the pool's threads, and each has a running process and a view, as a slot that ran does.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_build_s_slots_end_without_starting_a_blocking_thread() {
        const SLOTS: usize = 6;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let busybox = shikumi_testing::busybox_package();
        let spec = Spec {
            program: shikumi_testing::busybox(),
            arg0: OsString::from("busybox"),
            args: vec![OsString::from("true")],
            env: Vec::new(),
            binds: vec![Bind {
                source: busybox.clone(),
                target: busybox,
                writable: false,
            }],
            entries: None,
            output: None,
            sorted: Vec::new(),
            files: Vec::new(),
            dirs: vec![PathBuf::from("/build")],
            cwd: PathBuf::from("/build"),
            hostname: "localhost".to_owned(),
            uid: 1000,
            gid: 100,
            file_bytes: None,
        };
        let engines = directory
            .path()
            .join("work")
            .join(crate::workdir::layout::ENGINES);
        let work = WorkDir::claim_in(&directory.path().join("work")).unwrap();
        let sandbox = Sandbox::new(root);
        let started = Arc::new(Mutex::new(Vec::<String>::new()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_keep_alive(std::time::Duration::MAX)
            .on_thread_start({
                let started = Arc::clone(&started);
                move || {
                    let tid = std::fs::read_link("/proc/thread-self").unwrap();
                    let tid = tid.file_name().unwrap().to_string_lossy().into_owned();
                    started.lock().unwrap().push(tid);
                }
            })
            .build()
            .unwrap();
        let slots = Slots::default();
        // one run at a time, so the pool keeps the few threads one run's jobs take.
        runtime.block_on(async {
            for _ in 0..SLOTS {
                let mut lent = Lent {
                    slot: Some(sandbox.slot(view("/view"))),
                    claim: work.claim(),
                    handed: Handed::default(),
                };
                let ran = tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    lent.slot().run(spec.clone(), None),
                )
                .await
                .expect("a run ended within a minute")
                .expect("the slot ran");
                assert!(ran.exit.success(), "busybox's true failed in its slot");
                slots.give_back(lent);
            }
        });
        drop(work);
        // a thread still between its last job and its wait would make the end start one for a
        // reason the test isn't about.
        let idle = shikumi_testing::within(std::time::Duration::from_secs(60), || {
            started.lock().unwrap().iter().all(|tid| {
                shikumi_testing::scheduler_state(format!("/proc/self/task/{tid}")) == 'S'
            })
        });
        assert!(
            idle,
            "the blocking pool's threads didn't all go back to waiting"
        );
        let threads = started.lock().unwrap().len();
        assert!(
            (1..SLOTS).contains(&threads),
            "the runs left {threads} blocking threads, not fewer than the {SLOTS} slots"
        );
        runtime.block_on(async move { drop(slots) });
        let claimed = || std::fs::read_dir(&engines).unwrap().count() > 0;
        let ended = shikumi_testing::within(std::time::Duration::from_secs(60), || !claimed());
        assert!(ended, "the build's slots never ended");
        assert_eq!(
            started.lock().unwrap().len(),
            threads,
            "ending the build's slots started blocking threads"
        );
        drop(runtime);
    }

    /// one side of a reading. each piece large enough for the pool waits for the other side to
    /// reach its own, so run one after the other, the first waits in vain. a smaller piece runs
    /// alone, and its bytes are counted.
    struct Meeting {
        here: std::sync::mpsc::SyncSender<()>,
        there: std::sync::mpsc::Receiver<()>,
        met: usize,
        alone: usize,
    }

    impl Meeting {
        fn pair() -> (Self, Self) {
            let (to_scanner, from_hashing) = std::sync::mpsc::sync_channel(1);
            let (to_hashing, from_scanner) = std::sync::mpsc::sync_channel(1);
            let side = |here, there| Self {
                here,
                there,
                met: 0,
                alone: 0,
            };
            (
                side(to_scanner, from_scanner),
                side(to_hashing, from_hashing),
            )
        }
    }

    impl std::io::Write for Meeting {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() < shikumi_parallel::POOL_FROM {
                self.alone += bytes.len();
                return Ok(bytes.len());
            }
            let _ = self.here.send(());
            self.there
                .recv_timeout(std::time::Duration::from_secs(10))
                .map_err(|_| std::io::Error::other("the other side never ran beside this one"))?;
            self.met += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // the passes move to a thread of their own at the first full chunk, and chunks go round
    // between the two threads from there, so an output of any size, one that ends on a chunk's
    // edge included, has to read as its NAR does in one piece. a path named across the edge of
    // two chunks is found as any other.
    #[test]
    fn an_output_reads_the_same_whatever_its_size() {
        let chunk = shikumi_parallel::POOL_FROM;
        let other = |hash: &str, name: &str| {
            StorePath::from_base_name(&format!("{hash}mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}"))
                .unwrap()
        };
        let (own, named, unnamed) = (path("own"), other("1", "named"), other("2", "unnamed"));
        let closure = BTreeSet::from([named.clone(), unnamed]);
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("out");
        for size in [
            0,
            1,
            chunk - 1,
            chunk,
            chunk + 1,
            2 * chunk,
            5 * chunk + 12_345,
        ] {
            let mut contents: Vec<u8> = (0..size).map(|at| (at % 251) as u8).collect();
            // a regular file's NAR puts 96 bytes before its contents, so this hash part lies
            // half in the first chunk and half in the second.
            let across = chunk - 96 - 16;
            if let Some(place) = contents.get_mut(across..across + 32) {
                place.copy_from_slice(named.hash_part().as_bytes());
            }
            std::fs::write(&written, &contents).unwrap();
            let nar = shikumi_derivation::dump(&written).unwrap();
            let read = read_output(&written, &own, &closure.iter().cloned().collect()).unwrap();
            assert_eq!(read.hash, Sha256::digest(&nar), "{size}");
            assert_eq!(read.size, nar.len() as u64, "{size}");
            assert_eq!(
                read.found,
                shikumi_derivation::scan_references(&nar, &closure),
                "{size}"
            );
            assert_eq!(read.found.contains(&named), size >= across + 32, "{size}");
        }
    }

    /// a side of a reading that takes `left` bytes and then fails.
    struct Failing {
        left: usize,
    }

    impl std::io::Write for Failing {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.left {
                return Err(std::io::Error::other("the side failed"));
            }
            self.left -= bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // a pass that fails on its own thread leaves the thread reading the output with nowhere to
    // send its chunks. the reading has to stop there, not wait for a chunk to come back, and
    // what comes back is the pass's own error, whether it failed early or at the last chunk.
    #[test]
    fn a_pass_that_fails_stops_the_reading_with_its_error() {
        let chunk = shikumi_parallel::POOL_FROM;
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("out");
        std::fs::write(&written, vec![7u8; 8 * chunk]).unwrap();
        for left in [0, chunk / 2, 2 * chunk, 8 * chunk] {
            let failed = read_through(
                &written,
                || shikumi_parallel::thread::named("output"),
                Failing { left },
                std::io::sink(),
            )
            .err()
            .map(|error| error.to_string());
            assert_eq!(failed.as_deref(), Some("the side failed"), "{left}");
        }
    }

    // a NAR reaches the reading in whatever pieces its writer copies a file in, and the entries
    // before a file's contents put them off any boundary, so what decides whether hashing and
    // scanning share the pool is how the reading gathers the pieces. only the last piece, shorter
    // than the pool's threshold, may run its two passes one after the other.
    #[test]
    fn a_large_output_is_hashed_and_scanned_side_by_side() {
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("out");
        std::fs::create_dir(&written).unwrap();
        std::fs::write(written.join("a"), [1u8; 100]).unwrap();
        let large = 4 * shikumi_parallel::POOL_FROM + 12_345;
        std::fs::write(written.join("b"), vec![7u8; large]).unwrap();
        let (hashing, scanner) = Meeting::pair();
        let (hashing, scanner) = read_through(
            &written,
            || shikumi_parallel::thread::named("output"),
            hashing,
            scanner,
        )
        .unwrap();
        for (side, read) in [("hashing", hashing), ("scanning", scanner)] {
            assert!(
                read.alone < shikumi_parallel::POOL_FROM,
                "{side} ran {} bytes alone and {} beside the other side",
                read.alone,
                read.met
            );
            assert!(read.met >= large - shikumi_parallel::POOL_FROM, "{side}");
        }
    }

    /// a side of a reading that keeps where each full chunk it's given starts.
    #[derive(Default)]
    struct Buffers(BTreeSet<usize>);

    impl std::io::Write for Buffers {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() == shikumi_parallel::POOL_FROM {
                self.0.insert(bytes.as_ptr() as usize);
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    // a large output goes round the reading's chunks, none freed until it ends, so the chunks a
    // side sees start at as many places as the reading holds chunks.
    #[test]
    fn a_reading_holds_its_chunks_whatever_the_output_s_size() {
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("out");
        std::fs::write(&written, vec![7u8; 16 * shikumi_parallel::POOL_FROM]).unwrap();
        let (seen, _) = read_through(
            &written,
            || shikumi_parallel::thread::named("output"),
            Buffers::default(),
            std::io::sink(),
        )
        .unwrap();
        assert_eq!(seen.0.len(), CHUNKS);
    }

    // a reading whose thread can't start, as under a limit on threads or processes, fails with
    // the error starting it gave.
    #[test]
    fn a_reading_whose_thread_can_t_start_fails_with_its_error() {
        let directory = tempfile::tempdir().unwrap();
        let written = directory.path().join("out");
        std::fs::write(&written, vec![7u8; 2 * shikumi_parallel::POOL_FROM]).unwrap();
        // a stack larger than any address space, so the thread can't be made.
        let unstartable = || shikumi_parallel::thread::named("output").stack_size(1 << 60);
        let error = read_through(&written, unstartable, std::io::sink(), std::io::sink())
            .expect_err("a reading with no thread to pass its chunks finished");
        assert!(
            error.raw_os_error().is_some(),
            "the reading failed with something else than the thread's start: {error}"
        );
    }
}
