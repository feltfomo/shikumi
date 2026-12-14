//! what a build leaves its worktree's ingest owner when it returns, and the owner: its runs'
//! keeps, which make each run's session the slot's own, and a generation whose store part
//! changed, which asks the store. a build hands it nothing to add: what the units made is in
//! Shikumi's cache already. the owner's lifetime, the locks that keep one generation writer at a
//! time, and what survives a crash are in docs/architecture/execution.md, under The
//! ingest owner, and in cache.md beside it.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_outputs::{Generation, Generations, Rooted};
use shikumi_parallel::blocking;
use shikumi_state::{CacheDir, Database, lock};
use shikumi_trace::{Chain, Moment, Resource, Step, Trace, monotonic_ns};
use shikumi_transport::StoreTransport;

use crate::EngineError;

/// beside a worktree's generations, the lock that serializes writing its generations and the set
/// a build names for its owner.
const LOCK: &str = "ingest.lock";
/// beside a worktree's generations, the lock every owner holds shared while it runs, until what
/// it did is written down, and a wait for the worktree's owners takes whole.
const RUNNING: &str = "running.lock";

/// takes the descriptor `fd`, which the build that started this owner left open across its exec,
/// as this process's own. it's closed across any exec of this process's, so a program the owner
/// starts never holds a key's lock or a daemon connection the build handed over.
///
/// # Safety
///
/// `fd` has to be a descriptor this process owns and nothing else in it uses.
pub unsafe fn adopt(fd: std::os::fd::RawFd) -> io::Result<std::os::fd::OwnedFd> {
    // SAFETY: F_GETFD only reads the flags of whatever is at `fd`, and fails if nothing is.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: F_SETFD only sets the flags of the descriptor just found open.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the caller promises `fd` is this process's and unused elsewhere, and it's open.
    Ok(unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) })
}

/// what a build hands its worktree's owner: its runs' keeps, under the worktree's ingest lock,
/// held from the first keep handed to the build's return, and the set it names for the owner to
/// write where its store part changed.
#[derive(Debug)]
pub(crate) struct Handing {
    generations: Generations,
    begun: tokio::sync::OnceCell<Begun>,
}

/// the worktree's ingest lock, with when it was granted.
#[derive(Debug)]
struct Begun {
    _ingest: File,
    granted: u64,
}

impl Handing {
    pub(crate) fn new(generations: Generations) -> Self {
        Self {
            generations,
            begun: tokio::sync::OnceCell::new(),
        }
    }

    /// whether [`Handing::begin`] has taken the worktree's ingest lock.
    pub(crate) fn begun(&self) -> bool {
        self.begun.initialized()
    }

    /// takes the worktree's ingest lock, once. a wait on another build's owner holding it is
    /// recorded in `trace`, and every caller that came before the grant names its wait on `chain`
    /// as a queue for ingest, held or not: taking the lock is a job on the blocking pool, and what
    /// waits behind it waited for that too.
    pub(crate) async fn begin(
        &self,
        (trace, chain): (&Trace, &mut Chain),
    ) -> Result<(), EngineError> {
        let called = monotonic_ns();
        let begun = self
            .begun
            .get_or_try_init(|| async {
                let generations = self.generations.clone();
                let on_wait = trace.waits().on_wait();
                blocking(move || {
                    std::fs::create_dir_all(generations.dir())?;
                    let ingest = lock::take(&generations.dir().join(LOCK), on_wait)?;
                    Ok(Begun {
                        _ingest: ingest,
                        granted: monotonic_ns(),
                    })
                })
                .await
                .map_err(|source| EngineError::Io {
                    path: self.generations.dir().to_owned(),
                    source,
                })
            })
            .await?;
        // a caller that came while the first was still taking the lock waited for the same grant,
        // from its own call; one that came after the grant waited for nothing.
        if called < begun.granted {
            chain.queued(Resource::Ingest, called, begun.granted);
        }
        Ok(())
    }

    /// names what the worktree's next generation roots, for its owner to write through the store.
    /// the caller holds the worktree's ingest lock.
    pub(crate) async fn root(&self, rooted: Rooted) -> Result<(), EngineError> {
        let generations = self.generations.clone();
        blocking(move || generations.record_pending(&rooted))
            .await
            .map_err(|source| EngineError::Io {
                path: self.generations.dir().to_owned(),
                source,
            })
            .map(drop)
    }
}

