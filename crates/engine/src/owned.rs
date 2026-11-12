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
//! written in, at the content-addressed path it's being added under. [`Staging`] owns those
//! directories. when a view and a run directory go is in docs/explanation/architecture.md, under
//! Execution.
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
use shikumi_sandbox::{Bind, Sandbox, Slot, Spec, Watch};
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
    /// how many units read its output directly.
    pub(crate) dependents: usize,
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
            let _ = shikumi_sandbox::remove_tree(&view);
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
        })
    }

    fn give_back(&self, lent: Lent) {
        self.free
            .lock()
            .expect("no panic holds the slots")
            .push(lent);
    }
}

/// the run directories of one build's owned units, and the outputs in them that dependents bind.
/// a directory goes once its output is in the store, every unit that reads it directly has
/// started, and no unit binds it any more, or at once when its unit fails; whatever's left when
/// the build is dropped goes with it. a unit leases its inputs as it starts, so one never finds
/// an input's directory gone and has to bind the output from the store instead.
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
    /// the output inside it, once the program wrote one.
    output: Option<PathBuf>,
    /// units binding the output now.
    leases: usize,
    /// units reading the output directly that haven't started yet.
    waiting: usize,
    added: bool,
}

impl Run {
    fn needed(&self) -> bool {
        !self.added || self.leases > 0 || self.waiting > 0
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
                output: None,
                leases: 0,
                waiting: 0,
                added: false,
            },
        );
    }

    /// a unit starting with `inputs`: it leases those that are staged until it ends, and no
    /// longer counts as waiting for them.
    pub(crate) fn start(&self, inputs: &[StorePath]) -> Lease {
        let mut state = self.lock();
        let StagingState { runs, outputs } = &mut *state;
        let mut lease = Lease::default();
        for input in inputs {
            if let Some(&number) = outputs.get(input) {
                let run = runs
                    .get_mut(&number)
                    .expect("a staged output's run is kept");
                // a reader that wasn't counted is one whose input was reused, with the same bytes
                // as this staged output; the store has those already.
                run.waiting = run.waiting.saturating_sub(1);
                run.leases += 1;
                lease.runs.push(number);
            }
        }
        lease
    }

    /// where each of `paths` that's staged is on disk now. a unit's inputs are held by its own
    /// lease while it runs, so their directories stay while it reads them.
    pub(crate) fn located(&self, paths: &[StorePath]) -> HashMap<StorePath, PathBuf> {
        let state = self.lock();
        paths
            .iter()
            .filter_map(|path| {
                let run = state.runs.get(state.outputs.get(path)?)?;
                Some((path.clone(), run.output.clone()?))
            })
            .collect()
    }

    /// leases whichever of `paths` are staged, returning where each is.
    fn lease(&self, paths: &BTreeSet<StorePath>) -> (HashMap<StorePath, PathBuf>, Lease) {
        let mut state = self.lock();
        let StagingState { runs, outputs } = &mut *state;
        let mut sources = HashMap::new();
        let mut lease = Lease::default();
        for path in paths {
            let Some(&number) = outputs.get(path) else {
                continue;
            };
            let run = runs
                .get_mut(&number)
                .expect("a staged output's run is kept");
            if let Some(output) = &run.output {
                run.leases += 1;
                lease.runs.push(number);
                sources.insert(path.clone(), output.clone());
            }
        }
        (sources, lease)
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

    /// stages a run's output for its `dependents`, the units that read it directly, to bind. an
    /// output another run of the build already staged has the same bytes, so dependents bind that
    /// one, and this run's directory is returned to be removed, with where the kept output is.
    fn stage(&self, number: u64, path: StorePath, output: PathBuf, dependents: usize) -> Stage {
        let mut state = self.lock();
        if let Some(&staged) = state.outputs.get(&path) {
            let run = state
                .runs
                .get_mut(&staged)
                .expect("a staged output's run is kept");
            run.waiting += dependents;
            let kept = run
                .output
                .clone()
                .expect("a staged output's run has its output");
            return Stage::Same {
                kept,
                retired: state.retire(number),
            };
        }
        let run = state
            .runs
            .get_mut(&number)
            .expect("a run is begun before it's staged");
        run.output = Some(output);
        run.waiting = dependents;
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
    fn retire(&mut self, number: u64) -> Option<PathBuf> {
        let run = self.runs.remove(&number)?;
        self.outputs.retain(|_, staged| *staged != number);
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
        let _ = shikumi_sandbox::remove_tree(dir);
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
                shikumi_sandbox::copy_out(&from, &relative, &to)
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
            dependents,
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
        let (sources, lease) = staging.lease(&closure);
        let mut binds = Vec::with_capacity(closure.len() + owned.devices.len() + 1);
        binds.push(Bind {
            source: lent.view.clone(),
            target: PathBuf::from(dir.as_str()),
            writable: true,
        });
        binds.extend(closure.iter().map(|input| {
            let at = PathBuf::from(dir.display(input));
            Bind {
                source: sources.get(input).cloned().unwrap_or_else(|| at.clone()),
                target: at,
                writable: false,
            }
        }));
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
                let (from, to) = (view.clone(), written.clone());
                let name = path.base_name().to_owned();
                let taken = blocking(move || {
                    shikumi_sandbox::take_out(&from, std::ffi::OsStr::new(&name), &to)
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
            Ok(staged) => Ok(stage(staging, number, staged, dependents).await),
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
            unit,
            action,
            drv,
            dependents,
            ..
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
            Ok(staged) => Ok(stage(staging, number, staged, dependents).await),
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
struct Reading<H, S> {
    hashing: H,
    scanner: S,
    chunk: Vec<u8>,
}

impl<H: std::io::Write + Send, S: std::io::Write + Send> Reading<H, S> {
    fn new(hashing: H, scanner: S) -> Self {
        Self {
            hashing,
            scanner,
            chunk: Vec::with_capacity(shikumi_parallel::POOL_FROM),
        }
    }

    fn pass(hashing: &mut H, scanner: &mut S, bytes: &[u8]) -> std::io::Result<()> {
        if bytes.len() >= shikumi_parallel::POOL_FROM {
            let (hashed, scanned) = shikumi_parallel::rayon::join(
                || hashing.write_all(bytes),
                || scanner.write_all(bytes),
            );
            hashed.and(scanned)
        } else {
            hashing.write_all(bytes)?;
            scanner.write_all(bytes)
        }
    }

    /// passes the last chunk and gives back the two sides.
    fn finish(self) -> std::io::Result<(H, S)> {
        let Self {
            mut hashing,
            mut scanner,
            chunk,
        } = self;
        Self::pass(&mut hashing, &mut scanner, &chunk)?;
        Ok((hashing, scanner))
    }
}

impl<H: std::io::Write + Send, S: std::io::Write + Send> std::io::Write for Reading<H, S> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let Self {
            hashing,
            scanner,
            chunk,
        } = self;
        // a piece that's a chunk or more on its own is passed as it is, without a copy.
        if chunk.is_empty() && bytes.len() >= shikumi_parallel::POOL_FROM {
            Self::pass(hashing, scanner, bytes)?;
            return Ok(bytes.len());
        }
        let taken = (shikumi_parallel::POOL_FROM - chunk.len()).min(bytes.len());
        chunk.extend_from_slice(&bytes[..taken]);
        if chunk.len() == shikumi_parallel::POOL_FROM {
            Self::pass(hashing, scanner, chunk)?;
            chunk.clear();
        }
        Ok(taken)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// streams the NAR of the output at `written` through `reading`.
fn read_through<H: std::io::Write + Send, S: std::io::Write + Send>(
    written: &std::path::Path,
    mut reading: Reading<H, S>,
) -> std::io::Result<(H, S)> {
    shikumi_derivation::dump_into(written, &mut reading)?;
    reading.finish()
}

/// reads the output at `written` as a NAR, a buffer at a time, without keeping it.
fn read_output(
    written: &std::path::Path,
    own: &StorePath,
    closure: &BTreeSet<StorePath>,
) -> std::io::Result<Read> {
    let reading = Reading::new(
        Hashing::new(std::io::sink()),
        ReferenceScanner::new(closure.iter().chain([own])),
    );
    let (hashing, scanner) = read_through(written, reading)?;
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

/// stages a run's addressed output for its `dependents`. an output another run already staged has
/// the same bytes, so this run's directory goes, and the adder reads the bytes from the one kept.
async fn stage(staging: &Staging, number: u64, mut staged: Staged, dependents: usize) -> Staged {
    let path = staged.address.path().clone();
    if let Stage::Same { kept, retired } =
        staging.stage(number, path, staged.written.clone(), dependents)
    {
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

    // the adder can add an output before the unit that reads it has started. the output's
    // directory has to stay until that unit has started and let it go: gone earlier, the reader
    // would bind the output from the store, which a store held only in memory doesn't have on disk.
    #[test]
    fn an_output_added_before_its_reader_starts_stays_until_the_reader_is_done() {
        let staging = Staging::default();
        let (a, b) = (path("a"), path("b"));
        staging.begin(0, PathBuf::from("/run/0"));
        staging.begin(1, PathBuf::from("/run/1"));
        assert_eq!(
            staging.stage(0, a.clone(), PathBuf::from("/run/0/a"), 1),
            Stage::New
        );
        assert_eq!(
            staging.stage(1, b.clone(), PathBuf::from("/run/1/b"), 0),
            Stage::New
        );
        // b has no reader, so it goes once it's added; a's reader hasn't started.
        assert_eq!(staging.added([&a, &b]), vec![PathBuf::from("/run/1")]);
        let reading = staging.start(std::slice::from_ref(&a));
        let (sources, lease) = staging.lease(&BTreeSet::from([a.clone()]));
        assert_eq!(sources.get(&a), Some(&PathBuf::from("/run/0/a")));
        assert!(staging.release(lease).is_empty());
        assert_eq!(staging.release(reading), vec![PathBuf::from("/run/0")]);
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
            let _ = shikumi_sandbox::remove_tree(&view);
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
        let (hashing, scanner) = read_through(&written, Reading::new(hashing, scanner)).unwrap();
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
}
