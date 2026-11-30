//! the store's own operations, measured apart from any executor: filling a store to a size, and
//! collecting garbage in it while a worktree's root generations keep part of a unit set alive.
//! both delete or grow a store for good, so they run only where the store is declared disposable,
//! by [`DISPOSABLE`], which the measurement VM's configuration creates and no other machine has.
//!
//! a collection is measured through the daemon a user who isn't trusted reaches, by
//! `nix-store --gc`, the same command a user runs, so the number is the daemon's: it walks every
//! root, marks the live closure and deletes the rest of the store. the same cell can instead free
//! the store by one candidate-scoped delete, `nix store delete --skip-live --stdin`, naming what
//! the worktree stopped rooting: the daemon keeps its authority over liveness, under the same lock
//! and root scan, but deletes only what it's named.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use shikumi_contract::{Identifier, Text};
use shikumi_derivation::{NarNode, References, SourceAddress, StoreDir, StorePath};
use shikumi_outputs::{Generations, add_manifest, root_manifest};
use shikumi_trace::{Release, Trace, monotonic_ns, unix_ms};
use shikumi_transport::{CliStore, Endpoint, SourceNar, StoreTransport, Trust, WorkerStore};

use crate::fixture::overhead::{self, Shape, UnitGraph};
use crate::measure::CpuReading;
use crate::record::{
    Candidate, Cpu, Fixture, Machine, Mechanism, NixEnvironment, NixImplementation, Outcome,
    Record, RecordParts, RunIdentity, Scenario, Transport,
};
use crate::steps::{self, Step};

/// the file that declares this machine's store disposable. only the measurement VM has it.
pub const DISPOSABLE: &str = "/etc/shikumi/disposable-store";

/// what every store command needs: the daemon to reach, where to keep root links, and how many
/// connections to open.
#[derive(Debug, Clone)]
pub struct Session {
    pub socket: PathBuf,
    pub work_dir: PathBuf,
    pub connections: NonZeroUsize,
}

/// a collection measurement: `units` paths added fresh each iteration, `builds` root generations
/// written over them in sliding windows of half the set, of which the worktree keeps `keep`.
#[derive(Debug, Clone)]
pub struct Collection {
    pub units: NonZeroU32,
    pub builds: NonZeroU32,
    pub keep: NonZeroUsize,
    pub iterations: u32,
    pub machine: Machine,
    /// a control: the generations' manifests are added but not rooted, so the collection takes
    /// the units the record expects kept, and the record has to refuse it.
    pub unrooted: bool,
    pub freeing: Freeing,
    pub run: RunIdentity,
}

/// how a measured cell frees the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freeing {
    /// `nix-store --gc` over the whole store.
    Collect,
    /// one candidate-scoped delete naming every unrooted unit, every manifest the dropped
    /// generations and replaced roots left, and `rooted` units the kept generations still root.
    Delete { rooted: u32 },
    /// the same delete naming one unrooted unit, for the call's fixed cost.
    DeleteOne,
}

/// refuses unless the store is declared disposable.
pub fn check_disposable() -> Result<(), String> {
    if Path::new(DISPOSABLE).exists() {
        Ok(())
    } else {
        Err(format!(
            "this collects garbage or fills the store for good, so it runs only on a machine whose store is disposable, which {DISPOSABLE} declares; this machine has none"
        ))
    }
}

async fn connect(session: &Session) -> Result<WorkerStore, String> {
    WorkerStore::connect(
        Endpoint::Socket(session.socket.clone()),
        StoreDir::default(),
        session.connections,
    )
    .await
    .map_err(|e| format!("connecting to {}: {e}", session.socket.display()))
}

/// a small distinct path: one file naming its salt and index, with no references.
fn small_path(dir: &StoreDir, salt: &str, index: u64) -> Result<(SourceAddress, Vec<u8>), String> {
    let nar = NarNode::regular(false, format!("{salt} {index}\n").into_bytes())
        .to_nar()
        .map_err(|e| e.to_string())?;
    let name = shikumi_derivation::StoreName::new(format!("{salt}-u{index:07}"))
        .map_err(|e| e.to_string())?;
    let address = dir
        .source_address(&name, nar.hash, References::default())
        .map_err(|e| e.to_string())?;
    Ok((address, nar.bytes))
}

fn sources(paths: Vec<(SourceAddress, Vec<u8>)>) -> Vec<SourceNar> {
    paths
        .into_iter()
        .map(|(address, nar)| SourceNar {
            address,
            nar_size: nar.len() as u64,
            nar: Box::new(Cursor::new(nar)),
        })
        .collect()
}

fn nix_store_delete(dir: &StoreDir, paths: &[StorePath]) -> Result<(), String> {
    let names: Vec<String> = paths.iter().map(|path| dir.display(path)).collect();
    delete_named(&names)
}

/// removes a job's tree, whose roots keep what its builds added live, and what its builds put in
/// the user's memory root, and frees everything they added where `added_to` says, once the job's
/// records are written. the memory goes here because the job's last owners have run, so no owner is due to
/// sweep it, and a job that left it would leave it on the machine.
///
/// the tree is moved aside first, which unroots what it roots as removing it would: a root a
/// build registers is a link at a path in the tree, and the daemon takes one whose link is gone
/// from that path for stale, as it does a removed one. so the walk that removes the tree, which
/// takes seconds for a round's targets, runs beside the delete rather than before it.
async fn clean(
    tree: &Path,
    added: Vec<String>,
    added_to: AddedTo<'_>,
    memory: &Path,
) -> Result<(), String> {
    clean_by(
        tree,
        shikumi_tree::remove_tree,
        free(tree, added, added_to, memory),
    )
    .await
}

/// where the store paths a job's builds added go once its tree has gone: deleted then, or into
/// a bar's [`Gathered`], which deletes every round's at once as the bar ends. every deleting call
/// pays the daemon's sweep of the store's links whatever it deletes, so a bar pays it once, and
/// once more for each flush its disk stop needs.
enum AddedTo<'a> {
    Delete,
    Gathered(&'a mut Gathered),
}

/// what a bar's rounds added to the store, each round's handed over as it ends, kept until
/// [`Gathered::delete`] deletes them all in one call, or [`Gathered::flush`] those so far.
#[derive(Debug, Default)]
pub(crate) struct Gathered {
    added: Vec<String>,
}

impl Gathered {
    /// every path gathered so far.
    pub(crate) fn added(&self) -> &[String] {
        &self.added
    }

    /// deletes everything gathered, in one call, as a clean's store delete is marked.
    pub(crate) async fn delete(self) -> Result<(), String> {
        let _deleting = CleanPart::Delete.mark();
        delete_added_by(self.added, delete_command(), DeletePart::mark).await
    }

    /// deletes everything gathered so far, in one call, and says how many paths that was, so the
    /// rounds after it gather afresh.
    pub(crate) async fn flush(&mut self) -> Result<usize, String> {
        let added = std::mem::take(&mut self.added);
        let paths = added.len();
        let _deleting = CleanPart::Delete.mark();
        delete_added_by(added, delete_command(), DeletePart::mark).await?;
        Ok(paths)
    }
}

/// a part of a clean, marked as a job step of its own: the tree's removal runs beside the
/// freeing, so a reading tells which of the two the clean waited on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanPart {
    MoveAside,
    Remove,
    SweepMemory,
    Delete,
}

impl CleanPart {
    fn mark(self) -> crate::cores::Marked {
        let name = match self {
            Self::MoveAside => "clean: move aside",
            Self::Remove => "clean: remove tree",
            Self::SweepMemory => "clean: sweep memory",
            Self::Delete => "clean: store delete",
        };
        crate::cores::Marked::start(Text::new(name).expect("a clean part's name isn't blank"))
    }
}

/// [`clean`] with the tree's removal and the freeing given, so a test can plant either. `freeing`
/// is a future, so it starts only once the tree has moved aside.
async fn clean_by(
    tree: &Path,
    remove: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static,
    freeing: impl Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let moved = {
        let tree = tree.to_owned();
        let _moving = CleanPart::MoveAside.mark();
        shikumi_parallel::blocking(move || move_aside(&tree)).await
    };
    let removing = match moved {
        Ok(Some(aside)) => Some((
            shikumi_parallel::start_blocking({
                let aside = aside.clone();
                move || {
                    let _removing = CleanPart::Remove.mark();
                    remove(&aside)
                }
            }),
            aside,
        )),
        Ok(None) => None,
        Err(error) => return Err(format!("moving {} aside: {error}", tree.display())),
    };
    let freed = freeing.await;
    let removed = match removing {
        Some((removing, aside)) => removing
            .await
            .expect("removing a tree doesn't panic")
            .map_err(|e| format!("removing {}: {e}", aside.display())),
        None => Ok(()),
    };
    match (freed, removed) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(freeing), Err(removing)) => Err(format!("{freeing}; and {removing}")),
    }
}

