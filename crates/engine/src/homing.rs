//! the downloads of a build in the owned sandbox. each is fetched into the directory the user's
//! builds share, checked there, and handed to the cache once the build's units are done.
//! docs/architecture/memory-root.md, under Downloads, says who holds one meanwhile.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use shikumi_cache::{Cached, Claim, Claimed, Downloads, Held};
use shikumi_derivation::{Ingestion, StoreDerivation, StorePath};
use shikumi_parallel::blocking;
use shikumi_state::StateDir;
use shikumi_state::memory::{Root, Work};
use shikumi_trace::{Chain, Step, Trace};
use shikumi_transport::StoreTransport;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::fetch::{FetchError, Resolver, fetch, gives};
use crate::gaps::Gaps;
use crate::inputs::Placing;
use crate::{Core, EngineError};

/// what a download that declares no size may take in memory. crates.io refuses a crate past 10 MiB
/// unless its team raises that crate's limit. one past this goes to disk.
const SHARE: u64 = 64 << 20;

/// where a user's builds put what they download, and how they find who serves it.
#[derive(Debug, Clone)]
pub struct Fetching {
    /// on the memory filesystem, for a build that works there.
    pub memory: Option<Downloads>,
    pub disk: Downloads,
    pub resolver: Resolver,
}

impl Fetching {
    /// downloads in `dir` on disk alone, resolving names as this machine does.
    pub fn on_disk(dir: impl Into<PathBuf>) -> Self {
        Self {
            memory: None,
            disk: Downloads::on_disk(dir),
            resolver: Resolver::host(),
        }
    }

    /// the downloads of the user whose state is in `state` and whose memory root is `root`, for a
    /// build placed at `work`. one placed on disk, for want of memory, downloads there too.
    pub fn of(state: &StateDir, root: Option<&Root>, work: &Work) -> Self {
        let mut fetching = Self::on_disk(state.fetches());
        if let (Some(root), Work::InMemory { .. }) = (root, work) {
            let (dir, bound) = root.fetches();
            fetching.memory = Some(Downloads::in_memory(dir, bound));
        }
        fetching
    }

    /// every directory the downloads of the user whose state is in `state` and whose memory root is
    /// `root` can be in, for an owner to land from and sweep.
    pub fn every(state: &StateDir, root: Option<&Root>) -> Vec<Downloads> {
        let memory = root.map(|root| {
            let (dir, bound) = root.fetches();
            Downloads::in_memory(dir, bound)
        });
        memory
            .into_iter()
            .chain([Downloads::on_disk(state.fetches())])
            .collect()
    }
}

/// a build's downloads, whole and held.
#[derive(Debug, Default)]
pub(crate) struct Downloaded {
    /// a row for each, naming its copy where it was downloaded.
    pub(crate) rows: Vec<Cached>,
    /// how many waited until none of the build's compilers ran.
    pub(crate) waited: usize,
    held: Vec<Held>,
}

impl Downloaded {
    /// lets the downloads go, once a row names each.
    pub(crate) fn release(self) {
        drop(self.held);
    }
}

/// when a download that has to wait for the build's compilers goes on to wait for a gap in them.
struct Quiet {
    idle: watch::Receiver<bool>,
    asked: watch::Receiver<bool>,
}

impl Quiet {
    /// waits until the run has nothing else going, or a unit that's running asks for a download. a
    /// run that's gone waits for nothing.
    async fn comes(&mut self) {
        tokio::select! {
            _ = self.idle.wait_for(|idle| *idle) => {}
            _ = self.asked.wait_for(|asked| *asked) => {}
        }
    }
}

struct One {
    row: Cached,
    held: Held,
    chain: Chain,
}

/// what a build's downloads need beside the engine.
pub(crate) struct Homing<'a> {
    pub(crate) trace: &'a Arc<Trace>,
    pub(crate) gaps: &'a Arc<Gaps>,
    /// tells the units that read each path its row, which says where it is.
    pub(crate) found: &'a (dyn Fn(Cached) + Sync),
    /// whether the run has nothing else going, which a download that has to wait waits for.
    pub(crate) idle: watch::Receiver<bool>,
    /// what released the first downloads.
    pub(crate) chain: Chain,
}

