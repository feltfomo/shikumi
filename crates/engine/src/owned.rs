//! the owned sandbox as an executor: a unit's program runs in Shikumi's own sandbox, seeing
//! exactly what a daemon's Linux sandbox would show the action's derivation's builder, and its
//! output is addressed by content and added to the store. the output is asserted: no derivation
//! produced it, so it stays local until one confirms it.
//!
//! a unit runs in one of the build's slots, whose sandbox keeps its namespaces for the build. the
//! store directory a program sees is the slot's view, a host directory of the slot's own, with
//! only the closure of the unit's declared inputs bound into it, read-only, changed between runs by
//! the difference. the program writes its output there at the path the action's derivation would
//! give it, as a file or a directory, as it would under the daemon, and the output is taken out
//! into a run directory of its own once the program exits; the slot empties the view of anything
//! else before its next run.
//!
//! until the build's adder has added an output, a dependent binds it from the directory it was
//! written in, at the content-addressed path it's being added under; once the store has it, a
//! dependent that starts binds it from the store. [`Staging`] owns those directories. when a view
//! and a run directory go, and what bounds the run directories' bytes, is in
//! docs/explanation/architecture.md, under Execution.
//!
//! it also runs a fused pair's codegen unit with a [`Release`], and keeps the engine's jobserver.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use shikumi_action::{Action, OUTPUT, builder};
use shikumi_derivation::{
    Hashing, ReferenceScanner, References, Sha256, SourceAddress, StoreDerivation, StoreDir,
    StorePath,
};
use shikumi_sandbox::{Bind, Entries, Entry, Sandbox, Slot, Spec, Watch, WatchLimit};
use shikumi_trace::{Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::StoreTransport;
use tokio::sync::oneshot;

use crate::jobserver::{self, Jobserver};
use crate::warm::{WarmDir, WarmStore};
use crate::workdir::{Claim, WorkDir};
use crate::{Core, EngineError, blocking};

/// the device nodes a builder gets.
const DEVICES: [&str; 5] = ["null", "zero", "full", "random", "urandom"];

#[derive(Debug)]
pub(crate) struct Owned {
    sandbox: Sandbox,
    /// where each run's directory, slot view and jobserver is made.
    work: WorkDir,
    next: AtomicU64,
    /// what every run is given whatever its unit: the builder's `/etc` files and the devices.
    files: Vec<(PathBuf, Vec<u8>)>,
    devices: Vec<Bind>,
    /// where units' warm directories come from and go to.
    pub(crate) warm: WarmStore,
    /// a token per core the process may use.
    tokens: usize,
    /// the pool everything running on the engine shares, while anything does.
    pool: Mutex<Weak<Jobserver>>,
}

/// one unit as the owned sandbox runs it.
pub(crate) struct Running<'a> {
    pub(crate) unit: &'a UnitName,
    pub(crate) action: &'a Action,
    pub(crate) drv: &'a StoreDerivation,
    /// the warm directory the program keeps, bound at its fixed path, if it keeps one.
    pub(crate) warm: Option<&'a WarmDir>,
    /// the program's output path, the derivation's own.
    pub(crate) out: String,
    /// the program's whole environment.
    pub(crate) env: std::collections::BTreeMap<String, String>,
}

/// what a fused pair's codegen unit hands its metadata unit.
#[derive(Debug)]
pub(crate) enum Handoff {
    /// the released files, alone in a run directory of the metadata unit's own, under
    /// [`RELEASED`].
    Released { number: u64, dir: PathBuf },
    /// a file couldn't be copied out.
    Failed(String),
    /// the codegen unit runs, or was reused, without the metadata unit.
    Alone,
}

/// where in a released run directory the files wait, until the metadata unit names them after its
/// own output.
const RELEASED: &str = "released";

/// a running codegen unit's promise to its metadata unit: when its program writes `line`, `files`
/// inside its output are complete and stay as they are.
#[derive(Debug)]
pub(crate) struct Release {
    pub(crate) line: String,
    pub(crate) files: Vec<String>,
    pub(crate) to: oneshot::Sender<Handoff>,
}

/// an owned unit's output, addressed, and where its bytes are on disk until the adder streams
/// them to the store, so no output is ever whole in memory.
#[derive(Debug)]
pub(crate) struct Staged {
    pub(crate) address: SourceAddress,
    pub(crate) nar_hash: Sha256,
    pub(crate) nar_size: u64,
    /// the output as the program wrote it, in a run directory the staging keeps until the output
    /// is in the store.
    pub(crate) written: PathBuf,
}

