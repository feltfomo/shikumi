//! what a build leaves its worktree's ingest owner when it returns, and the owner. a build leaves
//! it two things:
//!
//! - its runs' keeps, which make each run's session the slot's own;
//! - a generation whose store part changed, which asks the store, with the sources it names that
//!   the store may lack.
//!
//! what the units made isn't the owner's to add, since it's in Shikumi's cache already.
//! docs/architecture/execution.md, under "The ingest owner", and cache.md beside it say how long
//! the owner lives, which locks keep one generation writer at a time, and what survives a crash.

use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_outputs::{Generation, Generations, NamedSource, Rooted};
use shikumi_parallel::blocking;
use shikumi_state::{Database, lock};
use shikumi_trace::{Chain, Moment, Resource, Step, Trace, monotonic_ns};
use shikumi_transport::{StoreTransport, TransportError};

use crate::{EngineError, Steps};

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

/// what a build hands its worktree's owner. that's its runs' keeps, and the set it names for the
/// owner to write where its store part changed. both are handed under the worktree's ingest lock,
/// held from the first keep handed to the build's return.
#[derive(Debug)]
pub(crate) struct Handing {
    generations: Generations,
    begun: tokio::sync::OnceCell<Begun>,
}

/// the worktree's ingest lock, with when it was granted.
#[derive(Debug)]
struct Begun {
    _ingest: lock::Lock,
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
    /// recorded in `trace`. every caller that came before the grant names its wait on `chain` as a
    /// queue for ingest, held or not. taking the lock is a job on the blocking pool, and what waits
    /// behind it waited for that too.
    pub(crate) async fn begin(&self, steps: Steps<'_>) -> Result<(), EngineError> {
        let called = monotonic_ns();
        let begun = self
            .begun
            .get_or_try_init(|| async {
                let generations = self.generations.clone();
                let on_wait = steps.trace.waits().on_wait();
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
        // from its own call. one that came after the grant waited for nothing.
        if called < begun.granted {
            steps.chain.queued(Resource::Ingest, called, begun.granted);
        }
        Ok(())
    }

    /// names what the worktree's next generation roots, for its owner to write through the store.
    /// the caller holds the worktree's ingest lock.
    pub(crate) async fn root(
        &self,
        rooted: Rooted,
        sources: Vec<NamedSource>,
    ) -> Result<(), EngineError> {
        owe(&self.generations, rooted, sources).await
    }
}

/// leaves `rooted` for the next owner of `generations`' worktree to write, and to add those of its
/// `sources` the store lacks. it's a file, so it's there after a crash, and the owner clears it
/// only once both are done. the caller holds the worktree's ingest lock.
pub(crate) async fn owe(
    generations: &Generations,
    rooted: Rooted,
    sources: Vec<NamedSource>,
) -> Result<(), EngineError> {
    let (at, generations) = (generations.dir().to_owned(), generations.clone());
    blocking(move || generations.record_pending(&rooted, &sources))
        .await
        .map_err(|source| EngineError::Io { path: at, source })
}

/// adds each of `sources` that `valid` lacks from the tree its worktree keeps, and returns those it
/// added. one whose tree has gone, or changed since it was addressed, isn't among them.
pub(crate) async fn add_named<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    sources: &[NamedSource],
    valid: &BTreeSet<StorePath>,
) -> Result<Vec<StorePath>, EngineError> {
    let missing: Vec<NamedSource> = sources
        .iter()
        .filter(|source| !valid.contains(&source.path))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(Vec::new());
    }
    let dir = dir.clone();
    let adding = blocking(move || {
        let mut adding = Vec::new();
        for source in missing {
            let kept = lock::share(&source.lock)?;
            let mut hashing = shikumi_derivation::Hashing::new(io::sink());
            match shikumi_derivation::dump_into(&source.tree, &mut hashing) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                dumped => dumped?,
            }
            let (hash, nar_size, _) = hashing.finish();
            let address = dir
                .source_address(
                    &StoreName::new(source.path.name()).map_err(io::Error::other)?,
                    hash,
                    shikumi_derivation::References::default(),
                )
                .map_err(io::Error::other)?;
            if *address.path() != source.path {
                continue;
            }
            let tree = source.tree;
            adding.push(shikumi_transport::SourceNar {
                address,
                nar_size,
                nar: shikumi_transport::produced(move |mut out| {
                    let dumped = shikumi_derivation::dump_into(&tree, &mut out);
                    drop(kept);
                    dumped
                }),
            });
        }
        Ok(adding)
    })
    .await
    .map_err(|source: io::Error| EngineError::Io {
        path: "the sources a placed program names".into(),
        source,
    })?;
    let added = adding
        .iter()
        .map(|source| source.address.path().clone())
        .collect();
    if !adding.is_empty() {
        store.add_sources(adding).await?;
    }
    Ok(added)
}