/// writes `rooted` as the worktree's next generation, through the store where its store part
/// changed, under the worktree's ingest lock, which the caller holds. what the write added goes
/// in `trace`, and its step is `rooting` only if it asked the store.
pub(crate) async fn write_generation<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    generations: &Generations,
    (rooted, valid): (Rooted, &BTreeSet<StorePath>),
    hold: &T::Hold,
    (trace, chain): (&Trace, &mut Chain),
) -> Result<Generation, EngineError> {
    trace.rooted(rooted.store_part().iter().map(|path| dir.display(path)));
    let start = trace.now();
    let written = generations
        .write_rooted(
            dir,
            &rooted,
            shikumi_outputs::Asking::Store { store, hold, valid },
            trace.waits().on_wait(),
        )
        .await;
    // a write that failed may have asked the store before it did.
    let step = match &written {
        Ok(Some(written)) if !written.by.asked_store() => Step::RootingFiles,
        _ => Step::Rooting,
    };
    trace.step(chain, step, None, start, trace.now());
    let written = written?.expect("a write that may ask the store writes a generation");
    crate::added(trace, dir, &written.added);
    Ok(written.generation)
}

/// after a build wrote its generation, under the worktree's ingest lock: a set an earlier build
/// named for its owner is older than it, so the owner mustn't write it.
pub(crate) async fn supersede(generations: &Generations) -> Result<(), EngineError> {
    if !generations.has_pending() {
        return Ok(());
    }
    let superseded = generations.clone();
    blocking(move || superseded.clear_pending())
        .await
        .map_err(|source| EngineError::Io {
            path: generations.dir().to_owned(),
            source,
        })
}

/// the worktree's ingest lock, taken on the blocking pool, its wait recorded on `chain` and, with
/// the lock's path, in `trace`.
pub(crate) async fn ingest_lock(
    generations: &Generations,
    (trace, chain): (&Trace, &mut Chain),
) -> Result<File, EngineError> {
    let path = generations.dir().join(LOCK);
    let (at, on_wait) = (path.clone(), trace.waits().on_wait());
    let (file, waited) = blocking(move || {
        if let Some(dir) = at.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut asked = None;
        let file = lock::take(&at, |at| {
            asked = Some(monotonic_ns());
            on_wait(at)
        })?;
        Ok::<_, io::Error>((file, asked.map(|asked| (asked, monotonic_ns()))))
    })
    .await
    .map_err(|source| EngineError::Io { path, source })?;
    if let Some((asked, granted)) = waited {
        chain.queued(Resource::Ingest, asked, granted);
    }
    Ok(file)
}

/// waits until every owner of the worktree whose generations are `generations` has finished and
/// written down what it did.
pub async fn wait(generations: &Generations) -> Result<(), EngineError> {
    let path = running_lock(generations);
    let at = path.clone();
    blocking(move || lock::take(&at, |_| {}))
        .await
        .map(drop)
        .map_err(|source| EngineError::Io { path, source })
}

/// a worktree's ingest owner, holding the store part of the set its build named in `hold`, which
/// the build handed it across its exec.
#[derive(Debug)]
pub struct Owner<T: StoreTransport> {
    store: Arc<T>,
    database: Database,
    dir: StoreDir,
    cache: CacheDir,
    generations: Generations,
    hold: T::Hold,
    running: File,
    /// the snapshots the owner published for the runs a build handed it, which go in the
    /// generation it writes.
    published: Vec<StorePath>,
    /// the NAR bytes of the snapshots it landed.
    snapshot_bytes: u64,
}

/// what an owner's keeps of a build's runs came to: the work products their sessions kept from
/// their seeds, and what went wrong, which costs speed and fails nothing.
#[derive(Debug, Default)]
pub struct KeptRuns {
    pub reused: u64,
    /// the kept sessions the upkeep lane didn't publish, each still kept in its slot.
    pub unpublished: usize,
    /// the sessions runs worked on in directories of their own the upkeep lane didn't publish,
    /// each removed with nothing kept of it.
    pub dropped: usize,
    pub warnings: Vec<String>,
}

/// what an owner did. it keeps the worktree's ingest lock until it's dropped, so whoever ran the
/// owner can write down what it did before anything waiting on the lock reads it.
#[derive(Debug)]
pub struct Ingested {
    /// the generation it wrote, if the last build named one.
    pub generation: Option<Generation>,
    /// the NAR bytes of the snapshots it landed in the cache's disk tier.
    pub snapshot_bytes: u64,
    _locked: File,
    running: File,
}