impl Owned {
    /// the owned sandbox over the engine's work directory `work`, after removing what engines
    /// that have ended left there.
    pub(crate) fn new(
        sandbox: Sandbox,
        work: PathBuf,
        warm: WarmStore,
        tokens: usize,
    ) -> std::io::Result<Self> {
        let work = WorkDir::claim_in(&work)?;
        Ok(Self {
            sandbox,
            work,
            warm,
            tokens,
            pool: Mutex::new(Weak::new()),
            next: AtomicU64::new(0),
            files: builder::files()
                .into_iter()
                .map(|(target, contents)| (PathBuf::from(target), contents.into_bytes()))
                .collect(),
            devices: DEVICES
                .iter()
                .map(|device| {
                    let node = PathBuf::from(format!("/dev/{device}"));
                    Bind {
                        source: node.clone(),
                        target: node,
                        writable: true,
                    }
                })
                .collect(),
        })
    }
}

/// what a build lends each owned unit it runs: its run directories and its slots.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Lending<'a> {
    pub(crate) staging: &'a Staging,
    pub(crate) slots: &'a Slots,
}

/// a build's slots that no unit holds now. a slot is made when a unit finds none free, so a build
/// never has more than its engine's build slots, and every one goes with the build.
#[derive(Debug, Default)]
pub(crate) struct Slots {
    free: Mutex<Vec<Lent>>,
    /// the first inotify limit a run in any of them said it ran into.
    unwatched: std::sync::OnceLock<WatchLimit>,
}

/// a slot's sandbox and its store view, the host directory bound as the store's directory in every
/// run it makes, which goes with it, and the engine's claim on its work directory, held until the
/// view is gone.
#[derive(Debug)]
pub(crate) struct Lent {
    /// only ever taken by the drop.
    slot: Option<Slot>,
    view: PathBuf,
    claim: Arc<Claim>,
    handed: Handed,
}

/// what a slot's next entries are the difference from: the closure its runs were last handed,
/// where each staged path of it was bound from, and how many runs took entries. a slot whose run
/// failed goes with its lent slot, so this is only ever what the slot has.
#[derive(Debug, Default)]
struct Handed {
    closure: Arc<BTreeSet<StorePath>>,
    staged: HashMap<StorePath, PathBuf>,
    runs: u64,
}