/// how many names [`move_aside`] tries after the one it wanted was taken.
const ASIDE_TRIES: u32 = 1000;

/// moves `tree` to where [`clean`] removes it, and returns where; none if there's no tree. the
/// place is beside it, so the move stays on its filesystem and costs one rename, and it's a
/// directory this call made empty, which the rename replaces: a name an interrupted clean left
/// holding its own tree is passed over, never written into.
fn move_aside(tree: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut tries = 0;
    let aside = loop {
        let mut name = tree.as_os_str().to_owned();
        name.push(format!(".removing-{}-{tries}", std::process::id()));
        let aside = PathBuf::from(name);
        match std::fs::create_dir(&aside) {
            Ok(()) => break aside,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < ASIDE_TRIES => {
                tries += 1;
            }
            // no directory to make it in is no tree.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    };
    match std::fs::rename(tree, &aside) {
        Ok(()) => Ok(Some(aside)),
        Err(e) => {
            let _ = std::fs::remove_dir(&aside);
            match e.kind() {
                std::io::ErrorKind::NotFound => Ok(None),
                kind => Err(std::io::Error::new(
                    kind,
                    format!("to {}: {e}", aside.display()),
                )),
            }
        }
    }
}

/// keeps `tree`, a job that failed on what a build did, as `<tree>-kept`, and returns where. its
/// worktrees' links go first, so nothing in it stays rooted and what its builds added is still
/// deleted. each of `states`' databases is copied into it before it moves, since a state can live
/// in the memory root, which goes once the tree is no longer where its builds worked.
async fn keep(tree: &Path, worktrees: &[PathBuf], states: &[PathBuf]) -> Result<PathBuf, String> {
    let (tree, worktrees, states) = (tree.to_owned(), worktrees.to_vec(), states.to_vec());
    shikumi_parallel::blocking(move || {
        for worktree in &worktrees {
            let generations = Generations::for_worktree(worktree, NonZeroUsize::MIN);
            generations
                .release()
                .map_err(|e| format!("releasing {}: {e}", generations.dir().display()))?;
        }
        for (at, state) in states.iter().enumerate() {
            if !shikumi_state::StateDir::in_state_home(state)
                .database()
                .exists()
            {
                continue;
            }
            let copy = tree.join(format!("kept-state-{at}.sqlite"));
            crate::backend::copy_state(state, &copy)?;
        }
        let mut name = tree.as_os_str().to_owned();
        name.push("-kept");
        let kept = PathBuf::from(name);
        std::fs::rename(&tree, &kept)
            .map_err(|e| format!("keeping {} at {}: {e}", tree.display(), kept.display()))?;
        Ok(kept)
    })
    .await
}

/// what [`clean`] does once `tree` has left where its builds worked: what they put in the
/// memory root on `memory` goes, and what they added to the store goes where `added_to` says.
async fn free(
    tree: &Path,
    added: Vec<String>,
    added_to: AddedTo<'_>,
    memory: &Path,
) -> Result<(), String> {
    let sweeping = CleanPart::SweepMemory.mark();
    let memory = memory.to_owned();
    let left = shikumi_parallel::blocking(move || {
        let machine = shikumi_state::memory::Machine::host();
        shikumi_engine::sweep_memory(shikumi_state::memory::Root::find_at(&memory, machine))
    })
    .await;
    drop(sweeping);
    if !left.is_empty() {
        return Err(format!(
            "removing what {} left in the memory root: {}",
            tree.display(),
            left.join("; ")
        ));
    }
    match added_to {
        AddedTo::Delete => {
            let _deleting = CleanPart::Delete.mark();
            delete_added_by(added, delete_command(), DeletePart::mark).await
        }
        AddedTo::Gathered(gathered) => {
            gathered.added.extend(added);
            Ok(())
        }
    }
}

/// a part of a clean's store delete, marked as a job step inside it, so a reading tells the walk
/// over what the job added from the daemon's work, and both from the wait for the blocking pool
/// before them, which is the delete's wall outside its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeletePart {
    /// every path the job added looked for in the store, one `stat` each, so only those still
    /// there are named.
    Check,
    /// the delete's process started.
    Start,
    /// the paths written to its standard input and the input closed.
    Name,
    /// its exit waited for: the one daemon call it makes, split into the four parts below by the
    /// lines the daemon logs as it goes, which the command passes on to its stderr.
    Daemon,
    /// the names handed to the daemon and the collector's lock taken, which waits for any
    /// collection already running.
    Lock,
    /// the roots found, the root directories and every process's open files and maps, up to the
    /// first deletion.
    Roots,
    /// what's named walked and deleted, one log line a path. a delete whose every named path is
    /// live logs none, and its walk falls in the roots.
    Paths,
    /// `.links` swept: every entry in it looked at, however few the job added, so its cost
    /// follows the store's size.
    Links,
}

impl DeletePart {
    /// the daemon's parts in the order it goes through them.
    const DAEMON: [Self; 4] = [Self::Lock, Self::Roots, Self::Paths, Self::Links];

    fn name(self) -> &'static str {
        match self {
            Self::Check => "clean: store delete: check",
            Self::Start => "clean: store delete: start",
            Self::Name => "clean: store delete: name",
            Self::Daemon => "clean: store delete: daemon",
            Self::Lock => "clean: store delete: lock",
            Self::Roots => "clean: store delete: roots",
            Self::Paths => "clean: store delete: paths",
            Self::Links => "clean: store delete: links",
        }
    }

    /// what a line of the delete's stderr says the daemon has moved on to, if anything: the
    /// lines Lix 2.95.4's `LocalStore::collectGarbage` logs at its default level, in
    /// `lix/libstore/gc.cc`, as it finishes taking the lock, starts deleting and starts the
    /// sweep, and its closing note once the sweep is over.
    fn moved_on(line: &str) -> Option<Progress> {
        [
            ("finding garbage collector roots", Progress::To(Self::Roots)),
            (PER_PATH, Progress::To(Self::Paths)),
            ("deleting unused links", Progress::To(Self::Links)),
            ("note: currently hard linking saves", Progress::Done),
        ]
        .into_iter()
        .find_map(|(starts, progress)| line.starts_with(starts).then_some(progress))
    }

    fn mark(self) -> crate::cores::Marked {
        crate::cores::Marked::start(
            Text::new(self.name()).expect("a delete part's name isn't blank"),
        )
    }
}

/// how the daemon's line for each path it deletes begins.
const PER_PATH: &str = "deleting '";

/// where the daemon's work has got to, by its log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    To(DeletePart),
    /// past its last part: what's left is the command's summary and its exit.
    Done,
}

impl Progress {
    fn rank(self) -> usize {
        match self {
            Self::To(part) => DeletePart::DAEMON
                .iter()
                .position(|daemon| *daemon == part)
                .expect("progress is only ever to one of the daemon's parts"),
            Self::Done => DeletePart::DAEMON.len(),
        }
    }
}

/// reads the delete's stderr to its end, marking each of the daemon's parts as its lines say it
/// starts, and returns what it said apart from its per-path lines, for an error to quote. a
/// part's mark ends as the next starts, and only a line that moves the daemon on starts one, so
/// a log the daemon doesn't write as [`DeletePart::moved_on`] reads it leaves its time in the part
/// before.
fn follow<M>(stderr: impl std::io::BufRead, mark: fn(DeletePart) -> M) -> String {
    let mut at = Progress::To(DeletePart::Lock);
    let mut open = Some(mark(DeletePart::Lock));
    let mut said = String::new();
    for line in stderr.split(b'\n') {
        // a read that fails ends the log, and the pipe closes as it returns, so the command
        // can't block writing to it, and its exit still says how the delete went.
        let Ok(line) = line else { break };
        let line = String::from_utf8_lossy(&line);
        let moved = DeletePart::moved_on(&line).filter(|to| to.rank() > at.rank());
        if let Some(to) = moved {
            drop(open.take());
            at = to;
            if let Progress::To(part) = to {
                open = Some(mark(part));
            }
        }
        if !line.starts_with(PER_PATH) {
            said.push_str(&line);
            said.push('\n');
        }
    }
    drop(open);
    said
}

/// what a job has started so far, which it notes as it goes so that however it ends,
/// [`end_job`] knows what to clean: the worktrees its Shikumi builds ran in, the traces those
/// builds were told to write, and what it has gathered of what they added.
#[derive(Debug)]
pub(crate) struct Ran {
    pub(crate) worktrees: Vec<PathBuf>,
    pub(crate) traces: Vec<PathBuf>,
    pub(crate) added: Vec<String>,
    /// set when the job failed on what a build did, such as a record its checks refused: its
    /// state directories, whose databases are copied out as [`end_job`] keeps the tree.
    pub(crate) kept: Option<Vec<PathBuf>>,
    /// the memory filesystem whose root the end sweeps, as the job's configuration names it.
    pub(crate) memory: PathBuf,
}