/// writes `rooted` as the worktree's next generation, through the store where its store part
/// changed, under the worktree's ingest lock, which the caller holds. what the write added goes
/// in `trace`, and its step is `rooting` only if it asked the store.
pub(crate) async fn write_generation<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    generations: &Generations,
    rooted: Rooted,
    valid: &BTreeSet<StorePath>,
    hold: &T::Hold,
    steps: Steps<'_>,
) -> Result<Generation, EngineError> {
    let Steps { trace, chain } = steps;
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

/// clears what an earlier build named for its owner, once a build wrote its generation, under the
/// worktree's ingest lock. the set named is older than the generation, so the owner mustn't write
/// it.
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
    steps: Steps<'_>,
) -> Result<lock::Lock, EngineError> {
    let Steps { trace, chain } = steps;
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
    store: shikumi_cache::Recording<T>,
    database: Database,
    dir: StoreDir,
    generations: Generations,
    hold: T::Hold,
    running: File,
}

/// what an owner's keeps of a build's runs came to.
#[derive(Debug, Default)]
pub struct KeptRuns {
    /// the work products their sessions kept from their seeds.
    pub reused: u64,
    /// what went wrong, which costs speed and fails nothing.
    pub warnings: Vec<String>,
}

/// what an owner did. it keeps the worktree's ingest lock until it's dropped, so whoever ran the
/// owner can write down what it did before anything waiting on the lock reads it.
#[derive(Debug)]
pub struct Ingested {
    /// the generation it wrote, if the last build named one.
    pub generation: Option<Generation>,
    /// why the one named is still owed, where the store couldn't be reached. it stays named for the
    /// next owner.
    pub owed: Option<TransportError>,
    _locked: lock::Lock,
    running: File,
}

/// an owner's share of the worktree's running lock, which a wait for the worktree's owners waits
/// out. it's held while the owner keeps the cache, once it has let the worktree's ingest lock go.
/// so a build waits for none of it, and a wait for the owner waits for all of it.
#[derive(Debug)]
pub struct Running {
    _held: File,
}

impl Running {
    /// the open lock file, whose holder keeps the share for as long as it's open. a child process
    /// given it keeps the share after its parent has gone.
    pub fn into_file(self) -> File {
        self._held
    }
}