/// an owner's share of the worktree's running lock, which a wait for the worktree's owners waits
/// out: held while the owner keeps the cache, once it has let the worktree's ingest lock go, so a
/// build waits for none of it and a wait for the owner waits for all of it.
#[derive(Debug)]
pub struct Running {
    _held: File,
}

impl Running {
    /// the open lock file, whose holder keeps the share for as long as it's open: a child
    /// process given it keeps the share after its parent has gone.
    pub fn into_file(self) -> File {
        self._held
    }
}

impl Ingested {
    /// lets the worktree's ingest lock go and keeps the running lock.
    pub fn into_running(self) -> Running {
        Running {
            _held: self.running,
        }
    }
}

/// the running lock of the worktree whose generations are `generations`, which each of its owners
/// holds a share of while it's at work.
pub fn running_lock(generations: &Generations) -> PathBuf {
    generations.dir().join(RUNNING)
}

/// takes a share of the running lock of the worktree whose generations are `generations`, for a
/// remover started on its own.
pub async fn running(generations: &Generations) -> Result<Running, EngineError> {
    let path = running_lock(generations);
    let at = path.clone();
    blocking(move || lock::share(&at))
        .await
        .map(|held| Running { _held: held })
        .map_err(|source| EngineError::Io { path, source })
}