impl Ran {
    /// a job that has started nothing yet, whose end sweeps the memory root on `memory`.
    pub(crate) fn sweeping(memory: &Path) -> Self {
        Self {
            worktrees: Vec::new(),
            traces: Vec::new(),
            added: Vec::new(),
            kept: None,
            memory: memory.to_owned(),
        }
    }
}

/// ends a job whose builds worked in `tree`, however it went, as [`clean`] does. a job that
/// succeeded gathered everything its builds added. one that failed cleans what [`left_by`] finds,
/// then fails with its own error, beside any the clean ran into. one whose `ran` says to keep its
/// tree keeps it beside where it was, as [`keep`] does, and says where.
pub(crate) async fn end_job<T>(
    tree: &Path,
    outcome: Result<T, String>,
    ran: Ran,
) -> Result<T, String> {
    end(tree, outcome, ran, AddedTo::Delete, None).await
}

/// ends a bar's round as [`end_job`] ends a job, with what its builds added handed to
/// `gathered` rather than deleted. a round it keeps is trimmed as [`trim`] says when the disk
/// is at `stop` with it.
pub(crate) async fn end_round<T>(
    tree: &Path,
    outcome: Result<T, String>,
    ran: Ran,
    gathered: &mut Gathered,
    stop: Option<&crate::bar::DiskStop>,
) -> Result<T, String> {
    end(tree, outcome, ran, AddedTo::Gathered(gathered), stop).await
}

/// removes the directories of `kept`, a round kept for reading, when the disk `stop` names is at
/// it or past it with them: a kept round could otherwise leave the disk past a stop no round may
/// reach. its files, the state copies and the traces, stay. returns what it removed, for the
/// round's error.
async fn trim(kept: &Path, stop: Option<&crate::bar::DiskStop>) -> Result<Option<String>, String> {
    let Some(stop) = stop else {
        return Ok(None);
    };
    let Some(used) = stop.passed()? else {
        return Ok(None);
    };
    let kept = kept.to_owned();
    shikumi_parallel::blocking(move || {
        let entries = std::fs::read_dir(&kept)
            .map_err(|e| format!("reading the kept round {}: {e}", kept.display()))?;
        for entry in entries {
            let entry =
                entry.map_err(|e| format!("reading the kept round {}: {e}", kept.display()))?;
            let path = entry.path();
            let directory = entry
                .file_type()
                .map_err(|e| format!("reading {}: {e}", path.display()))?
                .is_dir();
            if directory {
                shikumi_tree::remove_tree(&path)
                    .map_err(|e| format!("removing {} from the kept round: {e}", path.display()))?;
            }
        }
        Ok::<_, String>(())
    })
    .await?;
    Ok(Some(format!(
        "less its directories, since with them {} had {used} bytes in use, at or past the stop at {}",
        stop.at.display(),
        stop.used
    )))
}

async fn end<T>(
    tree: &Path,
    outcome: Result<T, String>,
    mut ran: Ran,
    added_to: AddedTo<'_>,
    stop: Option<&crate::bar::DiskStop>,
) -> Result<T, String> {
    let memory = std::mem::take(&mut ran.memory);
    let memory = memory.as_path();
    let error = match outcome {
        Ok(value) => {
            clean(tree, ran.added, added_to, memory).await?;
            return Ok(value);
        }
        Err(error) => error,
    };
    let kept = ran.kept.take();
    let worktrees = ran.worktrees.clone();
    let (added, mut problems) = left_by(ran).await;
    let mut error = error;
    let cleaned = match kept {
        Some(states) => match keep(tree, &worktrees, &states).await {
            Ok(at) => {
                let freed = free(tree, added, added_to, memory).await;
                match trim(&at, stop).await {
                    Ok(None) => error = format!("{error}; its round is kept at {}", at.display()),
                    Ok(Some(trimmed)) => {
                        error =
                            format!("{error}; its round is kept at {}, {trimmed}", at.display());
                    }
                    Err(problem) => problems.push(problem),
                }
                freed
            }
            Err(problem) => {
                problems.push(problem);
                clean(tree, added, added_to, memory).await
            }
        },
        None => clean(tree, added, added_to, memory).await,
    };
    if let Err(problem) = cleaned {
        problems.push(problem);
    }
    match problems.is_empty() {
        true => Err(error),
        false => Err(format!(
            "{error}; and cleaning up after it: {}",
            problems.join("; ")
        )),
    }
}

/// every store path a job that failed added, and what went wrong finding them. it may have
/// stopped between a build and its gathering, so each of its worktrees' owners is waited for,
/// since one still at work would add after its trace was read, and every path its traces name,
/// the owners' included, is taken beside what it gathered. a trace that isn't there is a build
/// that never started.
async fn left_by(ran: Ran) -> (Vec<String>, Vec<String>) {
    let Ran {
        worktrees,
        traces,
        mut added,
        kept: _,
        memory: _,
    } = ran;
    let mut problems = Vec::new();
    for worktree in &worktrees {
        let generations = Generations::for_worktree(worktree, NonZeroUsize::MIN);
        let dir = generations.dir().to_owned();
        match shikumi_parallel::blocking(move || dir.try_exists()).await {
            Ok(false) => continue,
            Ok(true) => {}
            Err(problem) => {
                problems.push(format!(
                    "finding {}: {problem}",
                    generations.dir().display()
                ));
                continue;
            }
        }
        if let Err(problem) = shikumi_engine::wait_for_owner(&generations).await {
            problems.push(format!(
                "waiting for {}'s owner: {problem}",
                worktree.display()
            ));
        }
    }
    for trace in &traces {
        let path = trace.clone();
        match shikumi_parallel::blocking(move || path.try_exists()).await {
            Ok(false) => continue,
            Ok(true) => {}
            Err(problem) => {
                problems.push(format!("finding {}: {problem}", trace.display()));
                continue;
            }
        }
        match crate::backend::added_by(trace).await {
            Ok(paths) => added.extend(paths),
            Err(problem) => problems.push(problem),
        }
    }
    added.sort_unstable();
    added.dedup();
    (added, problems)
}

/// deletes the store paths a job added once its record is written, in one call, off the async
/// workers: every deleting call sweeps the store's whole `.links` directory (CppNix 2.35.3,
/// `LocalStore::collectGarbage` in `src/libstore/gc.cc`, for `gcDeleteSpecific`), so it's one
/// per job, never one per path. a path something still roots, such as a kept result, stays, and
/// one already gone isn't named.
pub async fn delete_added(added: Vec<String>) -> Result<(), String> {
    delete_added_by(added, delete_command(), |_| ()).await
}

/// [`delete_added`] by `command`, each part of it under the mark `mark` starts, so a test can plant
/// the command and read the marks.
async fn delete_added_by<M: 'static>(
    added: Vec<String>,
    command: Command,
    mark: fn(DeletePart) -> M,
) -> Result<(), String> {
    shikumi_parallel::blocking(move || {
        let checking = mark(DeletePart::Check);
        let there: Vec<String> = added
            .into_iter()
            .filter(|name| Path::new(name).exists())
            .collect();
        drop(checking);
        match there.is_empty() {
            true => Ok(()),
            false => delete_with(command, &there, mark),
        }
    })
    .await
}

/// one `nix store delete --skip-live` naming `names`, absolute store paths, on its standard input.
/// a named path that's still live is skipped, not an error, so a failure is the call's own.
fn delete_named(names: &[String]) -> Result<(), String> {
    delete_with(delete_command(), names, |_| ())
}

/// the command [`delete_named`] runs, which reads what to delete from its standard input.
fn delete_command() -> Command {
    let mut command = Command::new("nix");
    command.args([
        "--extra-experimental-features",
        "nix-command",
        "store",
        "delete",
        "--skip-live",
        "--stdin",
    ]);
    command
}

/// runs `command` as [`delete_named`] runs its delete, each part under the mark `mark` starts.
fn delete_with<M>(
    mut command: Command,
    names: &[String],
    mark: fn(DeletePart) -> M,
) -> Result<(), String> {
    use std::io::Write as _;
    let starting = mark(DeletePart::Start);
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("running nix store delete: {e}"))?;
    drop(starting);
    let naming = mark(DeletePart::Name);
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let names: String = names.iter().map(|name| format!("{name}\n")).collect();
    let written = stdin.write_all(names.as_bytes());
    drop(stdin);
    drop(naming);
    let waiting = mark(DeletePart::Daemon);
    let stderr = child.stderr.take().expect("stderr is piped");
    // stdout goes nowhere, so reading stderr to its end can't leave the command blocked on a
    // full pipe.
    let said = follow(std::io::BufReader::new(stderr), mark);
    let status = child
        .wait()
        .map_err(|e| format!("waiting for nix store delete: {e}"))?;
    drop(waiting);
    written.map_err(|e| format!("naming the candidates to nix store delete: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "nix store delete --skip-live failed: {}",
            said.trim_end()
        ))
    }
}