impl Ingested {
    /// what a person is told of a generation still owed.
    pub fn owing(&self) -> Option<String> {
        self.owed.as_ref().map(|why| {
            format!(
                "the store couldn't be reached to root what the worktree's last build placed, so \
                 that's owed until a later build reaches it: {why}"
            )
        })
    }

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
    /// the owner of the worktree whose generations are in `roots`, holding the store part of
    /// what its build named in `hold`.
    pub async fn hold(
        store: Arc<T>,
        database: Database,
        dir: StoreDir,
        roots: &Path,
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
            store: shikumi_cache::Recording::new(
                store,
                database.clone(),
                shikumi_cache::Adder::Owner,
            ),
            database,
            dir,
            generations,
            hold,
            running,
        })
    }

    /// keeps the session of each run a build handed over at once, whatever the worktree's
    /// compilers are doing. each is recorded as it's kept, so every kept session is a later
    /// worktree's to seed from with no step after it. docs/architecture/execution.md, under One
    /// rule, says why the keeps don't wait against file work beside a compiler. a key's lock goes
    /// as its slot is kept. each keep is a span of the run's in `trace`, ending as the key's lock
    /// goes.
    pub async fn keep_runs(&mut self, keeps: Vec<crate::HandedKeep>, trace: &Trace) -> KeptRuns {
        if keeps.is_empty() {
            return KeptRuns::default();
        }
        let (database, worktree) = (self.database.clone(), self.generations.dir().to_owned());
        // a keep's hashing spread is written only into a kept trace.
        let counters = if trace.kept() {
            crate::warm::Counters::Read
        } else {
            crate::warm::Counters::Unread
        };
        let Kept {
            reused,
            warnings,
            timed,
        } = blocking(move || keep_all(keeps, (&database, &worktree), counters)).await;
        for (name, start_ns, end_ns, parts) in &timed {
            // keeps run beside each other, so each is released by nothing before it.
            run_span(trace, &mut Chain::start(), name, *start_ns, *end_ns);
            if let (Some(parts), Ok(unit)) = (parts, shikumi_trace::UnitName::new(name.as_str())) {
                // a keep's parts run one after another inside its span, each released by the last.
                let mut within = Chain::start();
                for (step, (from, to)) in parts.steps() {
                    use shikumi_trace::Detail;
                    let detail = shikumi_trace::SpanDetail {
                        spread: Detail::Spread
                            .carried_by(step)
                            .then_some(parts.hashing)
                            .flatten(),
                        wal_pages: Detail::WalPages
                            .carried_by(step)
                            .then_some(parts.written.wal_pages)
                            .flatten(),
                        copied_pages: None,
                        staging: None,
                    };
                    trace.step_detailed(
                        &mut within,
                        (step, Some(&unit)),
                        (from.into(), to.into()),
                        detail,
                    );
                }
            }
        }
        KeptRuns { reused, warnings }
    }

    /// writes the generation the worktree's last build named, if it named one, through the store,
    /// under the worktree's ingest lock, and clears what was named. what it did goes in `trace`,
    /// and the lock's wait on `chain`.
    pub async fn run(self, trace: &Trace, chain: &mut Chain) -> Result<Ingested, EngineError> {
        let roots = self.generations.dir().to_owned();
        let locked = ingest_lock(&self.generations, Steps::new(trace, chain)).await?;
        let named = {
            let generations = self.generations.clone();
            blocking(move || generations.pending())
                .await
                .map_err(|source| EngineError::Io {
                    path: roots.clone(),
                    source,
                })?
        };
        let sources = named
            .as_ref()
            .map(|named| named.sources.clone())
            .unwrap_or_default();
        let writing =
            self.write_named(named.and_then(|named| named.rooted), &sources, trace, chain);
        let (generation, owed) = match writing.await {
            Ok(generation) => (generation, None),
            // what the store can't take now is the next owner's to give it. what this one does
            // beside it needs no store.
            Err(EngineError::Transport(error)) => (None, Some(error)),
            Err(error) => return Err(error),
        };
        if owed.is_none() {
            let generations = self.generations.clone();
            blocking(move || generations.clear_pending())
                .await
                .map_err(|source| EngineError::Io {
                    path: roots.clone(),
                    source,
                })?;
        }
        Ok(Ingested {
            generation,
            owed,
            _locked: locked,
            running: self.running,
        })
    }

    /// writes `rooted`, the set a build named, once the store has those of its `sources` it lacked.
    async fn write_named(
        &self,
        rooted: Option<Rooted>,
        sources: &[NamedSource],
        trace: &Trace,
        chain: &mut Chain,
    ) -> Result<Option<Generation>, EngineError> {
        let Some(mut rooted) = rooted else {
            return Ok(None);
        };
        let store_part: Vec<StorePath> = rooted.store_part().into_iter().collect();
        let mut valid = if store_part.is_empty() {
            BTreeSet::new()
        } else {
            self.store.hold(&self.hold, &store_part).await?
        };
        let added = add_named(&self.store, &self.dir, sources, &valid).await?;
        if !added.is_empty() {
            crate::added(trace, &self.dir, &added);
            valid = self.store.hold(&self.hold, &store_part).await?;
        }
        // what the store lost since the build named it isn't rooted.
        rooted.retain_held(|path| valid.contains(path));
        write_generation(
            &self.store,
            &self.dir,
            &self.generations,
            rooted,
            &valid,
            &self.hold,
            Steps::new(trace, chain),
        )
        .await
        .map(Some)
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

/// a span of a handed run's keep in an owner's trace, from `start` until its key's lock went at
/// `end`, under the run's output's name, released by `chain`. a name that isn't a unit's name,
/// which no backend gives a run, records none.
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
    warnings: Vec<String>,
    /// each keep made, by its run's output's name, from its start until its key's lock went, with
    /// when its parts ran where it kept a session.
    timed: Vec<(StoreName, u64, u64, Option<crate::warm::KeepParts>)>,
}

