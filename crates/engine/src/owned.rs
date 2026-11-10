//! the owned sandbox as an executor: a unit's program runs in Shikumi's own sandbox, seeing
//! exactly what a daemon's Linux sandbox would show the action's derivation's builder, and its
//! output is addressed by content and added to the store. the output is asserted: no derivation
//! produced it, so it stays local until one confirms it.
//!
//! the store directory a program sees is a fresh host directory of the run's own, with only the
//! closure of the unit's declared inputs bound into it, read-only. the program writes its output
//! there at the path the action's derivation would give it, as a file or a directory, as it
//! would under the daemon, and the output is read back from that directory once it exits.
//!
//! until the build's adder has added an output, a dependent binds it from the directory it was
//! written in, at the content-addressed path it's being added under. [`Staging`] owns those
//! directories; when each goes is in docs/explanation/architecture.md, under Execution.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use shikumi_action::{Action, OUTPUT, builder};
use shikumi_derivation::{
    Nar, References, Sha256, SourceAddress, StoreDerivation, StoreDir, StorePath, scan_references,
};
use shikumi_sandbox::{Bind, Sandbox, Spec};
use shikumi_trace::{Step, Trace, UnitName, monotonic_ns};
use shikumi_transport::StoreTransport;

use crate::{Core, EngineError};

/// the device nodes a builder gets.
const DEVICES: [&str; 5] = ["null", "zero", "full", "random", "urandom"];

#[derive(Debug)]
pub(crate) struct Owned {
    sandbox: Sandbox,
    /// where each run's store directory is made.
    staging: PathBuf,
    next: AtomicU64,
    /// what every run is given whatever its unit: the builder's `/etc` files and the devices.
    files: Vec<(PathBuf, Vec<u8>)>,
    devices: Vec<Bind>,
}

/// one unit as the owned sandbox runs it.
pub(crate) struct Running<'a> {
    pub(crate) unit: &'a UnitName,
    pub(crate) action: &'a Action,
    pub(crate) drv: &'a StoreDerivation,
    /// how many units read its output directly.
    pub(crate) dependents: usize,
}

/// an owned unit's output, addressed, with its NAR.
#[derive(Debug)]
pub(crate) struct Staged {
    pub(crate) address: SourceAddress,
    pub(crate) nar: Nar,
}

impl Owned {
    pub(crate) fn new(sandbox: Sandbox, staging: PathBuf) -> Self {
        Self {
            sandbox,
            staging,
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
        }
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

/// the staged outputs one run binds, given back when it ends.
#[derive(Debug, Default)]
pub(crate) struct Lease {
    runs: Vec<u64>,
}

impl Staging {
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
    /// one, and this run's directory is returned to be removed.
    fn stage(
        &self,
        number: u64,
        path: StorePath,
        output: PathBuf,
        dependents: usize,
    ) -> Option<PathBuf> {
        let mut state = self.lock();
        if let Some(&staged) = state.outputs.get(&path) {
            state
                .runs
                .get_mut(&staged)
                .expect("a staged output's run is kept")
                .waiting += dependents;
            return state.retire(number);
        }
        let run = state
            .runs
            .get_mut(&number)
            .expect("a run is begun before it's staged");
        run.output = Some(output);
        run.waiting = dependents;
        state.outputs.insert(path, number);
        None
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
        if dirs.is_empty() {
            return;
        }
        // only a build that failed or was dropped leaves directories behind. removing them is
        // blocking I/O, so it goes to the blocking pool, where it runs to its end on its own; with
        // no runtime left, as at exit, it runs here.
        let remove = move || remove_dirs(&dirs);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(remove)),
            Err(_) => remove(),
        }
    }
}

/// removes run directories, which hold only what their programs wrote: one left behind by a
/// failure here is scratch, never anything a later build reads.
fn remove_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// removes directories on the blocking pool, off the runtime's workers.
pub(crate) async fn retire(dirs: Vec<PathBuf>) {
    if !dirs.is_empty() {
        // a removal that panicked leaves scratch behind and nothing else.
        let _ = tokio::task::spawn_blocking(move || remove_dirs(&dirs)).await;
    }
}