impl<T: StoreTransport + Send + Sync + 'static> Owner<T> {
    /// the owner of the worktree whose generations are in `roots`, which keeps what it publishes
    /// in `cache`, holding the store part of what its build named in `hold`.
    pub async fn hold(
        store: Arc<T>,
        database: Database,
        dir: StoreDir,
        (roots, cache): (&Path, CacheDir),
        hold: T::Hold,
    ) -> Result<Self, EngineError> {
        let generations = generations_at(roots).await?;
        let running = {
            let at = roots.join(RUNNING);
            blocking(move || {
                if let Some(dir) = at.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                lock::share(&at)
            })
            .await
            .map_err(|source| EngineError::Io {
                path: roots.join(RUNNING),
                source,
            })?
        };
        Ok(Self {
            store,
            database,
            dir,
            cache,
            generations,
            hold,
            running,
            published: Vec::new(),
            snapshot_bytes: 0,
        })
    }

    /// keeps the session of each run a build handed over at once, whatever the worktree's
    /// compilers are doing, then publishes those that publish, each landing its snapshot in the
    /// cache's disk tier, as steps of the user's upkeep lane, `root`'s where there is one: side by
    /// side, each only while none of the user's builds runs. a publish the lane doesn't start
    /// leaves its session kept in its slot and its snapshot out of the generation, or, for a
    /// session handed in a run's own directory, removes it unpublished and counts it. why the keeps
    /// don't wait is in docs/architecture/execution.md, under One rule, against file
    /// work beside a compiler. a key's lock goes as its slot is kept, and a publish takes it
    /// again. each keep and each publish is a span of the run's in `trace`, ending as the key's
    /// lock goes.
    pub async fn keep_runs(
        &mut self,
        keeps: Vec<crate::HandedKeep>,
        root: Option<shikumi_state::memory::Root>,
        trace: &Trace,
    ) -> KeptRuns {
        let mut kept = KeptRuns::default();
        if keeps.is_empty() {
            return kept;
        }
        let sessions = keeps
            .iter()
            .find_map(|keep| keep.sessions().map(Path::to_owned));
        let Kept {
            reused,
            publishes,
            warnings,
            timed,
        } = blocking(move || keep_all(sessions.as_deref(), keeps)).await;
        // which of the publishes are of sessions in runs' own directories, which a publish the
        // lane doesn't start removes, unpublished.
        let own: Vec<bool> = publishes.iter().map(crate::warm::Publish::is_own).collect();
        kept.reused = reused;
        kept.warnings = warnings;
        let (cache, dir) = (self.cache.clone(), self.dir.clone());
        let in_lane = blocking(move || {
            crate::upkeep::publish_in_lane(root.as_ref(), &cache, publishes, |publish| {
                let name = publish.name().clone();
                let start_ns = monotonic_ns();
                let written = publish.write((&cache, &dir));
                (name, start_ns, monotonic_ns(), written)
            })
        })
        .await;
        // the keeps come first, then the publishes, which ran side by side after them, then the
        // batch's landing after every publish.
        let mut chain = Chain::start();
        for (name, start_ns, end_ns) in &timed {
            run_span(trace, &mut chain, name, *start_ns, *end_ns);
        }
        let mut landing = chain.clone();
        let mut written = Vec::new();
        for (ran, own) in in_lane.ran.into_iter().zip(own) {
            let Some((name, start_ns, end_ns, published)) = ran else {
                if own {
                    kept.dropped += 1;
                } else {
                    kept.unpublished += 1;
                }
                continue;
            };
            let mut publishing = chain.clone();
            run_span(trace, &mut publishing, &name, start_ns, end_ns);
            landing.join(&publishing);
            match published {
                Ok(Some(one)) => {
                    one.times().record(trace, shikumi_trace::Publisher::Owner);
                    written.push(one);
                }
                Ok(None) => {}
                Err(error) => kept
                    .warnings
                    .push(format!("publishing a kept session: {error}")),
            }
        }
        // each snapshot's file is synced by its own publish; the batch is named with one sync of
        // the cache's names and recorded in one transaction, so a snapshot is recorded only once
        // its file is durable, and the batch pays the names' sync and the commit once.
        if !written.is_empty() {
            let (database, cache) = (self.database.clone(), self.cache.clone());
            let start_ns = monotonic_ns();
            let landed =
                blocking(move || crate::warm::land_snapshots(&database, &cache, written)).await;
            trace.step(&mut landing, Step::State, None, start_ns, monotonic_ns());
            match landed {
                Ok(landed) => {
                    landed.record(trace, shikumi_trace::Publisher::Owner);
                    for (path, bytes) in landed.paths {
                        self.published.push(path);
                        self.snapshot_bytes = self.snapshot_bytes.saturating_add(bytes);
                    }
                }
                Err(error) => kept
                    .warnings
                    .push(format!("recording the published sessions: {error}")),
            }
        }
        if let Some(why) = in_lane.skipped {
            kept.warnings.push(format!(
                "publishing kept sessions: {why}; {} stay kept in their slots, unpublished, and \
                 {} handed in runs' own directories are removed unpublished",
                kept.unpublished, kept.dropped
            ));
        }
        kept
    }

    /// writes the generation the worktree's last build named, if it named one, through the store,
    /// under the worktree's ingest lock, with the snapshots the owner published for it, and clears
    /// what was named. what it did goes in `trace`, the lock's wait on `chain`.
    pub async fn run(self, trace: &Trace, chain: &mut Chain) -> Result<Ingested, EngineError> {
        let roots = self.generations.dir().to_owned();
        let locked = ingest_lock(&self.generations, (trace, chain)).await?;
        let named = {
            let generations = self.generations.clone();
            blocking(move || generations.pending())
                .await
                .map_err(|source| EngineError::Io {
                    path: roots.clone(),
                    source,
                })?
        };
        let generation = match named.and_then(|named| named.rooted) {
            Some(mut rooted) => {
                // the snapshots the owner published for the build that named the set, which are
                // the cache's.
                rooted.add_cached_snapshots(self.published.iter().cloned());
                let store_part: Vec<StorePath> = rooted.store_part().into_iter().collect();
                let valid = self.store.hold(&self.hold, &store_part).await?;
                // what the store lost since the build named it isn't rooted.
                rooted.retain_held(|path| valid.contains(path));
                let generation = write_generation(
                    &*self.store,
                    &self.dir,
                    &self.generations,
                    (rooted, &valid),
                    &self.hold,
                    (trace, chain),
                )
                .await?;
                Some(generation)
            }
            None => None,
        };
        let generations = self.generations.clone();
        blocking(move || generations.clear_pending())
            .await
            .map_err(|source| EngineError::Io {
                path: roots.clone(),
                source,
            })?;
        Ok(Ingested {
            generation,
            snapshot_bytes: self.snapshot_bytes,
            _locked: locked,
            running: self.running,
        })
    }
}

/// the generations at `roots`, with the keep count the build that named one gave, or the
/// default where nothing's named.
async fn generations_at(roots: &Path) -> Result<Generations, EngineError> {
    let at = roots.to_owned();
    blocking(move || {
        let default = Generations::new(&at, std::num::NonZeroUsize::MIN);
        let keep = default
            .pending()?
            .map_or_else(|| default.keep(), |named| named.keep);
        Ok(Generations::new(&at, keep))
    })
    .await
    .map_err(|source: io::Error| EngineError::Io {
        path: roots.to_owned(),
        source,
    })
}