/// keeps each of `keeps` in its key's slot, in the worktree whose roots are `worktree`, with its
/// record in `database`. each is timed by the clock of the sessions directory its slot is in, and
/// its hashes' counters are read as `counters` says. a keep it can't make lets its key's lock go
/// as it is, for the next holder to give back.
fn keep_all(
    keeps: Vec<crate::HandedKeep>,
    (database, worktree): (&Database, &Path),
    counters: crate::warm::Counters,
) -> Kept {
    let bound = in_flight(shikumi_parallel::threads());
    keep_all_within(
        keeps,
        (database, worktree),
        counters,
        bound,
        (&crate::HandedKeep::prepare, &|_, _| {}),
    )
}

/// how one keep is walked and hashed: [`crate::HandedKeep::prepare`], or a test's stand-in.
type Prepare = dyn Fn(
        crate::HandedKeep,
        (&Database, &Path),
        (Option<&shikumi_stat::Clock>, crate::warm::Counters),
    ) -> io::Result<Option<crate::warm::Prepared>>
    + Sync;

/// what runs before the writer takes each batch, with the backlog and how many keeps are out.
type Hold<'a> = dyn Fn(&Backlog, usize) + 'a;

/// the most keeps a pass has hashing or hashed and waiting for the writer, for a pool of `threads`.
/// each thread can hash one while one it hashed waits, so the pool stays busy while the writer
/// keeps up, and what waits never grows with the pass, which at thousands of crates would hold
/// every prepared keep while the one writer lags.
fn in_flight(threads: usize) -> usize {
    threads.max(1).saturating_mul(2)
}

/// how many prepared keeps wait for the writer, and the most that ever have.
#[derive(Debug, Default)]
struct Backlog {
    waiting: std::sync::atomic::AtomicUsize,
    most: std::sync::atomic::AtomicUsize,
}