impl<T: StoreTransport + Send + Sync + 'static> Core<T> {
    /// runs a unit's action in the owned sandbox and addresses its output, staging it for the
    /// units that read it directly.
    pub(crate) async fn run_owned(
        &self,
        owned: &Owned,
        staging: &Staging,
        running: Running<'_>,
        trace: &Trace,
    ) -> Result<Staged, EngineError> {
        let Running {
            unit,
            action,
            drv,
            dependents,
        } = running;
        let dir = &self.dir;
        let path = drv
            .output(OUTPUT)
            .expect("an action's derivation has its one output")
            .clone();
        let out = dir.display(&path);
        let closure = self
            .closures
            .of(self.store.as_ref(), action.inputs(), trace, unit)
            .await?;
        let number = owned.next.fetch_add(1, Ordering::Relaxed);
        let run_dir = owned
            .staging
            .join(format!("{}-{number}", std::process::id()));
        staging.begin(number, run_dir.clone());
        tokio::fs::create_dir_all(&run_dir)
            .await
            .map_err(|source| EngineError::Io {
                path: run_dir.clone(),
                source,
            })?;
        let (sources, lease) = staging.lease(&closure);
        let mut binds = Vec::with_capacity(closure.len() + owned.devices.len() + 1);
        binds.push(Bind {
            source: run_dir.clone(),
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
        let spec = Spec {
            program: PathBuf::from(action.program().absolute(dir)),
            arg0: OsString::from(action.program().arg0()),
            args: action.args(&out).into_iter().map(OsString::from).collect(),
            env: action
                .environment(dir, &out, self.cores)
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
        let ran = owned.sandbox.run(spec).await;
        retire(staging.release(lease)).await;
        // where the program wrote its output: the derivation's output path, in the run's store.
        let written = run_dir.join(path.base_name());
        let staged = match ran {
            Ok(ran) => {
                let t = ran.times;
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
            Err(error) => Err(error.into()),
        };
        match staged {
            Ok(staged) => {
                let duplicate =
                    staging.stage(number, staged.address.path().clone(), written, dependents);
                retire(duplicate.into_iter().collect()).await;
                Ok(staged)
            }
            Err(error) => {
                retire(staging.abandon(number)).await;
                Err(error)
            }
        }
    }

    /// addresses the output a program wrote at `written`, the derivation's output `path`, on the
    /// blocking pool, where its NAR is read.
    async fn address(
        &self,
        unit: &UnitName,
        written: PathBuf,
        path: StorePath,
        closure: &BTreeSet<StorePath>,
        trace: &Trace,
    ) -> Result<Staged, EngineError> {
        let start = monotonic_ns();
        let addressed = {
            let (dir, named, closure) = (self.dir.clone(), unit.clone(), closure.clone());
            tokio::task::spawn_blocking(move || {
                let bytes =
                    shikumi_derivation::dump(&written).map_err(|error| EngineError::Unit {
                        unit: named.to_string(),
                        detail: if error.kind() == std::io::ErrorKind::NotFound {
                            format!("its program wrote no output at {}", dir.display(&path))
                        } else {
                            format!("reading its output: {error}")
                        },
                    })?;
                address(&dir, &named, bytes, path, &closure)
            })
            .await
            .map_err(|error| EngineError::Unit {
                unit: unit.to_string(),
                detail: format!("reading its output: {error}"),
            })?
        };
        trace.record(Step::OutputAdd, Some(unit), start, monotonic_ns());
        let staged = addressed?;
        self.closures
            .insert(staged.address.path().clone(), staged.address.references());
        Ok(staged)
    }
}

/// the output's NAR and its content address: its name, the hash of its bytes and the paths of the
/// closure its bytes name. an output that names its own path can't be addressed by content.
fn address(
    dir: &StoreDir,
    unit: &UnitName,
    bytes: Vec<u8>,
    own: StorePath,
    closure: &BTreeSet<StorePath>,
) -> Result<Staged, EngineError> {
    let hash = || Sha256::digest(&bytes);
    let scan = || scan_references(&bytes, closure.iter().chain([&own]));
    // hashing and scanning split across the pool only once the output is large enough to repay
    // its wake, see [`shikumi_parallel::POOL_FROM`].
    let (hash, found) = if bytes.len() >= shikumi_parallel::POOL_FROM {
        shikumi_parallel::rayon::join(hash, scan)
    } else {
        (hash(), scan())
    };
    let nar = Nar { bytes, hash };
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
        .source_address(&own.store_name(), nar.hash, references)
        .map_err(|error| EngineError::self_reference(unit.as_str(), error))?;
    Ok(Staged { address, nar })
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
            None
        );
        assert_eq!(
            staging.stage(1, b.clone(), PathBuf::from("/run/1/b"), 0),
            None
        );
        // b has no reader, so it goes once it's added; a's reader hasn't started.
        assert_eq!(staging.added([&a, &b]), vec![PathBuf::from("/run/1")]);
        let reading = staging.start(std::slice::from_ref(&a));
        let (sources, lease) = staging.lease(&BTreeSet::from([a.clone()]));
        assert_eq!(sources.get(&a), Some(&PathBuf::from("/run/0/a")));
        assert!(staging.release(lease).is_empty());
        assert_eq!(staging.release(reading), vec![PathBuf::from("/run/0")]);
    }
}
