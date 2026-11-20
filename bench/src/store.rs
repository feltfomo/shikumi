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
use crate::measure::machine_cpu;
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
/// the user's memory root, then deletes everything they added, once the job's records are
/// written. the memory goes here because the job's last owners have run, so no owner is due to
/// sweep it, and a job that left it would leave it on the machine.
pub(crate) async fn clean(tree: &Path, added: Vec<String>) -> Result<(), String> {
    let removed = tree.to_owned();
    tokio::task::spawn_blocking(move || shikumi_tree::remove_tree(&removed))
        .await
        .expect("removing a tree doesn't panic")
        .map_err(|e| format!("removing {}: {e}", tree.display()))?;
    free(tree, added).await
}

/// keeps `tree`, a job that failed on what a build did, as `<tree>-kept`, and returns where. its
/// worktrees' links go first, so nothing in it stays rooted and what its builds added is still
/// deleted. each of `states`' databases is copied into it before it moves, since a state can live
/// in the memory root, which goes once the tree is no longer where its builds worked.
async fn keep(tree: &Path, worktrees: &[PathBuf], states: &[PathBuf]) -> Result<PathBuf, String> {
    let (tree, worktrees, states) = (tree.to_owned(), worktrees.to_vec(), states.to_vec());
    tokio::task::spawn_blocking(move || {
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
    .expect("keeping a tree doesn't panic")
}

/// what [`clean`] does once `tree` is gone from where its builds worked: what they put in the
/// memory root goes, and so does what they added to the store.
async fn free(tree: &Path, added: Vec<String>) -> Result<(), String> {
    let left = tokio::task::spawn_blocking(shikumi_engine::sweep_memory)
        .await
        .expect("sweeping the memory root doesn't panic");
    if !left.is_empty() {
        return Err(format!(
            "removing what {} left in the memory root: {}",
            tree.display(),
            left.join("; ")
        ));
    }
    delete_added(added).await
}

/// what a job has started so far, which it notes as it goes so that however it ends,
/// [`end_job`] knows what to clean: the worktrees its Shikumi builds ran in, the traces those
/// builds were told to write, and what it has gathered of what they added.
#[derive(Debug, Default)]
pub(crate) struct Ran {
    pub(crate) worktrees: Vec<PathBuf>,
    pub(crate) traces: Vec<PathBuf>,
    pub(crate) added: Vec<String>,
    /// set when the job failed on what a build did, such as a record its checks refused: its
    /// state directories, whose databases are copied out as [`end_job`] keeps the tree.
    pub(crate) kept: Option<Vec<PathBuf>>,
}

/// ends a job whose builds worked in `tree`, however it went, as [`clean`] does. a job that
/// succeeded gathered everything its builds added. one that failed cleans what [`left_by`] finds,
/// then fails with its own error, beside any the clean ran into. one whose `ran` says to keep its
/// tree keeps it beside where it was, as [`keep`] does, and says where.
pub(crate) async fn end_job<T>(
    tree: &Path,
    outcome: Result<T, String>,
    mut ran: Ran,
) -> Result<T, String> {
    let error = match outcome {
        Ok(value) => {
            clean(tree, ran.added).await?;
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
                error = format!("{error}; its round is kept at {}", at.display());
                free(tree, added).await
            }
            Err(problem) => {
                problems.push(problem);
                clean(tree, added).await
            }
        },
        None => clean(tree, added).await,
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
    } = ran;
    let mut problems = Vec::new();
    for worktree in &worktrees {
        let generations = Generations::for_worktree(worktree, NonZeroUsize::MIN);
        match tokio::fs::try_exists(generations.dir()).await {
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
        match tokio::fs::try_exists(trace).await {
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
    tokio::task::spawn_blocking(move || {
        let there: Vec<String> = added
            .into_iter()
            .filter(|name| Path::new(name).exists())
            .collect();
        match there.is_empty() {
            true => Ok(()),
            false => delete_named(&there),
        }
    })
    .await
    .expect("deleting store paths doesn't panic")
}

/// one `nix store delete --skip-live` naming `names`, absolute store paths, on its standard input.
/// a named path that's still live is skipped, not an error, so a failure is the call's own.
fn delete_named(names: &[String]) -> Result<(), String> {
    use std::io::Write as _;
    let mut child = Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "store",
            "delete",
            "--skip-live",
            "--stdin",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("running nix store delete: {e}"))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let names: String = names.iter().map(|name| format!("{name}\n")).collect();
    let written = stdin.write_all(names.as_bytes());
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|e| format!("waiting for nix store delete: {e}"))?;
    written.map_err(|e| format!("naming the candidates to nix store delete: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "nix store delete --skip-live failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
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
        let machine = machine_cpu().map_err(|e| e.to_string())?;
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
        let machine = machine_cpu().map_err(|e| e.to_string())?.since(machine);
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
            cpu: Cpu::Machine { machine },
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
            pending: None,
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
            kept: None,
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
        use shikumi_state::memory::{Root, place};
        let directory = tempfile::tempdir().unwrap();
        let job = directory.path().join("round-0");
        let root = Root::find().expect("the namespace mounts a memory filesystem");
        let state = shikumi_state::StateDir::in_state_home(&job.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let worktree = job.join("ws");
        let sessions = worktree.join(".shikumi/roots/sessions");
        drop(place(Some((&root, root.building().unwrap())), &state, &sessions).unwrap());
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
                    added: Vec::new(),
                    kept: None,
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
                    added: Vec::new(),
                    kept: Some(vec![state]),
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

    // a job's clean leaves nothing of its tree in the user's memory root: the worktree and state
    // directory its builds placed there serve nothing once the tree is gone, and no later owner
    // is due to sweep them.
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
        use shikumi_state::memory::{Root, Work, place};
        let directory = tempfile::tempdir().unwrap();
        let job = directory.path().join("round-0");
        let root = Root::find().expect("the namespace mounts a memory filesystem");
        let state = shikumi_state::StateDir::in_state_home(&job.join("state"));
        std::fs::create_dir_all(state.root()).unwrap();
        let sessions = job.join("ws/.shikumi/roots/sessions");
        let placed = place(Some((&root, root.building().unwrap())), &state, &sessions).unwrap();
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
            .block_on(clean(&job, Vec::new()))
            .unwrap();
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
}