impl Handed {
    /// the entries that make `closure`, bound from `sources`, of what the slot has. a run whose
    /// closure is the last one's compares nothing. a path bound from another place than before,
    /// as one the store has taken since, goes and comes again.
    fn entries(&self, closure: &Arc<BTreeSet<StorePath>>, sources: &OnDisk) -> Entries {
        let (mut removed, mut added): (Vec<&StorePath>, Vec<&StorePath>) = (Vec::new(), Vec::new());
        if !Arc::ptr_eq(&self.closure, closure) {
            removed.extend(self.closure.difference(closure));
            added.extend(closure.difference(&self.closure));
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
            .filter(|path| self.closure.contains(*path) && closure.contains(*path));
        for path in moved {
            removed.push(path);
            added.push(path);
        }
        Entries {
            within: PathBuf::from(sources.dir.as_str()),
            after: self.runs,
            removed: removed
                .into_iter()
                .map(|path| OsString::from(path.base_name()))
                .collect(),
            added: added
                .into_iter()
                .map(|path| Entry {
                    name: OsString::from(path.base_name()),
                    source: sources.of(path),
                })
                .collect(),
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
        // the view goes only once the slot's processes have: a program still running writes it,
        // which would keep its removal from finishing, or would write into it as it goes.
        let (slot, view, claim) = (self.slot.take(), self.view.clone(), self.claim.clone());
        shikumi_sandbox::after_drop(move || {
            if let Some(slot) = slot {
                slot.end();
            }
            let _ = shikumi_tree::remove_tree(&view);
            drop(claim);
        });
    }
}

impl Slots {
    /// a free slot, or a new one with a view of its own in `owned`'s work directory.
    async fn take(&self, owned: &Owned, store: &str) -> Result<Lent, EngineError> {
        if let Some(lent) = self.free.lock().expect("no panic holds the slots").pop() {
            return Ok(lent);
        }
        let view = owned.work.view(owned.next.fetch_add(1, Ordering::Relaxed));
        tokio::fs::create_dir_all(&view)
            .await
            .map_err(|source| EngineError::Io {
                path: view.clone(),
                source,
            })?;
        Ok(Lent {
            slot: Some(owned.sandbox.slot(vec![PathBuf::from(store)])),
            view,
            claim: owned.work.claim(),
            handed: Handed::default(),
        })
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

/// the run directories of one build's owned units, and the outputs in them that dependents bind.
/// a directory goes once its output is in the store and no unit holding a slot leases it, or at
/// once when its unit fails; whatever's left when the build is dropped goes with it. a unit leases
/// the inputs still staged once it holds its slot, and binds the rest from the store, so a
/// directory is never kept for a reader that hasn't got one.
#[derive(Debug, Default)]
pub(crate) struct Staging {
    state: Mutex<StagingState>,
    /// the claim on the work directory the run directories are in, held by their removal when
    /// the staging is dropped, so the engine's directory goes after them.
    claim: Option<Arc<Claim>>,
}

#[derive(Debug, Default)]
struct StagingState {
    /// every run directory not yet removed, by the run's number.
    runs: HashMap<u64, Run>,
    /// the run each staged output was written by.
    outputs: HashMap<StorePath, u64>,
}

#[derive(Debug)]
struct Run {
    dir: PathBuf,
    /// the output staged from it and where it is inside `dir`, once the program wrote one and it
    /// was addressed; [`StagingState::outputs`] names this run for that path for as long.
    staged: Option<(StorePath, PathBuf)>,
    /// units binding the output now.
    leases: usize,
    added: bool,
}

impl Run {
    fn needed(&self) -> bool {
        !self.added || self.leases > 0
    }
}

/// what staging a run's output did.
#[derive(Debug, PartialEq, Eq)]
enum Stage {
    /// it's the build's copy of those bytes.
    New,
    /// another run staged the same bytes first: `kept` is that run's output, and `retired` this
    /// run's directory, to be removed.
    Same {
        kept: PathBuf,
        retired: Option<PathBuf>,
    },
}

/// the staged outputs one run binds, given back when it ends.
#[derive(Debug, Default)]
pub(crate) struct Lease {
    runs: Vec<u64>,
}

/// where outputs' bytes are on disk: a staged output's in its run directory, every other's in the
/// store.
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

impl Staging {
    /// the run directories of a build on `owned`, or of one that runs nothing in the owned sandbox.
    pub(crate) fn new(owned: Option<&Owned>) -> Self {
        Self {
            state: Mutex::default(),
            claim: owned.map(|owned| owned.work.claim()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StagingState> {
        self.state.lock().expect("no panic holds the staging")
    }

    fn begin(&self, number: u64, dir: PathBuf) {
        self.lock().runs.insert(
            number,
            Run {
                dir,
                staged: None,
                leases: 0,
                added: false,
            },
        );
    }

    /// where each of `paths` is on disk now, in the store `dir` unless it's staged. a unit's
    /// inputs are held by its own lease while it runs, so their directories stay while it reads
    /// them.
    pub(crate) fn located<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a StorePath>,
        dir: &StoreDir,
    ) -> OnDisk {
        let state = self.lock();
        let staged = paths
            .into_iter()
            .filter_map(|path| Some((path.clone(), state.staged_at(path)?.1.clone())))
            .collect();
        OnDisk {
            staged,
            dir: dir.clone(),
        }
    }

    /// leases whichever of `paths` are staged until the lease is given back, and says where each
    /// of them is: a unit that holds its slot leases its inputs, and its run the closure it binds.
    /// what isn't staged is read from the store.
    pub(crate) fn lease<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a StorePath>,
        dir: &StoreDir,
    ) -> (OnDisk, Lease) {
        let mut state = self.lock();
        let mut staged = HashMap::new();
        let mut lease = Lease::default();
        for path in paths {
            let Some((number, output)) = state
                .staged_at(path)
                .map(|(number, output)| (number, output.clone()))
            else {
                continue;
            };
            state
                .runs
                .get_mut(&number)
                .expect("a staged output's run is kept")
                .leases += 1;
            lease.runs.push(number);
            staged.insert(path.clone(), output);
        }
        let on_disk = OnDisk {
            staged,
            dir: dir.clone(),
        };
        (on_disk, lease)
    }

    /// gives a lease back, and returns the directories nothing needs any more.
    pub(crate) fn release(&self, lease: Lease) -> Vec<PathBuf> {
        let mut state = self.lock();
        let mut retired = Vec::new();
        for number in lease.runs {
            let run = state.runs.get_mut(&number).expect("a leased run is kept");
            run.leases -= 1;
            if !run.needed() {
                retired.extend(state.retire(number));
            }
        }
        retired
    }

    /// stages a run's output for the units that read it to bind until the store has it. an output
    /// another run of the build already staged has the same bytes, so dependents bind that one,
    /// and this run's directory is returned to be removed, with where the kept output is.
    fn stage(&self, number: u64, path: StorePath, output: PathBuf) -> Stage {
        let mut state = self.lock();
        if let Some((_, kept)) = state.staged_at(&path) {
            let kept = kept.clone();
            return Stage::Same {
                kept,
                retired: state.retire(number),
            };
        }
        let run = state
            .runs
            .get_mut(&number)
            .expect("a run is begun before it's staged");
        run.staged = Some((path.clone(), output));
        state.outputs.insert(path, number);
        Stage::New
    }

    /// marks outputs as in the store, and returns the directories nothing needs any more.
    pub(crate) fn added<'a>(&self, paths: impl IntoIterator<Item = &'a StorePath>) -> Vec<PathBuf> {
        let mut state = self.lock();
        let mut retired = Vec::new();
        for path in paths {
            let Some(&number) = state.outputs.get(path) else {
                continue;
            };
            let run = state
                .runs
                .get_mut(&number)
                .expect("a staged output's run is kept");
            run.added = true;
            if !run.needed() {
                retired.extend(state.retire(number));
            }
        }
        retired
    }

    /// a run that failed: nothing was staged from it, so its directory goes now.
    fn abandon(&self, number: u64) -> Vec<PathBuf> {
        self.lock().retire(number).into_iter().collect()
    }
}

impl StagingState {
    /// the run `path` is staged from, and where its output is.
    fn staged_at(&self, path: &StorePath) -> Option<(u64, &PathBuf)> {
        let number = *self.outputs.get(path)?;
        let (_, output) = self.runs.get(&number)?.staged.as_ref()?;
        Some((number, output))
    }

    fn retire(&mut self, number: u64) -> Option<PathBuf> {
        let run = self.runs.remove(&number)?;
        if let Some((path, _)) = run.staged {
            self.outputs.remove(&path);
        }
        Some(run.dir)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let state = self.state.get_mut().expect("no panic holds the staging");
        let dirs: Vec<PathBuf> = state.runs.drain().map(|(_, run)| run.dir).collect();
        // only a build that failed or was dropped leaves directories behind.
        if !dirs.is_empty() {
            let claim = self.claim.take();
            shikumi_sandbox::after_drop(move || {
                remove_dirs(&dirs);
                drop(claim);
            });
        }
    }
}

/// removes run directories and slot views, which hold only what their programs wrote, however
/// they left it: one left behind by a failure here is scratch, never anything a later build reads.
fn remove_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = shikumi_tree::remove_tree(dir);
    }
}

/// removes directories on the blocking pool, off the runtime's workers: every path that finishes
/// normally awaits its removals this way, and only a drop leaves them to run on their own.
pub(crate) async fn retire(dirs: Vec<PathBuf>) {
    if !dirs.is_empty() {
        blocking(move || remove_dirs(&dirs)).await;
    }
}

impl Owned {
    /// the engine's pool of a token per core. builds and confirmations running at once share one,
    /// so together they stay within the machine's cores; the first to need it makes it, and it
    /// goes once the last lets it go.
    pub(crate) fn pool(&self) -> Result<Arc<Jobserver>, EngineError> {
        let mut shared = self.pool.lock().expect("no panic holds the engine's pool");
        if let Some(pool) = shared.upgrade() {
            return Ok(pool);
        }
        let path = self
            .work
            .jobserver(self.next.fetch_add(1, Ordering::Relaxed));
        let pool = Arc::new(
            Jobserver::new(&path, self.tokens)
                .map_err(|source| EngineError::Io { path, source })?,
        );
        *shared = Arc::downgrade(&pool);
        Ok(pool)
    }

    /// copies `files` out of a running unit's output, `output` in the slot's `view`, into a new
    /// run directory, for its metadata unit. the process goes on while the copy runs; what keeps
    /// the copy whole is the program's promise, a pair's, never to write the files again once it
    /// has said its line, which the Rust builder keeps (its `copy_outputs`). the program can still
    /// change the output under the copy, so it's copied without following a link on the way, and
    /// a file that isn't a regular file is refused: the metadata unit gets nothing its inputs
    /// don't give it.
    async fn hand(
        &self,
        staging: &Staging,
        (view, output): (&std::path::Path, &str),
        files: &[String],
    ) -> Handoff {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let dir = self.work.run_dir(number);
        staging.begin(number, dir.clone());
        for file in files {
            let relative = std::path::Path::new(output).join(file);
            let to = dir.join(RELEASED).join(file);
            let from = view.to_owned();
            let copied = blocking(move || {
                let parent = to.parent().expect("a released file is under its directory");
                std::fs::create_dir_all(parent)?;
                shikumi_tree::copy_out(&from, &relative, &to)
            })
            .await;
            if let Err(error) = copied {
                retire(staging.abandon(number)).await;
                return Handoff::Failed(format!(
                    "copying {}: {error}",
                    view.join(output).join(file).display()
                ));
            }
        }
        Handoff::Released { number, dir }
    }
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// runs a unit's action in the owned sandbox and addresses its output, staging it for the
    /// units that read it directly. with a `release`, it also hands the released file over as
    /// soon as the program says it's written.
    pub(crate) async fn run_owned(
        &self,
        owned: &Owned,
        lent: Lending<'_>,
        running: Running<'_>,
        release: Option<Release>,
        jobserver: &Jobserver,
        trace: &Trace,
    ) -> Result<Staged, EngineError> {
        let Running {
            unit,
            action,
            drv,
            warm,
            out,
            env,
        } = running;
        let Lending { staging, slots } = lent;
        let dir = &self.dir;
        let path = drv
            .output(OUTPUT)
            .expect("an action's derivation has its one output")
            .clone();
        let closure = self
            .closures
            .of(self.store.as_ref(), action.inputs(), trace, unit)
            .await?;
        let number = owned.next.fetch_add(1, Ordering::Relaxed);
        let run_dir = owned.work.run_dir(number);
        staging.begin(number, run_dir.clone());
        tokio::fs::create_dir_all(&run_dir)
            .await
            .map_err(|source| EngineError::Io {
                path: run_dir.clone(),
                source,
            })?;
        let mut lent = match slots.take(owned, dir.as_str()).await {
            Ok(lent) => lent,
            Err(error) => {
                retire(staging.abandon(number)).await;
                return Err(error);
            }
        };
        let (sources, lease) = staging.lease(closure.iter(), dir);
        let entries = lent.handed.entries(&closure, &sources);
        let mut binds = Vec::with_capacity(owned.devices.len() + 3);
        binds.push(Bind {
            source: lent.view.clone(),
            target: PathBuf::from(dir.as_str()),
            writable: true,
        });
        binds.extend(owned.devices.iter().cloned());
        binds.push(Bind {
            source: jobserver.path().to_owned(),
            target: PathBuf::from(jobserver::IN_SANDBOX),
            writable: true,
        });
        // the warm directory is the run's own, so the program may write it as it likes; it's
        // under the working directory, which the sandbox makes before binding into it.
        if let Some(warm) = warm {
            binds.push(Bind {
                source: warm.session(),
                target: warm.warm.at.clone(),
                writable: true,
            });
        }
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
            files: owned.files.clone(),
            dirs: vec![PathBuf::from(builder::BUILD_DIR)],
            cwd: PathBuf::from(builder::BUILD_DIR),
            hostname: builder::HOSTNAME.to_owned(),
            uid: builder::UID,
            gid: builder::GID,
        };
        // where it's kept once the program has exited.
        let written = run_dir.join(path.base_name());
        // the program holds a token for as long as it runs, as each of its extra threads does.
        let token = jobserver.take().await.map_err(|source| EngineError::Io {
            path: jobserver.path().to_owned(),
            source,
        })?;
        let view = lent.view.clone();
        let ran = match release {
            None => lent.slot().run(spec, None).await,
            Some(Release { line, files, to }) => {
                let (seen, said) = oneshot::channel();
                let watch = Watch {
                    line: line.into_bytes(),
                    seen,
                };
                let from = (view.as_path(), path.base_name());
                let handing = async move {
                    // a program that ends without its line drops the watch; the release is kept
                    // to say why, once the run's end says it.
                    if said.await.is_ok() {
                        let _ = to.send(owned.hand(staging, from, &files).await);
                        None
                    } else {
                        Some(to)
                    }
                };
                let (ran, unsent) = tokio::join!(lent.slot().run(spec, Some(watch)), handing);
                if let Some(to) = unsent {
                    let why = match &ran {
                        Ok(ran) if ran.exit.success() => {
                            "its program finished without saying its metadata was written"
                                .to_owned()
                        }
                        Ok(ran) => format!(
                            "its program ended with {}:\n{}",
                            ran.exit,
                            String::from_utf8_lossy(&ran.log)
                        ),
                        Err(error) => error.to_string(),
                    };
                    let _ = to.send(Handoff::Failed(why));
                }
                ran
            }
        };
        drop(token);
        // a slot whose run couldn't set up, or ended any other way than its program's, has ended,
        // and goes; one whose program failed is lent again.
        let ran = match ran {
            Ok(ran) => {
                if let Some(limit) = ran.unwatched {
                    let _ = slots.unwatched.set(limit);
                }
                let (from, to) = (view.clone(), written.clone());
                let name = path.base_name().to_owned();
                let taken = blocking(move || {
                    shikumi_tree::take_out(&from, std::ffi::OsStr::new(&name), &to)
                })
                .await;
                // a program that wrote no output fails when its output is read, as its own.
                match taken {
                    Err(source) if source.kind() != std::io::ErrorKind::NotFound => {
                        Err(EngineError::Io {
                            path: view.join(path.base_name()),
                            source,
                        })
                    }
                    _ => {
                        lent.handed = Handed {
                            closure: Arc::clone(&closure),
                            staged: sources.staged,
                            runs: lent.handed.runs + 1,
                        };
                        slots.give_back(lent);
                        Ok(ran)
                    }
                }
            }
            Err(error) => Err(error.into()),
        };
        retire(staging.release(lease)).await;
        let staged = match ran {
            Ok(ran) => {
                let t = ran.times;
                // the slot's setup on this side, working out the binds and emptying its view,
                // and then in its process, either side of the process taking the run.
                trace.record(Step::SandboxSetup, Some(unit), t.prepare_ns, t.spawn_ns);
                trace.record(Step::ProcessStart, Some(unit), t.spawn_ns, t.setup_start_ns);
                trace.record(
                    Step::SandboxSetup,
                    Some(unit),
                    t.setup_start_ns,
                    t.setup_end_ns,
                );
                trace.record(action.work().step(), Some(unit), t.setup_end_ns, t.exit_ns);
                if ran.exit.success() {
                    self.address(unit, written.clone(), path, &closure, trace)
                        .await
                } else {
                    Err(EngineError::Unit {
                        unit: unit.to_string(),
                        detail: format!(
                            "its program ended with {} in the owned sandbox:\n{}",
                            ran.exit,
                            String::from_utf8_lossy(&ran.log)
                        ),
                    })
                }
            }
            Err(error) => Err(error),
        };
        match staged {
            Ok(staged) => Ok(stage(staging, number, staged).await),
            Err(error) => {
                retire(staging.abandon(number)).await;
                Err(error)
            }
        }
    }

    /// the environment a program runs with in the owned sandbox. the jobserver is the one thing a
    /// program here is told that a daemon's builder isn't: which tokens its threads count against.
    /// it changes how fast a program runs, never what it writes.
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
    ) -> Result<Staged, EngineError> {
        let Running {
            unit, action, drv, ..
        } = running;
        let path = drv
            .output(OUTPUT)
            .expect("an action's derivation has its one output")
            .clone();
        let written = dir.join(path.base_name());
        let adopted = async {
            tokio::fs::rename(dir.join(RELEASED), &written)
                .await
                .map_err(|source| EngineError::Io {
                    path: written.clone(),
                    source,
                })?;
            let closure = self
                .closures
                .of(self.store.as_ref(), action.inputs(), trace, unit)
                .await?;
            self.address(unit, written.clone(), path, &closure, trace)
                .await
        };
        match adopted.await {
            Ok(staged) => Ok(stage(staging, number, staged).await),
            Err(error) => {
                retire(staging.abandon(number)).await;
                Err(error)
            }
        }
    }