/// a span of a handed run's keep or publish in an owner's trace, from `start` until its key's
/// lock went at `end`, under the run's output's name, released by `chain`. a name that isn't a
/// unit's name, which no backend gives a run, records none.
fn run_span(
    trace: &Trace,
    chain: &mut Chain,
    name: &StoreName,
    start: impl Into<Moment>,
    end: impl Into<Moment>,
) {
    if let Ok(unit) = shikumi_trace::UnitName::new(name.as_str()) {
        trace.step(chain, Step::IncrementalState, Some(&unit), start, end);
    }
}

/// what [`keep_all`] did.
#[derive(Default)]
struct Kept {
    /// the work products the kept sessions kept from their seeds.
    reused: u64,
    /// the publishes they're owed.
    publishes: Vec<crate::warm::Publish>,
    warnings: Vec<String>,
    /// each keep made, by its run's output's name, from its start until its key's lock went.
    timed: Vec<(StoreName, u64, u64)>,
}

/// keeps each of `keeps` one after another: those in their keys' slots in `sessions`, and those
/// handed in runs' own directories taken over for their publishes. a keep it can't make lets its
/// lock go as it is: a key's for the next holder to give back, a handed directory's for the next
/// engine's sweep.
fn keep_all(sessions: Option<&Path>, keeps: Vec<crate::HandedKeep>) -> Kept {
    let mut kept = Kept::default();
    let clock = match sessions.map(crate::warm::clock_in).transpose() {
        Ok(clock) => clock,
        Err(error) => {
            kept.warnings
                .push(format!("keeping the runs' sessions: {error}"));
            None
        }
    };
    for keep in keeps {
        let name = keep.name().clone();
        let start_ns = monotonic_ns();
        let made = keep.keep(clock.as_ref());
        // the keep has let its key go however it ended.
        kept.timed.push((name, start_ns, monotonic_ns()));
        match made {
            Ok((reused, publish)) => {
                kept.reused = kept.reused.saturating_add(reused);
                kept.publishes.extend(publish);
            }
            Err(error) => kept
                .warnings
                .push(format!("keeping a run's session: {error}")),
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// whether a taker is blocked on the lock at `path`, as the kernel's lock table lists one:
    /// a planted holder lets go only once the taker it plants for is waiting, so the wait is
    /// certain whatever the machine's load.
    fn waited_on(path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let inode = format!(":{} ", std::fs::metadata(path).unwrap().ino());
        std::fs::read_to_string("/proc/locks")
            .unwrap()
            .lines()
            .any(|line| line.contains("->") && line.contains(&inode))
    }

    fn queued_for_ingest(chain: &Chain) -> Vec<(u64, u64)> {
        chain
            .released()
            .iter()
            .filter_map(|release| match *release {
                shikumi_trace::Release::Queued {
                    resource: Resource::Ingest,
                    asked_ns,
                    granted_ns,
                    ..
                } => Some((asked_ns, granted_ns)),
                _ => None,
            })
            .collect()
    }

    // a begin that no owner holds the lock against still waits for the blocking pool to take it,
    // and what waits behind the begin names that wait as a queue for ingest ending at the grant,
    // or it starts later than its reasons say; a begin after the grant still names nothing.
    #[test]
    fn an_uncontended_begin_names_its_wait_for_the_lock() {
        let directory = tempfile::tempdir().unwrap();
        let generations =
            Generations::new(directory.path().join("roots"), std::num::NonZeroUsize::MIN);
        let handing = Handing::new(generations);
        let trace = Trace::start();
        let (mut first, mut after) = (Chain::start(), Chain::start());
        let called = monotonic_ns();
        shikumi_testing::runtime()
            .block_on(handing.begin((&trace, &mut first)))
            .unwrap();
        let returned = monotonic_ns();
        shikumi_testing::runtime()
            .block_on(handing.begin((&trace, &mut after)))
            .unwrap();
        let queued = queued_for_ingest(&first);
        assert_eq!(queued.len(), 1, "the first begin named no wait: {queued:?}");
        let (asked, granted) = queued[0];
        assert!(
            called <= asked && asked < granted && granted <= returned,
            "the wait named isn't the begin's: called {called}, asked {asked}, granted \
             {granted}, returned {returned}"
        );
        assert_eq!(
            after.released(),
            Chain::start().released(),
            "a begin after the grant named a wait"
        );
    }

    // a hand-over that waits for the worktree's ingest lock, which another build's owner holds,
    // names the wait on its chain as a queue for ingest, as does a second begin that came while
    // the first waited; a begin after the grant waited for nothing and names nothing.
    #[test]
    fn a_begin_held_up_by_another_s_ingest_lock_is_queued_for_ingest() {
        let directory = tempfile::tempdir().unwrap();
        let generations =
            Generations::new(directory.path().join("roots"), std::num::NonZeroUsize::MIN);
        std::fs::create_dir_all(generations.dir()).unwrap();
        let handing = Handing::new(generations.clone());
        let lock_path = generations.dir().join(LOCK);
        let holder = lock::take(&lock_path, |_| {}).unwrap();
        let trace = Trace::start();
        let (mut first, mut second, mut after) = (Chain::start(), Chain::start(), Chain::start());
        std::thread::scope(|scope| {
            let beginning = scope.spawn(|| {
                shikumi_testing::runtime().block_on(async {
                    let (a, b) = tokio::join!(
                        handing.begin((&trace, &mut first)),
                        handing.begin((&trace, &mut second)),
                    );
                    a.unwrap();
                    b.unwrap();
                })
            });
            assert!(
                shikumi_testing::within(std::time::Duration::from_secs(30), || waited_on(
                    &lock_path
                )),
                "the begin never waited for the planted holder's lock"
            );
            drop(holder);
            beginning.join().unwrap();
        });
        shikumi_testing::runtime()
            .block_on(handing.begin((&trace, &mut after)))
            .unwrap();
        let (first, second) = (queued_for_ingest(&first), queued_for_ingest(&second));
        assert_eq!(first.len(), 1, "the waiting begin named no ingest queue");
        assert_eq!(
            second.len(),
            1,
            "a begin beside the waiting one named no ingest queue"
        );
        assert_eq!(
            first[0].1, second[0].1,
            "two begins of one wait named different grants"
        );
        assert_eq!(
            after.released(),
            Chain::start().released(),
            "a begin after the grant named a wait"
        );
        let waits = trace.finish().unwrap().waits;
        assert!(
            waits
                .iter()
                .any(|wait| wait.kind() == shikumi_trace::WaitKind::Lock
                    && wait
                        .what()
                        .is_some_and(|what| what.as_str().ends_with(LOCK))),
            "the ingest lock's wait left the trace's wait lines"
        );
    }

    // a generation written where the store may be asked is named by what the write did: the first
    // adds its store tree and registers the root, a `rooting` step, and a second whose store part
    // is the first's, with other local outputs, is a link and its lists, `rooting-files`, as an
    // owner's write is when every output the build made is the cache's.
    #[test]
    fn a_write_that_may_ask_the_store_is_named_by_whether_it_did() {
        use shikumi_derivation::{NarNode, References};
        use shikumi_transport::{MemoryHold, MemoryStore};

        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let directory = tempfile::tempdir().unwrap();
        let generations = Generations::new(
            directory.path().join("roots"),
            std::num::NonZeroUsize::new(2).unwrap(),
        );
        let hold = MemoryHold::default();
        // a local output is a path the store never holds.
        let local = |seed: u64| {
            let nar = NarNode::regular(false, format!("local {seed}\n").into_bytes())
                .to_nar()
                .unwrap();
            dir.source_address(
                &StoreName::new("local").unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap()
            .path()
            .clone()
        };
        let named = |seed: u64| {
            let path = local(seed);
            let rooted = Rooted::listed(
                BTreeSet::from([path.clone()]),
                BTreeSet::new(),
                BTreeSet::from([path]),
            );
            let trace = Trace::start();
            let mut chain = Chain::start();
            shikumi_testing::runtime()
                .block_on(write_generation(
                    &store,
                    &dir,
                    &generations,
                    (rooted, &BTreeSet::new()),
                    &hold,
                    (&trace, &mut chain),
                ))
                .unwrap();
            let steps: Vec<Step> = trace
                .finish()
                .unwrap()
                .spans
                .iter()
                .map(shikumi_trace::Span::step)
                .filter(|step| matches!(step, Step::Rooting | Step::RootingFiles))
                .collect();
            steps
        };
        assert_eq!(
            named(0),
            vec![Step::Rooting],
            "the first write added its store tree, which asks the store"
        );
        assert_eq!(
            named(1),
            vec![Step::RootingFiles],
            "a write whose store part stayed asked the store nothing, and was named as if it had"
        );
    }
}