/// [`keep_all`], with at most `bound` keeps hashing or waiting at once, each made by `prepare`.
/// `hold` is called before the writer takes each batch, with the backlog and how many keeps it has
/// started and not taken. a panic in any keep's `prepare` is this call's panic, raised once every
/// keep it started has ended.
fn keep_all_within(
    keeps: Vec<crate::HandedKeep>,
    (database, worktree): (&Database, &Path),
    counters: crate::warm::Counters,
    bound: usize,
    (prepare, hold): (&Prepare, &Hold<'_>),
) -> Kept {
    use std::sync::atomic::Ordering;
    let mut kept = Kept::default();
    let mut clocks: std::collections::HashMap<std::path::PathBuf, shikumi_stat::Clock> =
        std::collections::HashMap::new();
    for keep in &keeps {
        if let std::collections::hash_map::Entry::Vacant(vacant) =
            clocks.entry(keep.slots().to_owned())
        {
            match crate::warm::clock_in(vacant.key()) {
                Ok(clock) => {
                    vacant.insert(clock);
                }
                Err(error) => kept
                    .warnings
                    .push(format!("keeping the runs' sessions: {error}")),
            }
        }
    }
    // each keep is walked and hashed beside the others on the data-parallel pool, and sent here as
    // it's readied. this thread writes them in the order they came and lets each one's keys go, so
    // a key goes soon after its own hash, whatever the rest of the pass still has to hash or write.
    let (sender, readied) = std::sync::mpsc::channel();
    let backlog = Backlog::default();
    // this thread, which isn't one of the pool's, starts each keep's hashing on the pool and
    // writes. it starts a keep only while fewer than `bound` are hashing or waiting, and one more
    // for each it takes, so no pool thread ever waits on it. the scope waits for every hashing
    // before it returns.
    shikumi_parallel::rayon::in_place_scope(|scope| {
        let (clocks, backlog) = (&clocks, &backlog);
        let start = |keep: crate::HandedKeep| {
            let sender = sender.clone();
            scope.spawn(move |_| {
                let (name, start_ns) = (keep.name().clone(), monotonic_ns());
                let clock = clocks.get(keep.slots());
                // a panic is sent like a result, since the writer waits for one from every keep
                // it started, and holds a sender of its own while it may start more.
                let prepared = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    prepare(keep, (database, worktree), (clock, counters))
                }));
                // counted before it's sent, so the writer never takes one it hasn't counted.
                let waiting = backlog.waiting.fetch_add(1, Ordering::AcqRel) + 1;
                backlog.most.fetch_max(waiting, Ordering::AcqRel);
                // the receiver lives until the last keep it started is taken.
                let _ = sender.send((name, start_ns, prepared));
            });
        };
        let mut keeps = keeps.into_iter();
        let mut out = 0;
        for keep in keeps.by_ref().take(bound.max(1)) {
            start(keep);
            out += 1;
        }
        // everything readied while the last keeps were written goes next, in transactions each
        // bounded by the late bound, since a build may be waiting on any one key.
        while out > 0 {
            hold(backlog, out);
            let Ok(first) = readied.recv() else {
                break;
            };
            let batch: Vec<_> = std::iter::once(first).chain(readied.try_iter()).collect();
            backlog.waiting.fetch_sub(batch.len(), Ordering::AcqRel);
            out -= batch.len();
            // the next keeps hash while this batch is written.
            for keep in keeps.by_ref().take(batch.len()) {
                start(keep);
                out += 1;
            }
            let mut prepared = Vec::new();
            let mut waiting = Vec::new();
            for (name, start_ns, made) in batch {
                // raised here, the scope still waits for every keep started before it returns
                // the panic. each held key's lock goes as its keep is dropped.
                let made = made.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                match made {
                    Ok(Some(keep)) => {
                        prepared.push(keep);
                        waiting.push((name, start_ns));
                    }
                    // a slot given back has let its key go.
                    Ok(None) => kept.timed.push((name, start_ns, monotonic_ns(), None)),
                    Err(error) => kept
                        .warnings
                        .push(format!("keeping a run's session: {error}")),
                }
            }
            match crate::warm::keep_prepared(database, prepared, shikumi_trace::SCHEDULING_BOUND_NS)
            {
                Ok(made) => {
                    for ((name, start_ns), (reused, parts)) in waiting.into_iter().zip(made) {
                        kept.reused = kept.reused.saturating_add(reused);
                        kept.timed
                            .push((name, start_ns, parts.writeback.1, Some(parts)));
                    }
                }
                Err(error) => kept
                    .warnings
                    .push(format!("keeping the runs' sessions: {error}")),
            }
        }
    });
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    // however far the writer falls behind, the pass holds no more prepared keeps than its bound.
    // the writer waits each time until every keep it started is prepared, which with no bound would
    // be every keep of the pass.
    #[test]
    fn prepared_keeps_waiting_for_the_writer_stay_within_the_bound() {
        use std::sync::atomic::Ordering;
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (sessions, worktree) = (
            directory.path().join("sessions"),
            directory.path().join("roots"),
        );
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let keeps: Vec<crate::HandedKeep> = (1..=16u8)
            .map(|byte| {
                let key = shikumi_derivation::Sha256::from_bytes([byte; 32]);
                crate::HandedKeep::planted(&sessions, key, &[1])
            })
            .collect();
        let (total, bound) = (keeps.len(), 3);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        let backlog_seen = std::sync::atomic::AtomicUsize::new(0);
        let kept = keep_all_within(
            keeps,
            (&database, &worktree),
            crate::warm::Counters::Unread,
            bound,
            (&crate::HandedKeep::prepare, &|backlog, out| {
                while backlog.waiting.load(Ordering::Acquire) < out {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the pool never prepared the keeps it was given"
                    );
                    std::thread::yield_now();
                }
                backlog_seen.fetch_max(backlog.most.load(Ordering::Acquire), Ordering::AcqRel);
            }),
        );
        assert_eq!(kept.timed.len(), total, "{:?}", kept.warnings);
        let most = backlog_seen.load(Ordering::Acquire);
        assert!(
            most <= bound,
            "{most} prepared keeps waited for the writer at once, past the bound of {bound}"
        );
        assert_eq!(
            most, bound,
            "the pool hashed fewer keeps than the bound lets it"
        );
    }

    // a keep whose hashing panics makes the pass panic once its other keeps are done, and no key's
    // lock outlives it. the pass runs on a thread of its own, so a pass that waits forever for the
    // panicked keep fails the test rather than hanging it.
    #[test]
    fn a_keep_whose_hashing_panics_ends_the_pass_with_its_panic() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (sessions, worktree) = (
            directory.path().join("sessions"),
            directory.path().join("roots"),
        );
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let keys: Vec<_> = (1..=4u8)
            .map(|byte| shikumi_derivation::Sha256::from_bytes([byte; 32]))
            .collect();
        let keeps: Vec<crate::HandedKeep> = keys
            .iter()
            .map(|&key| crate::HandedKeep::planted(&sessions, key, &[1]))
            .collect();
        let planted = keeps[1].name().clone();
        let (ended, end) = std::sync::mpsc::channel();
        let passing = worktree.clone();
        let _pass = std::thread::spawn(move || {
            let prepare = move |keep: crate::HandedKeep,
                                at: (&Database, &Path),
                                clock: (Option<&shikumi_stat::Clock>, crate::warm::Counters)| {
                if *keep.name() == planted {
                    panic!("a planted panic in a keep's hashing");
                }
                keep.prepare(at, clock)
            };
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                keep_all_within(
                    keeps,
                    (&database, &passing),
                    crate::warm::Counters::Unread,
                    2,
                    (&prepare, &|_, _| {}),
                )
            }));
            let _ = ended.send(
                ran.err()
                    .and_then(|panic| panic.downcast_ref::<&str>().map(|text| (*text).to_owned())),
            );
        });
        let panicked = end
            .recv_timeout(std::time::Duration::from_secs(60))
            .expect("the pass never ended after a keep's hashing panicked");
        assert_eq!(
            panicked.as_deref(),
            Some("a planted panic in a keep's hashing")
        );
        for key in keys {
            assert!(
                crate::warm::try_key_lock(&sessions, &key.to_hex())
                    .unwrap()
                    .is_some(),
                "{key:?}'s lock outlived the pass"
            );
        }
    }

    // each key's lock goes once its own keep is written, whatever the rest of the pass still has to
    // hash. beside a slow keep, a quick one's key is free while the slow one's is still held.
    #[test]
    fn a_quick_keep_lets_its_key_go_before_a_slow_one_beside_it_is_done() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (sessions, worktree) = (
            directory.path().join("sessions"),
            directory.path().join("roots"),
        );
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let (slow, quick) = (
            shikumi_derivation::Sha256::from_bytes([1; 32]),
            shikumi_derivation::Sha256::from_bytes([2; 32]),
        );
        let keeps = vec![
            crate::HandedKeep::planted(&sessions, slow, &[256 << 20]),
            crate::HandedKeep::planted(&sessions, quick, &[1]),
        ];
        std::thread::scope(|scope| {
            let keeping = scope
                .spawn(|| keep_all(keeps, (&database, &worktree), crate::warm::Counters::Unread));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            loop {
                if crate::warm::try_key_lock(&sessions, &quick.to_hex())
                    .unwrap()
                    .is_some()
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the quick keep never let its key go"
                );
                std::thread::yield_now();
            }
            assert!(
                crate::warm::try_key_lock(&sessions, &slow.to_hex())
                    .unwrap()
                    .is_none(),
                "the quick keep's key went only once the slow keep beside it was done"
            );
            let kept = keeping.join().unwrap();
            assert_eq!(kept.warnings, Vec::<String>::new());
        });
    }

    /// whether a taker is blocked on the lock at `path`, as the kernel's lock table lists one. a
    /// planted holder lets go only once the taker it plants for is waiting, so the wait is certain
    /// whatever the machine's load.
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

    // a begin that no owner holds the lock against still waits for the blocking pool to take it.
    // what waits behind the begin names that wait as a queue for ingest ending at the grant, or it
    // starts later than its reasons say. a begin after the grant still names nothing.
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
            .block_on(handing.begin(Steps::new(&trace, &mut first)))
            .unwrap();
        let returned = monotonic_ns();
        shikumi_testing::runtime()
            .block_on(handing.begin(Steps::new(&trace, &mut after)))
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
    // the first waited. a begin after the grant waited for nothing and names nothing.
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
                        handing.begin(Steps::new(&trace, &mut first)),
                        handing.begin(Steps::new(&trace, &mut second)),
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
            .block_on(handing.begin(Steps::new(&trace, &mut after)))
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

    // a generation written where the store may be asked is named by what the write did. the first
    // adds its store tree and registers the root, a `rooting` step. a second whose store part is
    // the first's, with other local outputs, is a link and its lists, `rooting-files`.
    #[test]
    fn a_write_that_may_ask_the_store_is_named_by_whether_it_did() {
        use shikumi_derivation::{NarNode, References};
        use shikumi_transport::{MemoryHold, MemoryStore};

        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let stored = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-stored").unwrap();
        store.insert(stored.clone(), BTreeSet::new(), Vec::new());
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
            let outputs = BTreeSet::from([path.clone(), stored.clone()]);
            let rooted = Rooted::listed(outputs, BTreeSet::from([path]));
            let trace = Trace::start();
            let mut chain = Chain::start();
            shikumi_testing::runtime()
                .block_on(write_generation(
                    &store,
                    &dir,
                    &generations,
                    rooted,
                    &BTreeSet::new(),
                    &hold,
                    Steps::new(&trace, &mut chain),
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