    /// addresses the output a program wrote at `written`, the derivation's output `path`, on the
    /// blocking pool, where its NAR is read through a buffer and hashed and scanned as it goes.
    async fn address(
        &self,
        unit: &UnitName,
        written: PathBuf,
        path: StorePath,
        closure: &Arc<BTreeSet<StorePath>>,
        trace: &Trace,
    ) -> Result<Staged, EngineError> {
        let start = monotonic_ns();
        let addressed = {
            // the closure is shared, not copied: a unit's reaches thousands of paths.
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
        trace.record(Step::OutputAdd, Some(unit), start, monotonic_ns());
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

/// hashes and scans a NAR as it streams by, in chunks of [`shikumi_parallel::POOL_FROM`], the
/// size that repays waking the pool: each full chunk is hashed and scanned side by side, and only
/// the last, shorter one has its two passes run one after the other. the reading gathers the
/// chunks itself because the NAR's writer hands it pieces of whatever size its copy loop reads,
/// and a `BufWriter` in between flushes short of its capacity whenever the next piece doesn't
/// fit, which sent a share of every large output down the serial path.
///
/// one stream's SHA-256 is one core's work, and it's the longest step of a large output, so
/// nothing else waits behind it: from the first full chunk on, the passes run on a thread of
/// their own while this one reads the next chunk. an output shorter than a chunk, as most are,
/// starts no thread.
struct Reading<'scope, 'env, H, S> {
    scope: &'scope std::thread::Scope<'scope, 'env>,
    /// what the passes' thread is started from.
    thread: fn() -> std::thread::Builder,
    chunk: Vec<u8>,
    passes: Passes<'scope, H, S>,
}

/// where a reading's chunks are hashed and scanned.
enum Passes<'scope, H, S> {
    /// on the reading's own thread, while no chunk has filled.
    Here(H, S),
    Ahead(Ahead<'scope, H, S>),
}

/// a reading's passes on their own thread, and the chunks going round between the two: one being
/// filled, one waiting and one being passed, so the reading holds [`CHUNKS`] of them whatever the
/// output's size.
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
    /// its first chunk: a thread that can't start leaves them with the reading.
    fn start<'env>(
        scope: &'scope std::thread::Scope<'scope, 'env>,
        thread: std::thread::Builder,
    ) -> std::io::Result<(Self, Sides<H, S>)> {
        let (sides, taken) = std::sync::mpsc::sync_channel::<(H, S)>(1);
        let (filled, to_pass) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        let (give_back, passed) = std::sync::mpsc::channel();
        let passing = thread.spawn_scoped(scope, move || {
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

    /// an empty chunk to fill: a new one while fewer than [`CHUNKS`] are made, or else the next
    /// the thread gives back, waiting for it.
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
        scope: &'scope std::thread::Scope<'scope, 'env>,
        thread: fn() -> std::thread::Builder,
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
    thread: fn() -> std::thread::Builder,
    hashing: H,
    scanner: S,
) -> std::io::Result<(H, S)> {
    std::thread::scope(|scope| {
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
    closure: &BTreeSet<StorePath>,
) -> std::io::Result<Read> {
    let (hashing, scanner) = read_through(
        written,
        || std::thread::Builder::new().name("shikumi-output".to_owned()),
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
/// this run's directory goes, and the adder reads the bytes from the one kept.
async fn stage(staging: &Staging, number: u64, mut staged: Staged) -> Staged {
    let path = staged.address.path().clone();
    if let Stage::Same { kept, retired } = staging.stage(number, path, staged.written.clone()) {
        staged.written = kept;
        retire(retired.into_iter().collect()).await;
    }
    staged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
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
        let all = handed.entries(&first, &on_disk(&[("b", "/run/0/b")]));
        assert_eq!((all.after, all.removed.len()), (0, 0));
        assert_eq!(added(&all), ["a", "b", "c"]);
        assert_eq!(all.added[1].source, PathBuf::from("/run/0/b"));
        handed = Handed {
            closure: Arc::clone(&first),
            staged: on_disk(&[("b", "/run/0/b")]).staged,
            runs: 1,
        };
        let same = handed.entries(&first, &on_disk(&[("b", "/run/0/b")]));
        assert!(same.removed.is_empty() && same.added.is_empty() && same.after == 1);
        // `b` is in the store now, `a` went and `d` came.
        let next = closure(&["b", "c", "d"]);
        let changed = handed.entries(&next, &on_disk(&[]));
        assert_eq!(names(&changed.removed), ["a", "b"]);
        assert_eq!(added(&changed), ["d", "b"]);
        assert_eq!(
            changed.added[1].source,
            PathBuf::from(dir.display(&path("b")))
        );
        assert_eq!(changed.within, PathBuf::from(dir.as_str()));
    }

    // an output's directory is kept for the units running with it, never for a reader that hasn't
    // started: one that starts after the store has the output binds it from there. a leased
    // output added meanwhile stays until the last lease on it is given back.
    #[test]
    fn an_added_output_stays_only_while_a_running_unit_leases_it() {
        let staging = Staging::default();
        let (a, b) = (path("a"), path("b"));
        staging.begin(0, PathBuf::from("/run/0"));
        staging.begin(1, PathBuf::from("/run/1"));
        assert_eq!(
            staging.stage(0, a.clone(), PathBuf::from("/run/0/a")),
            Stage::New
        );
        assert_eq!(
            staging.stage(1, b.clone(), PathBuf::from("/run/1/b")),
            Stage::New
        );
        let dir = StoreDir::default();
        let (_, reading) = staging.lease([&a], &dir);
        let (sources, lease) = staging.lease([&a], &dir);
        assert_eq!(sources.of(&a), PathBuf::from("/run/0/a"));
        // b's readers haven't started, so it goes once it's added; a's reader is running.
        assert_eq!(staging.added([&a, &b]), vec![PathBuf::from("/run/1")]);
        assert!(staging.release(lease).is_empty());
        assert_eq!(staging.release(reading), vec![PathBuf::from("/run/0")]);
        // a reader that starts now finds nothing staged, and binds both from the store.
        let (located, later) = staging.lease([&a, &b], &dir);
        assert_eq!(located.of(&a), PathBuf::from(dir.display(&a)));
        assert!(later.runs.is_empty());
        assert!(staging.release(later).is_empty());
    }

    /// what [`survivor_probe`] does, when the test below runs this test binary as a slot's program:
    /// where it is, so it can exec itself again.
    const PROBE: &str = "SHIKUMI_ENGINE_SURVIVOR";

    // a slot's view goes when the slot does, and a program still writing it would leave it behind,
    // or have it removed from under it: the view goes only once nothing of the slot's runs is left.
    // the program here clears the death signal it was started with and writes its view until it's
    // killed, so nothing ends it but its slot's end.
    #[test]
    fn a_slot_s_view_goes_only_once_its_programs_have() {
        let directory = tempfile::tempdir().unwrap();
        let (root, view) = (directory.path().join("root"), directory.path().join("view"));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&view).unwrap();
        let marker = format!("shikumi-engine-survivor-{}", std::process::id());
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
                bind(&view, "/view", true),
                bind(std::path::Path::new("/dev/null"), "/dev/null", true),
            ],
            entries: None,
            files: Vec::new(),
            dirs: vec![PathBuf::from("/build")],
            cwd: PathBuf::from("/build"),
            hostname: "localhost".to_owned(),
            uid: 1000,
            gid: 100,
        };
        let work = WorkDir::claim_in(&directory.path().join("work")).unwrap();
        let lent = Lent {
            slot: Some(Sandbox::new(root).slot(vec![PathBuf::from("/view")])),
            view: view.clone(),
            claim: work.claim(),
            handed: Handed::default(),
        };
        let ready = view.join("ready");
        shikumi_testing::runtime().block_on(async {
            {
                let run = async move {
                    let mut lent = lent;
                    lent.slot().run(spec, None).await
                };
                tokio::pin!(run);
                let started = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    shikumi_testing::while_running(run, || ready.exists()),
                )
                .await;
                assert!(started.is_ok(), "the probe never started writing its view");
            }
        });
        // the run and its slot are dropped; the view goes on the blocking pool, which the
        // runtime's end waited for.
        let ended = shikumi_testing::within(std::time::Duration::from_secs(10), || {
            !view.exists() && shikumi_testing::running(&marker).is_empty()
        });
        let left = shikumi_testing::running(&marker);
        for pid in &left {
            // SAFETY: kill sends a signal; the pid is a process this test's slot started.
            unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
        }
        let stayed = view.exists();
        if stayed {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let _ = shikumi_tree::remove_tree(&view);
        }
        assert!(
            ended,
            "the slot's view or its programs outlived it: view stayed {stayed}, processes {left:?}"
        );
    }

    /// a program that outlives its slot if it can: it execs itself so the thread it runs on, which
    /// has no death signal, is its process's own, then writes its view until it's killed.
    #[test]
    #[ignore = "run by a_slot_s_view_goes_only_once_its_programs_have inside a slot"]
    fn survivor_probe() {
        let Some(exe) = std::env::var_os(PROBE) else {
            return;
        };
        shikumi_testing::exec_again(&exe);
        std::fs::write("/view/ready", "").unwrap();
        let mut written = 0u64;
        loop {
            let _ = std::fs::create_dir_all(format!("/view/alive-{}/below", written % 64));
            written += 1;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// one side of a reading. each piece large enough for the pool waits for the other side to
    /// reach its own, so run one after the other, the first waits in vain; a smaller piece runs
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
            let read = read_output(&written, &own, &closure).unwrap();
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
    // send its chunks: the reading has to stop there, not wait for a chunk to come back, and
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
                std::thread::Builder::new,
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
        let (hashing, scanner) =
            read_through(&written, std::thread::Builder::new, hashing, scanner).unwrap();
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
            std::thread::Builder::new,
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
        let unstartable = || std::thread::Builder::new().stack_size(1 << 60);
        let error = read_through(&written, unstartable, std::io::sink(), std::io::sink())
            .expect_err("a reading with no thread to pass its chunks finished");
        assert!(
            error.raw_os_error().is_some(),
            "the reading failed with something else than the thread's start: {error}"
        );
    }
}