fn nix_store_gc() -> Result<(), String> {
    let output = Command::new("nix-store")
        .arg("--gc")
        .output()
        .map_err(|e| format!("running nix-store --gc: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "nix-store --gc failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        ))
    }
}

/// the number of valid paths in the store, from the daemon's own list of them.
pub async fn valid_paths(store: &WorkerStore) -> Result<u64, String> {
    store
        .query_all_valid()
        .await
        .map(|paths| paths.len() as u64)
        .map_err(|e| format!("listing the store's valid paths: {e}"))
}

/// where a daemon keeps each worker's temporary roots, one file named by the worker's pid.
const TEMPROOTS: &str = "/nix/var/nix/temproots";
/// how long a closed connection's worker gets to exit.
const SETTLE: Duration = Duration::from_secs(30);

/// waits until no live daemon worker has a temporary roots file. a worker's temporary roots keep
/// what its client added through a collection, and a client sees its connection close before the
/// worker has exited, so a collection started at once could keep units the record expects
/// deleted. the files are the daemon's and unreadable to this user, but their names are pids,
/// which `/proc` says are alive or not. what it waited for is logged, so a cell that still keeps
/// too much has its evidence.
pub fn settle() -> Result<(), String> {
    let started = Instant::now();
    loop {
        let entries = match std::fs::read_dir(TEMPROOTS) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("listing {TEMPROOTS}: {error}")),
        };
        let live: Vec<String> = entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|pid| pid.bytes().all(|b| b.is_ascii_digit()))
            .filter(|pid| Path::new("/proc").join(pid).exists())
            .collect();
        if live.is_empty() {
            if started.elapsed() > Duration::from_millis(1) {
                eprintln!(
                    "waited {} ms for daemon workers to exit",
                    started.elapsed().as_millis()
                );
            }
            return Ok(());
        }
        if started.elapsed() >= SETTLE {
            return Err(format!(
                "daemon workers {} still hold temporary roots after {} s, so a collection now would keep what they hold",
                live.join(", "),
                SETTLE.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// fills the store with small paths, each batch rooted through its own manifest, until it holds
/// at least `target` valid paths. it's setup for the collection cells, not measured.
pub async fn populate(session: &Session, target: u64, batch: NonZeroU32) -> Result<u64, String> {
    check_disposable()?;
    let dir = StoreDir::default();
    let store = connect(session).await?;
    let have = valid_paths(&store).await?;
    let missing = target.saturating_sub(have);
    let links = session.work_dir.join("population");
    // a batch number from the links already there, so a second populate adds to the first.
    let mut next = std::fs::read_dir(&links)
        .map(|entries| entries.count() as u64)
        .unwrap_or(0);
    let mut added = 0u64;
    while added < missing {
        let count = u64::from(batch.get()).min(missing - added);
        let salt = format!("population{next:05}");
        let paths: Vec<(SourceAddress, Vec<u8>)> = (0..count)
            .map(|i| small_path(&dir, &salt, i))
            .collect::<Result<_, _>>()?;
        let live: BTreeSet<StorePath> = paths.iter().map(|(a, _)| a.path().clone()).collect();
        store
            .add_sources(sources(paths))
            .await
            .map_err(|e| format!("adding population batch {next}: {e}"))?;
        root_manifest(&store, &dir, live, &links.join(format!("root-{next:05}")))
            .await
            .map_err(|e| format!("rooting population batch {next}: {e}"))?;
        added += count;
        next += 1;
    }
    let held = valid_paths(&store).await?;
    store.close().await.map_err(|e| e.to_string())?;
    Ok(held)
}

/// the fixture whose unit count names the paths a collection adds and decides.
fn fixture(units: NonZeroU32) -> Fixture {
    Fixture::Overhead {
        shape: Shape::Wide,
        units,
        action: overhead::Action::EmptyOutput,
        digest: UnitGraph::generate(Shape::Wide, units, overhead::Action::EmptyOutput).digest(),
    }
}

/// measures `iterations` collections and hands each record to `write` as it's made.
pub async fn collect(
    session: &Session,
    collection: &Collection,
    write: &mut dyn FnMut(&Record) -> Result<(), String>,
) -> Result<(), String> {
    check_disposable()?;
    let dir = StoreDir::default();
    let cli = CliStore::connect(dir.clone(), &session.work_dir)
        .await
        .map_err(|e| format!("finding the Nix on the PATH: {e}"))?;
    let settings = crate::nix::settings()?;
    let fixture = fixture(collection.units);
    let count = u64::from(collection.units.get());
    for iteration in 0..collection.iterations {
        // whatever earlier iterations or runs left unrooted goes first, unmeasured, so the
        // measured collection deletes exactly this iteration's unrooted units.
        nix_store_gc()?;
        let salt = format!("gc{iteration:03}");
        let worktree = session.work_dir.join(format!("worktree-{salt}"));
        if worktree.exists() {
            return Err(format!(
                "{} is left from an earlier run; its roots would keep this iteration's paths",
                worktree.display()
            ));
        }
        let store = connect(session).await?;
        let trust = store.trust().await.map_err(|e| e.to_string())?;
        let Prepared {
            all,
            rooted,
            named,
            dead_manifests,
            sentinel: sentinel_path,
        } = prepare(&store, &dir, &worktree, collection, &salt, count).await?;
        // the connections that added the units hold the daemon's temporary roots on them until
        // they close, and a temporary root would keep what the measurement must delete.
        store.close().await.map_err(|e| e.to_string())?;

        settle()?;
        // a connection that adds nothing holds no temporary roots, so counting doesn't change
        // what the collection takes.
        let counter = connect(session).await?;
        let store_valid_paths = valid_paths(&counter).await?;
        counter.close().await.map_err(|e| e.to_string())?;
        let started_at_unix_ms = unix_ms();
        let cpu = CpuReading::now().map_err(|e| e.to_string())?;
        let start_ns = monotonic_ns();
        let trace = Trace::starting_at(start_ns);
        trace
            .time(
                Step::GarbageCollection,
                &[Release::Start],
                || match collection.freeing {
                    Freeing::Collect => nix_store_gc(),
                    Freeing::Delete { .. } | Freeing::DeleteOne => nix_store_delete(&dir, &named),
                },
            )
            .0?;
        let wall_time_ns = monotonic_ns() - start_ns;
        let cpu = CpuReading::now()
            .and_then(|now| now.since(cpu))
            .map_err(|e| e.to_string())?;
        let steps = steps::of(trace).map_err(|e| e.to_string())?;

        let store = connect(session).await?;
        let checked: Vec<StorePath> = all
            .iter()
            .chain(&dead_manifests)
            .chain(&named)
            .chain([&sentinel_path])
            .cloned()
            .collect();
        let valid = store
            .query_valid(&checked)
            .await
            .map_err(|e| format!("validity after the collection: {e}"))?;
        store.close().await.map_err(|e| e.to_string())?;
        let kept = rooted.iter().filter(|p| valid.contains(*p)).count();
        let (deleted, expected_deleted, kept_named, scenario) = match collection.freeing {
            Freeing::Collect => {
                let deleted = all
                    .iter()
                    .filter(|p| !rooted.contains(*p) && !valid.contains(*p))
                    .count();
                (
                    deleted,
                    all.len() - rooted.len(),
                    None,
                    Scenario::GarbageCollection,
                )
            }
            Freeing::Delete { .. } | Freeing::DeleteOne => {
                if !valid.contains(&sentinel_path) {
                    return Err(format!(
                        "the delete took {}, which it wasn't named and nothing rooted: it collected the store instead of the candidates",
                        dir.display(&sentinel_path)
                    ));
                }
                let left: Vec<String> = dead_manifests
                    .iter()
                    .filter(|p| valid.contains(*p))
                    .map(|p| dir.display(p))
                    .collect();
                if !left.is_empty() {
                    return Err(format!(
                        "the delete left named manifests nothing roots: {}",
                        left.join(", ")
                    ));
                }
                // the named paths nothing roots that aren't manifests: the dead units, or a
                // one-path delete's own path.
                let named_dead: Vec<&StorePath> = named
                    .iter()
                    .filter(|p| !rooted.contains(*p) && !dead_manifests.contains(p))
                    .collect();
                let deleted = named_dead.iter().filter(|p| !valid.contains(**p)).count();
                let kept_named = named
                    .iter()
                    .filter(|p| rooted.contains(*p) && valid.contains(*p))
                    .count();
                (
                    deleted,
                    named_dead.len(),
                    Some(u32::try_from(kept_named).map_err(|e| e.to_string())?),
                    Scenario::CandidateDeletion,
                )
            }
        };
        let record = Record::new(RecordParts {
            started_at_unix_ms,
            machine: collection.machine.clone(),
            nix: Some(nix(&cli, settings, trust)?),
            candidate: candidate(collection)?,
            run: collection.run.clone(),
            transport: Some(Transport::DaemonSocket),
            fixture: fixture.clone(),
            scenario,
            selection: None,
            incremental: None,
            iteration,
            slots: None,
            wall_time_ns,
            cpu: Cpu::Job {
                job: cpu.job,
                machine: cpu.machine,
            },
            buckets: steps.buckets,
            covered_ns: steps.covered_ns,
            outcome: Outcome::Collection {
                kept: u32::try_from(kept).map_err(|e| e.to_string())?,
                expected_kept: u32::try_from(rooted.len()).map_err(|e| e.to_string())?,
                deleted: u32::try_from(deleted).map_err(|e| e.to_string())?,
                expected_deleted: u32::try_from(expected_deleted).map_err(|e| e.to_string())?,
                kept_named,
            },
            store_valid_paths: Some(store_valid_paths),
            peak_memory_bytes: None,
            conditions: None,
            short_memory: None,
            beside_owner: None,
        })
        .map_err(|e| e.to_string())?;
        write(&record)?;
        // the worktree goes, so the next iteration's first collection takes this one's units.
        shikumi_tree::remove_tree(&worktree)
            .map_err(|e| format!("removing {}: {e}", worktree.display()))?;
    }
    Ok(())
}

/// writes `builds` root generations over `all` as successive builds of one worktree would, each
/// rooting a window of half the units a step further on, and returns the units the kept
/// generations root, with the top of every manifest tree it wrote: each generation's and each
/// replaced root's.
async fn write_generations<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    worktree: &Path,
    collection: &Collection,
    all: &[StorePath],
) -> Result<(BTreeSet<StorePath>, BTreeSet<StorePath>), String> {
    let generations = Generations::for_worktree(worktree, collection.keep);
    let mut tops = BTreeSet::new();
    let target = |link: &Path| -> Result<Option<StorePath>, String> {
        match std::fs::read_link(link) {
            Ok(target) => Ok(target.to_str().and_then(|t| dir.parse(t).ok())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("reading {}: {e}", link.display())),
        }
    };
    let builds = collection.builds.get() as usize;
    let window = (all.len() / 2).max(1);
    let stride = ((all.len() - window) / builds).max(1);
    let mut windows = Vec::with_capacity(builds);
    for build in 0..builds {
        let start = (build * stride).min(all.len() - window);
        let live: BTreeSet<StorePath> = all[start..start + window].iter().cloned().collect();
        if collection.unrooted {
            let top = add_manifest(store, dir, live.clone(), &T::Hold::default())
                .await
                .map_err(|e| format!("writing root generation {build}: {e}"))?;
            tops.insert(top.path().clone());
        } else {
            let generation = generations
                .write(store, dir, live.clone(), &T::Hold::default())
                .await
                .map_err(|e| format!("writing root generation {build}: {e}"))?;
            tops.extend(target(&generation.link)?);
            tops.extend(target(&generations.dir().join("root"))?);
        }
        windows.push(live);
    }
    let kept = windows.len().saturating_sub(collection.keep.get());
    Ok((windows.into_iter().skip(kept).flatten().collect(), tops))
}

/// one iteration's store, ready to be freed.
struct Prepared {
    /// the unit paths added.
    all: Vec<StorePath>,
    /// the units the kept generations root.
    rooted: BTreeSet<StorePath>,
    /// what a delete names; empty for a collection.
    named: Vec<StorePath>,
    /// the named manifests, which must all go.
    dead_manifests: Vec<StorePath>,
    /// unrooted and never named: a candidate-scoped delete that took it collected the store.
    sentinel: StorePath,
}

/// adds `count` fresh units and the sentinel, writes the worktree's root generations over the
/// units, and works out what a delete names. a one-path delete gets one more path of its own,
/// unrooted and referred to by nothing, since a unit a dead manifest still refers to is kept by
/// CppNix and Determinate and taken with its referrer by Lix: different work on each.
async fn prepare<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    worktree: &Path,
    collection: &Collection,
    salt: &str,
    count: u64,
) -> Result<Prepared, String> {
    let mut paths: Vec<(SourceAddress, Vec<u8>)> = (0..count)
        .map(|i| small_path(dir, salt, i))
        .collect::<Result<_, _>>()?;
    let all: Vec<StorePath> = paths.iter().map(|(a, _)| a.path().clone()).collect();
    let sentinel = small_path(dir, &format!("sentinel-{salt}"), 0)?;
    let sentinel_path = sentinel.0.path().clone();
    paths.push(sentinel);
    let lone = if collection.freeing == Freeing::DeleteOne {
        let lone = small_path(dir, &format!("lone-{salt}"), 0)?;
        let path = lone.0.path().clone();
        paths.push(lone);
        Some(path)
    } else {
        None
    };
    store
        .add_sources(sources(paths))
        .await
        .map_err(|e| format!("adding the units: {e}"))?;
    let (rooted, manifests) = write_generations(store, dir, worktree, collection, &all).await?;
    let (named, dead_manifests) = match lone {
        Some(lone) => (vec![lone], Vec::new()),
        None => {
            candidates(
                store,
                worktree,
                collection.freeing,
                &all,
                &rooted,
                manifests,
            )
            .await?
        }
    };
    Ok(Prepared {
        all,
        rooted,
        named,
        dead_manifests,
        sentinel: sentinel_path,
    })
}

/// what a delete names, and the manifests among them that must go. the dead manifests are every
/// manifest under the trees written that the worktree's current `root` doesn't reach.
async fn candidates<T: StoreTransport>(
    store: &T,
    worktree: &Path,
    freeing: Freeing,
    all: &[StorePath],
    rooted: &BTreeSet<StorePath>,
    tops: BTreeSet<StorePath>,
) -> Result<(Vec<StorePath>, Vec<StorePath>), String> {
    let dead_units = all.iter().filter(|p| !rooted.contains(*p));
    match freeing {
        Freeing::Collect | Freeing::DeleteOne => Ok((Vec::new(), Vec::new())),
        Freeing::Delete {
            rooted: named_rooted,
        } => {
            let root = std::fs::read_link(worktree.join(".shikumi").join("roots").join("root"))
                .map_err(|e| format!("reading the worktree's root: {e}"))?;
            let root = StoreDir::default()
                .parse(&root.to_string_lossy())
                .map_err(|e| e.to_string())?;
            let written = manifests(store, tops).await?;
            let live = manifests(store, BTreeSet::from([root])).await?;
            let dead: Vec<StorePath> = written.difference(&live).cloned().collect();
            let named = dead_units
                .cloned()
                .chain(dead.iter().cloned())
                .chain(rooted.iter().take(named_rooted as usize).cloned())
                .collect();
            Ok((named, dead))
        }
    }
}

/// every manifest in the trees under `tops`, read from the store level by level. a manifest's
/// references are units or manifests, and only manifests are walked.
async fn manifests<T: StoreTransport>(
    store: &T,
    tops: BTreeSet<StorePath>,
) -> Result<BTreeSet<StorePath>, String> {
    let mut found = BTreeSet::new();
    let mut level: Vec<StorePath> = tops.into_iter().collect();
    while !level.is_empty() {
        let infos = store
            .query_path_info(&level)
            .await
            .map_err(|e| format!("reading the manifests: {e}"))?;
        level = Vec::new();
        for info in infos {
            if found.insert(info.path) {
                level.extend(
                    info.references
                        .into_iter()
                        .filter(|r| r.name() == "shikumi-roots" && !found.contains(r)),
                );
            }
        }
    }
    Ok(found)
}

fn nix(
    cli: &CliStore,
    settings: crate::record::NixSettings,
    trust: Trust,
) -> Result<NixImplementation, String> {
    // a record from anywhere but the measurement VM can't exist, since the commands refuse to run
    // elsewhere.
    crate::nix::implementation(
        cli.implementation(),
        NixEnvironment::VirtualMachine,
        settings,
        trust,
    )
}

fn candidate(collection: &Collection) -> Result<Candidate, String> {
    let (name, named) = match collection.freeing {
        Freeing::Collect => ("nix-store-gc", String::new()),
        Freeing::Delete { rooted } => ("nix-store-delete", format!(" rooted-candidates={rooted}")),
        Freeing::DeleteOne => ("nix-store-delete", " one-path".to_owned()),
    };
    Ok(Candidate {
        name: Identifier::new(name).map_err(|e| e.to_string())?,
        version: Text::new(format!(
            "shikumi-bench {} builds={} keep={}{named}",
            env!("CARGO_PKG_VERSION"),
            collection.builds,
            collection.keep
        ))
        .map_err(|e| e.to_string())?,
        mechanism: Mechanism::Store,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use shikumi_transport::MemoryStore;

    use super::*;

    fn collection(freeing: Freeing) -> Collection {
        Collection {
            units: NonZeroU32::new(400).unwrap(),
            builds: NonZeroU32::new(4).unwrap(),
            keep: NonZeroUsize::new(2).unwrap(),
            iterations: 1,
            machine: crate::measure::machine(None).unwrap(),
            unrooted: false,
            freeing,
            run: crate::record::RunIdentity {
                commit: crate::record::Commit::new("3a0bd5a0b432f2d07237e04e4c460cdd7939ce6d")
                    .unwrap(),
                repetition: 0,
                built: None,
                placement: None,
            },
        }
    }

    // a one-path delete measures the call's fixed cost only if its one path is the same work on
    // every implementation: CppNix and Determinate keep a candidate whose referrer wasn't named,
    // and Lix deletes the referrer too. so the path it names has no referrer at all.
    #[test]
    fn the_one_path_candidate_has_no_referrer() {
        let store = MemoryStore::default();
        let worktree = tempfile::tempdir().unwrap();
        let prepared = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(prepare(
                &store,
                &StoreDir::default(),
                worktree.path(),
                &collection(Freeing::DeleteOne),
                "one",
                400,
            ))
            .unwrap();
        assert_eq!(prepared.named.len(), 1);
        let named = &prepared.named[0];
        assert!(store.holds(named) && !prepared.rooted.contains(named));
        let referrers = store.referrers(named);
        assert!(
            referrers.is_empty(),
            "the one-path candidate is referred to by {referrers:?}, so it isn't the same work everywhere"
        );
    }

    /// a trace of one build's whole run, written to `at`, that names `added` and ends as `ended`
    /// says.
    fn write_trace(at: &Path, added: &str, ended: fn(&shikumi_trace::Trace)) {
        let traced = shikumi_trace::Trace::start();
        traced.added([added.to_owned()]);
        ended(&traced);
        let mut text = Vec::new();
        traced.finish().unwrap().write(&mut text).unwrap();
        std::fs::write(at, text).unwrap();
    }

    fn built(trace: &shikumi_trace::Trace) {
        trace.build(shikumi_trace::BuildLine {
            memory: None,
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: None,
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
        });
    }

    // a job that failed between a build and its gathering is cleaned of what the build's trace
    // names and of what the worktree's owner added, which it may still have been adding when the
    // job failed: the owner's trace is read only once the owner is done.
    #[test]
    fn a_failed_job_finds_what_its_builds_and_their_owners_added() {
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory.path().join("ws");
        let generations = Generations::for_worktree(&worktree, NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let trace = directory.path().join("trace-0-cold.jsonl");
        let build = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-the-build";
        let owner = "/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-its-owner";
        let gathered = "/nix/store/2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-gathered";
        write_trace(&trace, build, shikumi_trace::Trace::failed);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let running = runtime
            .block_on(shikumi_engine::running(&generations))
            .unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let owning = std::thread::spawn({
            let (done, owned) = (done.clone(), shikumi_rust::OwnerTrace::Started.of(&trace));
            move || {
                std::thread::sleep(Duration::from_millis(300));
                write_trace(&owned, owner, built);
                done.store(true, std::sync::atomic::Ordering::SeqCst);
                drop(running);
            }
        });
        let (added, problems) = runtime.block_on(left_by(Ran {
            worktrees: vec![worktree, directory.path().join("never-built")],
            traces: vec![trace, directory.path().join("never-started.jsonl")],
            added: vec![gathered.to_owned()],
            ..Ran::sweeping(directory.path())
        }));
        assert!(
            done.load(std::sync::atomic::Ordering::SeqCst),
            "a failed job read its traces while the worktree's owner was still at work"
        );
        owning.join().unwrap();
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(added, [build, owner, gathered]);
    }

    // a job that fails after its builds ends as one that succeeds does: its tree and what its
    // builds put in the user's memory root go, and it fails with its own error.
    #[test]
    fn a_job_that_fails_after_its_builds_leaves_nothing_of_its_own() {
        shikumi_testing::passes_with_memory(
            "store::tests::a_job_that_fails_after_its_builds_leaves_nothing_of_its_own_inside",
            4 << 30,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_job_that_fails_after_its_builds_leaves_nothing_of_its_own"]
    fn a_job_that_fails_after_its_builds_leaves_nothing_of_its_own_inside() {
        shikumi_testing::in_memory_of_its_own();
        use shikumi_state::memory::{Root, place};
        let directory = tempfile::tempdir().unwrap();
        let job = directory.path().join("round-0");
        let root = Root::find().expect("the namespace mounts a memory filesystem");
        let state = shikumi_state::StateDir::in_state_home(&job.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let worktree = job.join("ws");
        let sessions = worktree.join(".shikumi/roots/sessions");
        drop(
            place(
                (Some(&root), root.building().unwrap()),
                &state,
                &sessions,
                |_| {},
            )
            .unwrap(),
        );
        let trace = job.join("trace-0-cold.jsonl");
        // the path isn't in the store, so no daemon is asked to delete it.
        let gone = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-never-added";
        write_trace(&trace, gone, shikumi_trace::Trace::failed);
        let ended = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(end_job::<()>(
                &job,
                Err("the round's record".to_owned()),
                Ran {
                    worktrees: vec![worktree],
                    traces: vec![trace],
                    ..Ran::sweeping(Path::new(shikumi_testing::MEMORY))
                },
            ));
        assert_eq!(ended, Err("the round's record".to_owned()));
        assert!(!job.exists(), "a failed job left its tree");
        let left: Vec<String> = std::fs::read_dir(root.dir())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                entry.file_type().unwrap().is_dir() || name.ends_with(".for")
            })
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            Vec::<String>::new(),
            "a failed job left its memory in the root"
        );
    }

    // a job that failed on what a build did keeps its round: the tree, its lead build's trace and a
    // copy of each candidate's state database stay beside where it was, its error says where,
    // and no link in it roots anything, so every store path its builds added still goes.
    #[test]
    fn a_round_a_build_s_record_refused_is_kept_with_nothing_rooted() {
        shikumi_testing::passes_with_memory(
            "store::tests::a_round_a_build_s_record_refused_is_kept_with_nothing_rooted_inside",
            4 << 30,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_round_a_build_s_record_refused_is_kept_with_nothing_rooted"]
    fn a_round_a_build_s_record_refused_is_kept_with_nothing_rooted_inside() {
        shikumi_testing::in_memory_of_its_own();
        let directory = tempfile::tempdir().unwrap();
        let job = directory.path().join("round-4");
        let worktree = job.join("shikumi-0");
        let generations = Generations::for_worktree(&worktree, NonZeroUsize::MIN);
        let printed = generations.dir().join("printed");
        std::fs::create_dir_all(&printed).unwrap();
        let rooted = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-shikumi-roots";
        std::os::unix::fs::symlink(rooted, generations.dir().join("generation-1")).unwrap();
        std::os::unix::fs::symlink(rooted, printed.join("1-0")).unwrap();
        let state = job.join("state-0");
        let database = shikumi_state::StateDir::in_state_home(&state).database();
        std::fs::create_dir_all(database.parent().unwrap()).unwrap();
        drop(shikumi_state::Database::open(&database).unwrap());
        let lead = job.join("trace-0-back-to-back-hub-edit-lead.jsonl");
        // the path isn't in the store, so no daemon is asked to delete it.
        let gone = "/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-never-added";
        write_trace(&lead, gone, shikumi_trace::Trace::failed);
        let ended = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(end_job::<()>(
                &job,
                Err("the record was refused".to_owned()),
                Ran {
                    worktrees: vec![worktree],
                    traces: vec![lead],
                    kept: Some(vec![state]),
                    ..Ran::sweeping(Path::new(shikumi_testing::MEMORY))
                },
            ));
        let kept = directory.path().join("round-4-kept");
        assert_eq!(
            ended,
            Err(format!(
                "the record was refused; its round is kept at {}",
                kept.display()
            ))
        );
        assert!(!job.exists(), "the round stayed where its builds worked");
        assert!(
            kept.join("trace-0-back-to-back-hub-edit-lead.jsonl")
                .exists()
        );
        assert!(kept.join("kept-state-0.sqlite").exists());
        let roots = kept.join("shikumi-0/.shikumi/roots");
        for dir in [roots.clone(), roots.join("printed")] {
            let links: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.symlink_metadata().unwrap().is_symlink())
                .collect();
            assert_eq!(links, Vec::<PathBuf>::new(), "a kept round still roots");
        }
    }

    // a round kept for reading can't leave the disk past the bar's stop, as one with a Cargo
    // target and a state of 24 GB once did: with the disk at its stop, the kept round keeps its
    // files, the state copies and the traces, and loses its directories, and its error says so.
    // with the disk under its stop, it keeps everything.
    #[test]
    fn a_kept_round_leaves_the_disk_under_the_bar_s_stop() {
        shikumi_testing::passes_with_memory(
            "store::tests::a_kept_round_leaves_the_disk_under_the_bar_s_stop_inside",
            4 << 30,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_kept_round_leaves_the_disk_under_the_bar_s_stop"]
    fn a_kept_round_leaves_the_disk_under_the_bar_s_stop_inside() {
        shikumi_testing::in_memory_of_its_own();
        fn full(_: &Path) -> Result<crate::bar::Blocks, String> {
            Ok(crate::bar::Blocks {
                total: 100,
                free: 0,
                available: 0,
                size: 1,
            })
        }
        fn empty(_: &Path) -> Result<crate::bar::Blocks, String> {
            Ok(crate::bar::Blocks {
                total: 100,
                free: 100,
                available: 100,
                size: 1,
            })
        }
        for (read, trimmed) in [(full as fn(&Path) -> _, true), (empty, false)] {
            let directory = tempfile::tempdir().unwrap();
            let round = directory.path().join("round-0");
            std::fs::create_dir_all(round.join("cargo/target")).unwrap();
            std::fs::write(round.join("cargo/target/big"), "build output").unwrap();
            std::fs::write(round.join("trace-0-cold.jsonl"), "{}").unwrap();
            let stop = crate::bar::DiskStop {
                at: directory.path().to_owned(),
                used: 90,
                read,
            };
            let ended = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(end::<()>(
                    &round,
                    Err("the outputs differ".to_owned()),
                    Ran {
                        kept: Some(Vec::new()),
                        ..Ran::sweeping(Path::new(shikumi_testing::MEMORY))
                    },
                    AddedTo::Delete,
                    Some(&stop),
                ))
                .unwrap_err();
            let kept = directory.path().join("round-0-kept");
            assert!(
                kept.join("trace-0-cold.jsonl").exists(),
                "the kept trace went"
            );
            assert_eq!(
                (
                    kept.join("cargo").exists(),
                    ended.contains("less its directories")
                ),
                (!trimmed, trimmed),
                "{ended}"
            );
        }
    }

    /// a round's tree under a fresh directory, with a file in it, for a planted clean.
    fn planted_tree() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let tree = directory.path().join("round-0");
        std::fs::create_dir_all(tree.join("ws/target")).unwrap();
        std::fs::write(tree.join("ws/target/lib.rlib"), "x").unwrap();
        (directory, tree)
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    // the tree's removal runs beside the store's free, so however long the walk takes, the
    // delete doesn't wait for it: a planted removal that ends only once the free has started
    // still ends.
    #[test]
    fn a_slow_removal_doesn_t_hold_up_the_store_free() {
        let (_directory, tree) = planted_tree();
        let (started, freeing_started) = std::sync::mpsc::channel::<()>();
        let remove = move |aside: &Path| {
            freeing_started
                .recv_timeout(Duration::from_secs(10))
                .map_err(|_| std::io::Error::other("the free never started while the tree went"))?;
            shikumi_tree::remove_tree(aside)
        };
        let freeing = {
            let tree = tree.clone();
            async move {
                assert!(
                    !tree.exists(),
                    "the free started with the tree still where its builds worked"
                );
                // a serial clean's planted removal has given up and dropped its end by now, and
                // its error is the failure the test reports.
                let _ = started.send(());
                Ok(())
            }
        };
        assert_eq!(block_on(clean_by(&tree, remove, freeing)), Ok(()));
    }

    // a clean an earlier run left unfinished leaves its aside directory where the next clean of
    // the same tree would put its own; that clean still moves its tree aside and removes it, and
    // leaves the stale one as it found it.
    #[test]
    fn a_stale_aside_from_an_interrupted_clean_doesn_t_stop_the_next() {
        let (directory, tree) = planted_tree();
        let mut stale = tree.as_os_str().to_owned();
        stale.push(format!(".removing-{}-0", std::process::id()));
        let stale = PathBuf::from(stale);
        std::fs::create_dir_all(stale.join("ws")).unwrap();
        std::fs::write(stale.join("ws/left"), "x").unwrap();
        let cleaned = block_on(clean_by(&tree, shikumi_tree::remove_tree, async { Ok(()) }));
        assert_eq!(cleaned, Ok(()));
        let beside: Vec<PathBuf> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(beside, vec![stale.clone()], "the clean left its tree");
        assert!(
            stale.join("ws/left").exists(),
            "the clean took the stale aside"
        );
    }

    /// one log of marks for each test that reads them, since tests share the process.
    static DELETE_MARKS: [std::sync::Mutex<Vec<String>>; 3] =
        [const { std::sync::Mutex::new(Vec::new()) }; 3];

    /// a delete part's mark that logs its start and its end in log `LOG`, as
    /// [`DeletePart::mark`] writes them on stderr, from whichever thread the delete runs on.
    struct Noted<const LOG: usize>(DeletePart);

    impl<const LOG: usize> Noted<LOG> {
        fn start(part: DeletePart) -> Self {
            DELETE_MARKS[LOG]
                .lock()
                .unwrap()
                .push(format!("start {}", part.name()));
            Self(part)
        }

        fn taken() -> Vec<String> {
            std::mem::take(&mut *DELETE_MARKS[LOG].lock().unwrap())
        }
    }

    impl<const LOG: usize> Drop for Noted<LOG> {
        fn drop(&mut self) {
            DELETE_MARKS[LOG]
                .lock()
                .unwrap()
                .push(format!("end {}", self.0.name()));
        }
    }

    /// a planted delete that reads its names to their end and then logs `log` on stderr, as the
    /// daemon's lines reach `nix store delete`'s, and exits with `status`, with shell builtins
    /// alone.
    fn planted_delete(log: &[&str], status: u8) -> Command {
        let mut planted = Command::new("/bin/sh");
        planted
            .arg("-c")
            .arg(r#"while IFS= read -r _; do :; done; printf '%s\n' "$@" >&2; exit "$0""#)
            .arg(status.to_string())
            .args(log);
        planted
    }

    /// what Lix logs for a delete of two dead paths, in order, with a contended lock.
    const DAEMON_LOG: [&str; 7] = [
        "waiting for the big garbage collector lock...",
        "finding garbage collector roots...",
        "deleting '/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a'",
        "deleting '/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-b'",
        "deleting unused links...",
        "note: currently hard linking saves 0.00 MiB",
        "2 store paths deleted, 0.00 MiB freed",
    ];

    // the daemon's wall is split by what it logs: its lock until it says it's finding roots, the
    // roots until its first deletion, the paths until it starts on `.links`, and the sweep until
    // its closing note, the four in turn inside the wait for it. only the first of its per-path
    // lines moves it on, and the time after the note is the wait's own.
    #[test]
    fn a_store_delete_marks_the_daemon_s_parts_as_its_log_reaches_them() {
        let directory = tempfile::tempdir().unwrap();
        let there = directory.path().join("there");
        std::fs::write(&there, "x").unwrap();
        let added = vec![there.to_string_lossy().into_owned()];
        block_on(delete_added_by(
            added,
            planted_delete(&DAEMON_LOG, 0),
            Noted::<1>::start,
        ))
        .unwrap();
        let marks = Noted::<1>::taken();
        let daemon: Vec<&str> = marks
            .iter()
            .map(String::as_str)
            .skip_while(|mark| *mark != "start clean: store delete: daemon")
            .collect();
        assert_eq!(
            daemon,
            [
                "start clean: store delete: daemon",
                "start clean: store delete: lock",
                "end clean: store delete: lock",
                "start clean: store delete: roots",
                "end clean: store delete: roots",
                "start clean: store delete: paths",
                "end clean: store delete: paths",
                "start clean: store delete: links",
                "end clean: store delete: links",
                "end clean: store delete: daemon",
            ],
            "the daemon's wait wasn't split by its log: {marks:#?}"
        );
    }

    // a delete that fails says what the command logged, every line but the one per path it
    // deleted, which in a round's delete would bury the error under thousands.
    #[test]
    fn a_failed_store_delete_quotes_its_log_without_its_paths() {
        let directory = tempfile::tempdir().unwrap();
        let there = directory.path().join("there");
        std::fs::write(&there, "x").unwrap();
        let mut log = DAEMON_LOG.to_vec();
        log.push("error: the planted delete failed");
        let failed = block_on(delete_added_by(
            vec![there.to_string_lossy().into_owned()],
            planted_delete(&log, 1),
            Noted::<2>::start,
        ));
        let expected: Vec<&str> = log
            .iter()
            .copied()
            .filter(|line| !line.starts_with("deleting '"))
            .collect();
        assert_eq!(
            failed,
            Err(format!(
                "nix store delete --skip-live failed: {}",
                expected.join("\n")
            ))
        );
    }

    // a clean's store delete marks each of its parts in turn, each ending before the next starts,
    // so a reading splits its wall between the walk over what the job added, the command's start,
    // the names it's handed and the daemon's work; and the walk names only what's still there. a
    // daemon that logs nothing leaves its whole wait in its lock.
    #[test]
    fn a_store_delete_marks_its_walk_its_start_its_names_and_the_daemon_in_turn() {
        let directory = tempfile::tempdir().unwrap();
        let (there, gone, named) = (
            directory.path().join("there"),
            directory.path().join("gone"),
            directory.path().join("named"),
        );
        std::fs::write(&there, "x").unwrap();
        // a planted delete that writes the names it reads to `named`, with shell builtins alone.
        let mut planted = Command::new("/bin/sh");
        planted
            .arg("-c")
            .arg(r#"while IFS= read -r line; do printf '%s\n' "$line"; done > "$0""#)
            .arg(&named);
        let added = [&there, &gone].map(|path| path.to_string_lossy().into_owned());
        block_on(delete_added_by(added.to_vec(), planted, Noted::<0>::start)).unwrap();
        assert_eq!(
            Noted::<0>::taken(),
            [
                "start clean: store delete: check",
                "end clean: store delete: check",
                "start clean: store delete: start",
                "end clean: store delete: start",
                "start clean: store delete: name",
                "end clean: store delete: name",
                "start clean: store delete: daemon",
                "start clean: store delete: lock",
                "end clean: store delete: lock",
                "end clean: store delete: daemon",
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&named).unwrap(),
            format!("{}\n", there.display()),
            "the delete was handed other names than the added paths still there"
        );
    }

    // the next round's cold build starts once the clean returns, so it returns only once the
    // store is freed and the tree is gone, whichever ends last, and a failed free still waits
    // for the removal and says what failed.
    #[test]
    fn a_clean_returns_once_the_store_is_freed_and_the_tree_is_gone() {
        for fails in [false, true] {
            let (directory, tree) = planted_tree();
            let removed = Arc::new(AtomicBool::new(false));
            let freed = Arc::new(AtomicBool::new(false));
            let remove = {
                let removed = removed.clone();
                move |aside: &Path| {
                    std::thread::sleep(Duration::from_millis(300));
                    shikumi_tree::remove_tree(aside)?;
                    removed.store(true, Ordering::SeqCst);
                    Ok(())
                }
            };
            let freeing = {
                let freed = freed.clone();
                async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    freed.store(true, Ordering::SeqCst);
                    match fails {
                        true => Err("the planted free failed".to_owned()),
                        false => Ok(()),
                    }
                }
            };
            // what the clean left is read inside the runtime, since dropping a runtime waits for
            // its blocking jobs and would finish a removal the clean let run on.
            let (cleaned, was_freed, was_removed, beside) = block_on(async {
                let cleaned = clean_by(&tree, remove, freeing).await;
                let beside: Vec<PathBuf> = std::fs::read_dir(directory.path())
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                (
                    cleaned,
                    freed.load(Ordering::SeqCst),
                    removed.load(Ordering::SeqCst),
                    beside,
                )
            });
            let expected = match fails {
                true => Err("the planted free failed".to_owned()),
                false => Ok(()),
            };
            assert_eq!(cleaned, expected);
            assert!(was_freed, "the clean returned before the free ended");
            assert!(
                was_removed,
                "the clean returned before the tree's removal ended"
            );
            assert_eq!(beside, Vec::<PathBuf>::new(), "the clean left its tree");
        }
    }

    // a bar's rounds each hand what they added to the bar's one delete rather than deleting it:
    // after two rounds end, both rounds' paths are gathered and still there, and no delete ran.
    #[test]
    fn a_round_hands_what_it_added_to_the_bar_s_one_delete() {
        shikumi_testing::passes_with_memory(
            "store::tests::a_round_hands_what_it_added_to_the_bar_s_one_delete_inside",
            4 << 30,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_round_hands_what_it_added_to_the_bar_s_one_delete"]
    fn a_round_hands_what_it_added_to_the_bar_s_one_delete_inside() {
        shikumi_testing::in_memory_of_its_own();
        let directory = tempfile::tempdir().unwrap();
        let mut gathered = Gathered::default();
        let mut planted = Vec::new();
        for round in 0..2 {
            let tree = directory.path().join(format!("round-{round}"));
            std::fs::create_dir_all(&tree).unwrap();
            // a path a real delete would act on: it's the round's own, outside the store, so a
            // delete of it fails, as a round deleting its own would here.
            let added = directory.path().join(format!("added-{round}"));
            std::fs::write(&added, "kept").unwrap();
            planted.push(added.to_string_lossy().into_owned());
            let ran = Ran {
                added: vec![planted[round].clone()],
                ..Ran::sweeping(Path::new(shikumi_testing::MEMORY))
            };
            block_on(end_round(&tree, Ok(()), ran, &mut gathered, None)).unwrap();
            assert!(!tree.exists(), "round {round}'s tree is still there");
        }
        assert_eq!(gathered.added(), planted.as_slice());
        assert!(
            planted.iter().all(|path| Path::new(path).exists()),
            "a round deleted what it added"
        );
    }

    // a job's clean leaves nothing of its tree, where it was, beside it or in the user's memory
    // root: the worktree and state directory its builds placed there serve nothing once the tree
    // has moved aside to go, and no later owner is due to sweep them.
    #[test]
    fn a_cleaned_job_leaves_nothing_in_the_memory_root() {
        shikumi_testing::passes_with_memory(
            "store::tests::a_cleaned_job_leaves_nothing_in_the_memory_root_inside",
            4 << 30,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_cleaned_job_leaves_nothing_in_the_memory_root"]
    fn a_cleaned_job_leaves_nothing_in_the_memory_root_inside() {
        shikumi_testing::in_memory_of_its_own();
        use shikumi_state::memory::{Root, Work, place};
        let directory = tempfile::tempdir().unwrap();
        let job = directory.path().join("round-0");
        let root = Root::find().expect("the namespace mounts a memory filesystem");
        let state = shikumi_state::StateDir::in_state_home(&job.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let sessions = job.join("ws/.shikumi/roots/sessions");
        let placed = place(
            (Some(&root), root.building().unwrap()),
            &state,
            &sessions,
            |_| {},
        )
        .unwrap();
        assert!(
            matches!(placed.work, Work::InMemory { .. }),
            "the job's worktree wasn't put in memory"
        );
        std::fs::write(sessions.join("kept"), "x").unwrap();
        drop(placed);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(clean(
                &job,
                Vec::new(),
                AddedTo::Delete,
                Path::new(shikumi_testing::MEMORY),
            ))
            .unwrap();
        let beside: Vec<PathBuf> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(beside, Vec::<PathBuf>::new(), "a cleaned job left its tree");
        let left: Vec<String> = std::fs::read_dir(root.dir())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                entry.file_type().unwrap().is_dir() || name.ends_with(".for")
            })
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            left,
            Vec::<String>::new(),
            "a cleaned job left its memory in the root"
        );
    }

    // a round's end sweeps the memory root on the filesystem it's given and no other: handed
    // one of the test's own, it empties the root there, and the filesystem over /dev/shm, which
    // stands where the machine's is, stays as empty as it started. a sweep that found its root
    // by /dev/shm itself would make one there, and outside a namespace that's the machine's.
    #[test]
    fn a_round_ends_sweeping_only_the_memory_it_was_given() {
        shikumi_testing::passes_with_memory(
            "store::tests::a_round_ends_sweeping_only_the_memory_it_was_given_inside",
            64 << 20,
        );
    }

    #[test]
    #[ignore = "run in a namespace of its own by a_round_ends_sweeping_only_the_memory_it_was_given"]
    fn a_round_ends_sweeping_only_the_memory_it_was_given_inside() {
        shikumi_testing::in_memory_of_its_own();
        use shikumi_state::memory::{Root, Work, place};
        let directory = tempfile::tempdir().unwrap();
        let own = directory.path().join("memory");
        std::fs::create_dir(&own).unwrap();
        shikumi_testing::mount_memory(&own, 4 << 30).unwrap();
        let root = Root::find_at(&own, shikumi_state::memory::Machine::host())
            .expect("the test's own memory filesystem holds a root");
        let round = directory.path().join("round-0");
        let state = shikumi_state::StateDir::in_state_home(&round.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let sessions = round.join("ws/.shikumi/roots/sessions");
        let placed = place(
            (Some(&root), root.building().unwrap()),
            &state,
            &sessions,
            |_| {},
        )
        .unwrap();
        assert!(
            matches!(placed.work, Work::InMemory { .. }),
            "the round's worktree wasn't put in the test's own memory"
        );
        drop(placed);
        let mut gathered = Gathered::default();
        block_on(end_round(
            &round,
            Ok(()),
            Ran::sweeping(&own),
            &mut gathered,
            None,
        ))
        .unwrap();
        let directories = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.file_type().unwrap().is_dir())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            directories(root.dir()),
            Vec::<String>::new(),
            "the round left its memory in the root it was given"
        );
        let shm: Vec<PathBuf> = std::fs::read_dir(shikumi_testing::MEMORY)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            shm,
            Vec::<PathBuf>::new(),
            "a round given its own memory root wrote under {}",
            shikumi_testing::MEMORY
        );
    }
}