/// downloads each of `fetches` that's in `first`, and each other as a unit asks for it on `asks`,
/// until `over` says no unit is left. each path is sent to `placing` once it's whole, so a unit
/// waits for the ones it reads and no others.
pub(crate) async fn download<T>(
    core: &Arc<Core<T>>,
    fetches: HashMap<StorePath, StoreDerivation>,
    first: BTreeSet<StorePath>,
    mut asks: mpsc::Receiver<StorePath>,
    mut over: oneshot::Receiver<()>,
    mut placing: Placing,
    homing: Homing<'_>,
) -> Result<Downloaded, EngineError>
where
    T: StoreTransport + Send + Sync + 'static,
{
    // a download waits on the network far more than it works, so more run than there are cores.
    let room = Arc::new(tokio::sync::Semaphore::new(2 * shikumi_parallel::threads()));
    let waited = Arc::new(AtomicUsize::new(0));
    // a unit that asks as it runs keeps the run going, so what waits for the run to have nothing
    // else going would wait on it forever.
    let running_asks = watch::channel(false).0;
    let mut tasks: JoinSet<Result<One, EngineError>> = JoinSet::new();
    let mut started = HashSet::new();
    let mut downloaded = Downloaded::default();
    let mut start = |path: StorePath, tasks: &mut JoinSet<_>| {
        if !started.insert(path.clone()) {
            return;
        }
        let Some(drv) = fetches.get(&path).cloned() else {
            return;
        };
        let (core, room, waited) = (Arc::clone(core), Arc::clone(&room), Arc::clone(&waited));
        let (trace, gaps) = (Arc::clone(homing.trace), Arc::clone(homing.gaps));
        let mut chain = homing.chain.clone();
        let mut quiet = Quiet {
            idle: homing.idle.clone(),
            asked: running_asks.subscribe(),
        };
        tasks.spawn(async move {
            let _place = room.acquire().await.expect("nothing closes the room");
            let one = one(&core, &path, &drv, &gaps, &mut quiet, &waited);
            let (row, held) = trace.time_step(&mut chain, Step::Build, None, one).await?;
            Ok(One { row, held, chain })
        });
    };
    for path in first {
        start(path, &mut tasks);
    }
    loop {
        tokio::select! {
            Some(path) = asks.recv() => {
                running_asks.send_replace(true);
                start(path, &mut tasks);
            }
            Some(joined) = tasks.join_next() => {
                let One { row, held, chain } = match joined {
                    Ok(one) => one?,
                    Err(error) => std::panic::resume_unwind(error.into_panic()),
                };
                (homing.found)(row.clone());
                let told: Option<watch::Sender<Option<Chain>>> = placing.take(&row.path);
                if let Some(told) = told {
                    told.send_replace(Some(chain));
                }
                downloaded.rows.push(row);
                downloaded.held.push(held);
            }
            _ = &mut over => break,
        }
    }
    downloaded.waited = waited.load(Ordering::Relaxed);
    Ok(downloaded)
}

/// one path, downloaded by this build or another, with its row and its hold. it's in memory where
/// it's one file that fits there. otherwise it's on disk, once none of the build's compilers runs.
async fn one<T: StoreTransport>(
    core: &Core<T>,
    path: &StorePath,
    drv: &StoreDerivation,
    gaps: &Gaps,
    quiet: &mut Quiet,
    waited: &AtomicUsize,
) -> Result<(Cached, Held), EngineError> {
    let fetching = &core.fetching;
    // a program can be held to a size only one file at a time, so what gives a directory could pass
    // whatever is reserved for it in memory.
    let one_file = drv
        .fixed()
        .is_some_and(|declared| declared.ingestion == Ingestion::Flat);
    if let Some(memory) = &fetching.memory
        && one_file
        && let Some(done) = into(core, path, drv, memory).await?
    {
        return Ok(done);
    }
    waited.fetch_add(1, Ordering::Relaxed);
    quiet.comes().await;
    let _gap = gaps.gap().await;
    Ok(into(core, path, drv, &fetching.disk)
        .await?
        .expect("a directory with no bound has room for any download"))
}

/// what `drv` fetches, whole in `claim`'s place in `downloads`, or none where it's too large for
/// it.
async fn fetched<T: StoreTransport>(
    core: &Core<T>,
    drv: &StoreDerivation,
    downloads: &Downloads,
    claim: Claim,
) -> Result<Option<Held>, EngineError> {
    let owned = core.owned.as_ref().expect("only an owned build downloads");
    let closure = core
        .closures
        .known(drv.input_sources())
        .ok_or_else(|| {
            EngineError::Plan(format!(
                "{}'s program names tools the plan doesn't say the references of",
                drv.name()
            ))
        })?
        .iter()
        .map(|path| (path.clone(), PathBuf::from(core.dir.display(path))))
        .collect();
    let fetched = fetch(
        owned.sandbox(),
        &core.dir,
        drv,
        closure,
        &core.fetching.resolver,
        claim.into_dir(),
        downloads.most(SHARE),
    )
    .await;
    let from = match fetched {
        Ok(from) => from,
        Err(FetchError::TooLarge { .. }) => return Ok(None),
        Err(error) => return Err(EngineError::Fetch(error)),
    };
    let at = from.clone();
    blocking(move || claim.whole(&from))
        .await
        .map(Some)
        .map_err(|source| EngineError::Io { path: at, source })
}

/// `path` in `downloads`, or none where it doesn't fit there.
async fn into<T: StoreTransport>(
    core: &Core<T>,
    path: &StorePath,
    drv: &StoreDerivation,
    downloads: &Downloads,
) -> Result<Option<(Cached, Held)>, EngineError> {
    let declared = *drv
        .fixed()
        .ok_or_else(|| EngineError::Fetch(FetchError::Undeclared(drv.path().clone())))?;
    let at = PathBuf::from(path.base_name());
    let io = |source| EngineError::Io {
        path: at.clone(),
        source,
    };
    let held = loop {
        let claimed = {
            let (downloads, path) = (downloads.clone(), path.clone());
            blocking(move || downloads.claim(&path, SHARE)).await
        };
        match claimed.map_err(io)? {
            Claimed::NoRoom => return Ok(None),
            // a power cut can leave a tree on disk whose bytes never reached it.
            Claimed::There(held) => {
                let downloads = downloads.clone();
                let checked = blocking(move || {
                    if gives(&held.tree, &declared)? {
                        return Ok(Some(held));
                    }
                    downloads.discard(held).map(|()| None)
                });
                if let Some(held) = checked.await.map_err(io)? {
                    break held;
                }
            }
            Claimed::Mine(claim) => {
                let Some(held) = fetched(core, drv, downloads, claim).await? else {
                    return Ok(None);
                };
                break held;
            }
        }
    };
    let path = path.clone();
    blocking(move || {
        let row = held.row(path)?;
        Ok((row, held))
    })
    .await
    .map(Some)
    .map_err(io)
}
