//! the store transport over the daemon's worker protocol, the one programmatic interface CppNix,
//! Determinate Nix and Lix share, over a unix socket or `ssh-ng`. it owns the two connection pools
//! and how each batch maps onto requests. both are described in
//! docs/architecture/store-transport.md.

mod connection;
mod hold;
#[cfg(feature = "trust-probes")]
mod probes;
mod served;
pub(crate) mod wire;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use shikumi_derivation::{NarNode, OutputName, StoreDerivation, StoreDir, StorePath};
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use self::connection::{Connection, Hello, Pool, Pooled, Writer};
use self::wire::{BuildResult, Encoder, op};
use crate::jobs::join_all;
use crate::logs::Logs;
use crate::nar::{Lazy, Verified};
use crate::{
    Answer, BuildTarget, Checked, GcRoot, NarReader, PathInfo, SourceNar, StoreTransport, Told,
    TransportError, Trust,
};

pub use self::connection::{Endpoint, LOCAL_SOCKET};
pub use self::hold::WorkerHold;
pub use self::served::{Connections, OpenedConnection, Procfs, Served, UnreadProcess};

/// the fewest paths worth a connection the pool already has open to itself. below this a split
/// costs a daemon worker's turn more than the parallel replies save.
const CHUNK: usize = 256;
/// the fewest paths worth opening a connection for. a new connection costs a handshake and a daemon
/// process of its own (docs/architecture/execution.md, "Across the exec"), far more than the daemon
/// spends answering an edit's few hundred paths, so a batch spreads over new connections only when
/// it's this large.
const FRESH: usize = 4096;
/// how much of a NAR goes into one frame. an add is bound by the daemon hashing the NAR, and
/// docs/records/frame-size.md measured which frame sizes add at the same speed.
const FRAME: usize = 64 * 1024;

#[derive(Debug)]
pub struct WorkerStore {
    operations: Arc<Pool>,
    /// NAR reads have a pool of their own. an add whose sources are NARs read from this store holds
    /// one connection of each, and with one pool a batch of such adds could hold every connection
    /// while each waits for another.
    nars: Arc<Pool>,
    /// what the daemon said of itself in the first handshake any connection made.
    hello: Arc<OnceLock<Hello>>,
    /// set once [`StoreTransport::open`] has opened the store's first connections.
    opened: tokio::sync::OnceCell<()>,
    /// the rest of the operations pool, opening after [`StoreTransport::open`] returns.
    filling: OnceLock<Filling>,
    /// which await each add in flight is at, for [`WorkerStore::watching`].
    stages: Arc<AddStages>,
    /// how much of a NAR goes into one frame, [`FRAME`] unless [`WorkerStore::with_frame`] set it.
    frame: usize,
    /// when each connection either pool opened was opened, for [`WorkerStore::connections`].
    openings: Arc<served::Openings>,
    /// the process's connections to daemons here, which [`WorkerStore::connections`] pairs the
    /// daemon's processes against. none over `ssh-ng`.
    local: Option<Arc<served::Local>>,
    /// where [`WorkerStore::connections`] reads the daemon's processes.
    procfs: Arc<served::Procfs>,
}

/// the task opening the rest of a store's operations pool. dropped with its store, it's aborted,
/// which ends each greet still unanswered and closes its connection.
#[derive(Debug)]
struct Filling(tokio::task::JoinHandle<()>);

impl Drop for Filling {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// how many of a store's adds are at each await, so a run that hangs can say which await an add
/// sits in. it reports and decides nothing. an add pays a relaxed atomic add and subtract per
/// stage.
#[derive(Debug, Default)]
struct AddStages {
    /// waiting for an operations slot.
    acquiring: std::sync::atomic::AtomicUsize,
    /// sending their stream.
    sending: std::sync::atomic::AtomicUsize,
    /// waiting on the daemon's reply, which starts as the stream does.
    reading: std::sync::atomic::AtomicUsize,
    /// inside sending: waiting on a source's NAR for bytes, its opening included.
    source: std::sync::atomic::AtomicUsize,
    /// inside sending: waiting on the connection to take a frame.
    writing: std::sync::atomic::AtomicUsize,
    /// every byte of every add's NAR frames handed to a connection.
    bytes: std::sync::atomic::AtomicU64,
}

/// an add's stay in one stage, ended when it's dropped, so an add dropped part way counts nowhere.
struct InStage<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> InStage<'a> {
    fn enter(stage: &'a std::sync::atomic::AtomicUsize) -> Self {
        stage.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self(stage)
    }
}

impl Drop for InStage<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// a store's adds and operations slots as they stand, from [`Watching::now`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AddsNow {
    pub acquiring: usize,
    pub sending: usize,
    pub reading: usize,
    /// of those sending, the ones waiting on a source's bytes.
    pub source: usize,
    /// of those sending, the ones waiting on their connection to take a frame.
    pub writing: usize,
    /// NAR bytes the store's adds have handed their connections, all told.
    pub bytes: u64,
    /// operations slots no operation holds.
    pub free_slots: usize,
    /// open connections waiting in the operations pool.
    pub idle: usize,
}

/// a read-only view of a [`WorkerStore`]'s adds, which outlives no store state it reads.
#[derive(Debug, Clone)]
pub struct Watching {
    stages: Arc<AddStages>,
    operations: Arc<Pool>,
}

impl Watching {
    pub fn now(&self) -> AddsNow {
        use std::sync::atomic::Ordering::Relaxed;
        AddsNow {
            acquiring: self.stages.acquiring.load(Relaxed),
            sending: self.stages.sending.load(Relaxed),
            reading: self.stages.reading.load(Relaxed),
            source: self.stages.source.load(Relaxed),
            writing: self.stages.writing.load(Relaxed),
            bytes: self.stages.bytes.load(Relaxed),
            free_slots: self.operations.free_slots(),
            idle: self.operations.idle(),
        }
    }
}

impl WorkerStore {
    /// a store that opens nothing until [`StoreTransport::open`] or its first operation, so a
    /// command that finds it needs no daemon never starts one. at most `connections` operations
    /// and `connections` NAR reads run at once, and more wait for a slot. `store_dir` must be the
    /// daemon's store, since every path is computed against it. it reads no process of this
    /// machine's until [`WorkerStore::with_procfs`] gives it the procfs its binary made.
    pub fn new(endpoint: Endpoint, store_dir: StoreDir, connections: NonZeroUsize) -> Self {
        Self::among(
            endpoint,
            store_dir,
            connections,
            (served::Local::process(), served::Procfs::nowhere()),
        )
    }

    /// this store with the daemon's processes read from `procfs`, as its binary made it.
    pub fn with_procfs(mut self, procfs: served::Procfs) -> Self {
        self.procfs = Arc::new(procfs);
        self
    }

    /// [`WorkerStore::new`], its connections to a daemon here counted in `local` rather than the
    /// process's, and the daemon's processes read from `procfs` rather than this machine's, so a
    /// test's stores share nothing with another's and read no real process.
    pub(crate) fn among(
        endpoint: Endpoint,
        store_dir: StoreDir,
        connections: NonZeroUsize,
        (local, procfs): (Arc<served::Local>, served::Procfs),
    ) -> Self {
        let shared = connection::Shared::new(local);
        let (hello, openings) = (shared.hello.clone(), shared.openings.clone());
        let local = matches!(endpoint, Endpoint::Socket(_)).then(|| shared.local.clone());
        Self {
            operations: Arc::new(Pool::new(
                endpoint.clone(),
                store_dir.clone(),
                connections,
                shared.clone(),
            )),
            nars: Arc::new(Pool::new(endpoint, store_dir, connections, shared)),
            hello,
            opened: tokio::sync::OnceCell::new(),
            filling: OnceLock::new(),
            stages: Arc::default(),
            frame: FRAME,
            openings,
            local,
            procfs: Arc::new(procfs),
        }
    }

    /// the connections the store opened since this was last asked, with the daemon process that
    /// served each one still open where it could be told apart, and this process's scheduling
    /// class. it lists every process in procfs, so a build or an owner asks it only for a trace
    /// it keeps. over `ssh-ng` no process here served them.
    pub async fn connections(&self) -> served::Connections {
        let (openings, local, procfs) = (
            self.openings.clone(),
            self.local.clone(),
            self.procfs.clone(),
        );
        shikumi_parallel::blocking(move || {
            served::read(&procfs, std::process::id(), &openings, local.as_deref())
        })
        .await
    }

    /// this store with `bytes` of a NAR in each frame its adds send, for a measurement that sets
    /// the size. every other caller keeps [`FRAME`].
    pub fn with_frame(mut self, bytes: NonZeroUsize) -> Self {
        self.frame = bytes.get();
        self
    }

    /// what the store's adds are waiting on, as a run that hangs reports it.
    pub fn watching(&self) -> Watching {
        Watching {
            stages: self.stages.clone(),
            operations: self.operations.clone(),
        }
    }

    /// [`WorkerStore::new`], opened.
    pub async fn connect(
        endpoint: Endpoint,
        store_dir: StoreDir,
        connections: NonZeroUsize,
    ) -> Result<Self, TransportError> {
        let store = Self::new(endpoint, store_dir, connections);
        store.open().await?;
        Ok(store)
    }

    pub fn endpoint(&self) -> &Endpoint {
        self.operations.endpoint()
    }

    /// what the daemon said of itself, once a connection has opened.
    fn hello(&self) -> &Hello {
        self.hello
            .get()
            .expect("a store is asked about its daemon only once it has opened a connection")
    }

    /// the daemon's version as its handshake gives it, such as `2.35.3` or `2.95.4`. the store
    /// has to be open.
    pub fn daemon_version(&self) -> &str {
        &self.hello().daemon_version
    }

    /// the protocol version both ends speak, such as `1.37`. the store has to be open.
    pub fn protocol(&self) -> String {
        format!("1.{}", self.hello().minor)
    }

    fn dir(&self) -> &StoreDir {
        &self.operations.dir
    }

    /// closes every connection and waits for each daemon worker to hang up, so whatever it held
    /// for this client, such as temporary roots on the paths it added, is released by the time
    /// this returns. a NAR reader still being read keeps its own connection until it's dropped.
    pub async fn close(self) -> Result<(), TransportError> {
        self.operations.close_idle().await?;
        self.nars.close_idle().await
    }

    /// every valid path in the store, from one request the daemon answers with one database
    /// query. `nix path-info --all` follows the same query with a path-info round trip per path to
    /// sort its output. it isn't on [`StoreTransport`] because nothing the core does needs the
    /// whole store, and only measurements do. the list comes in the daemon's order, unsorted,
    /// since at millions of paths a caller that only counts them shouldn't pay for a set.
    pub async fn query_all_valid(&self) -> Result<Vec<StorePath>, TransportError> {
        let dir = self.dir();
        let mut connection = self.operations.acquire().await?;
        connection.writer.message.u64(op::QUERY_ALL_VALID_PATHS);
        connection.writer.flush().await?;
        connection
            .reader
            .finish_work("query all valid paths")
            .await?;
        let valid = connection.reader.decoder.paths(dir).await?;
        connection.release();
        Ok(valid)
    }

    /// sends one `AddMultipleToStore`: a count, then each path's info and exactly its NAR's bytes,
    /// all inside one framed stream, in an order where references come first.
    ///
    /// a source's NAR opens only when it's first read, which for a NAR read from a daemon is a
    /// round trip. so while one NAR streams, the next ones are opened and their first bytes read.
    /// the stream never waits for that. whatever is still opening when the current NAR ends
    /// carries on when its turn comes, since a reader keeps its own progress.
    async fn add_paths(&self, items: Vec<Added<'_>>) -> Result<(), TransportError> {
        if items.is_empty() {
            return Ok(());
        }
        let order = reference_order(&items)?;
        let mut items: Vec<Option<Added<'_>>> = items.into_iter().map(Some).collect();
        let mut queue: VecDeque<Queued<'_>> = order
            .into_iter()
            .map(|index| Queued {
                added: items[index].take().expect("each item is sent once"),
                head: None,
            })
            .collect();
        let dir = self.dir();
        let acquiring = InStage::enter(&self.stages.acquiring);
        let mut connection = self.operations.acquire().await?;
        drop(acquiring);
        let sending = InStage::enter(&self.stages.sending);
        let reading = InStage::enter(&self.stages.reading);
        connection
            .writer
            .message
            .u64(op::ADD_MULTIPLE_TO_STORE)
            // no repair, and signatures checked. an untrusted client gets both anyway.
            .u64(0)
            .u64(0);
        connection.writer.send().await?;
        let Connection { reader, writer, .. } = &mut *connection;
        let write = async {
            let mut header = Encoder::default();
            header.u64(queue.len() as u64);
            writer.frame(&header.bytes).await?;
            let mut buffer = vec![0; self.frame];
            while let Some(current) = queue.pop_front() {
                let send = send(writer, dir, &mut header, &mut buffer, current, &self.stages);
                let ahead = prime(queue.iter_mut().take(AHEAD), self.frame);
                tokio::pin!(send, ahead);
                let mut primed = false;
                loop {
                    tokio::select! {
                        sent = &mut send => {
                            sent?;
                            break;
                        }
                        opened = &mut ahead, if !primed => {
                            opened?;
                            primed = true;
                        }
                    }
                }
            }
            writer.frame(&[]).await?;
            let flushed = writer.flush().await;
            drop(sending);
            flushed
        };
        exchange(write, reader.finish_work("add paths")).await?;
        drop(reading);
        connection.release();
        Ok(())
    }

    /// splits a batch of paths into chunks and runs `operation` over every chunk at once, in this
    /// task. a chunk goes to a connection the pool has open when it holds [`CHUNK`] paths, and to
    /// a new one only when it holds [`FRESH`], so a batch never pays a handshake it can't win
    /// back. the chunks borrow the batch, so no path is copied to cross a task boundary.
    async fn fan_out<'a, T, F, O>(
        &self,
        paths: &'a [StorePath],
        operation: O,
    ) -> Result<Vec<T>, TransportError>
    where
        F: Future<Output = Result<T, TransportError>>,
        O: Fn(&'a [StorePath]) -> F,
    {
        let worth = (paths.len() / CHUNK)
            .min(self.operations.idle().max(paths.len() / FRESH))
            .clamp(1, self.operations.limit());
        let size = paths.len().div_ceil(worth).max(1);
        join_all(paths.chunks(size).map(operation).collect()).await
    }

    /// a failure in the daemon's words, one line each, with the `openings` of the logs they quote.
    fn failed(
        &self,
        operation: &'static str,
        lines: Vec<String>,
        openings: Box<[String]>,
    ) -> TransportError {
        TransportError::Daemon {
            endpoint: self.endpoint().to_string(),
            operation,
            message: lines.join("\n"),
            log: Vec::new(),
            openings,
        }
    }

    /// sends one `BuildPathsWithResults` for `targets` in `mode`, and returns each target's key
    /// with the result the daemon gave for it, and what the targets' builders printed.
    async fn build_results(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
        mode: Mode,
    ) -> Result<Answered, TransportError> {
        let dir = self.dir();
        // `<drv>!<output>,<output>`, the form `DerivedPath` takes on the wire from 1.30.
        let keys: Vec<String> = targets
            .iter()
            .map(|target| {
                let outputs: Vec<&str> = target.outputs.iter().map(OutputName::as_str).collect();
                format!("{}!{}", dir.display(&target.derivation), outputs.join(","))
            })
            .collect();
        let mut connection = self.operations.acquire().await?;
        match told {
            Some(told) => connection.build_with(told, keys.len() as u64).await?,
            // a daemon keeps what a connection told it for as long as the connection lasts, so an
            // untold build closes any told connection it's handed and takes another, a new one
            // once the told ones are gone.
            None => {
                while connection.told.is_some() {
                    drop(connection);
                    connection = self.operations.acquire().await?;
                }
            }
        }
        connection
            .writer
            .message
            .u64(op::BUILD_PATHS_WITH_RESULTS)
            .strings(keys.iter().map(String::as_str))
            .u64(mode as u64);
        connection.writer.flush().await?;
        let mut logs = Logs::of(
            targets
                .iter()
                .map(|target| dir.display(&target.derivation).to_string()),
        );
        connection.reader.finish_builds("build", &mut logs).await?;
        let minor = connection.minor;
        let decoder = &mut connection.reader.decoder;
        let mut results: HashMap<String, BuildResult> = HashMap::with_capacity(keys.len());
        for _ in 0..decoder.count().await? {
            let key = decoder.string().await?;
            results.insert(key, decoder.build_result(dir, minor).await?);
        }
        connection.release();
        Ok(Answered {
            keys,
            results,
            logs,
        })
    }

    /// each target's answer from what the daemon answered a build, or every failure among them.
    fn built_outputs(
        &self,
        targets: &[BuildTarget],
        Answered {
            keys,
            results,
            mut logs,
        }: Answered,
    ) -> Result<Vec<Answer>, TransportError> {
        let mut failures = Vec::new();
        let mut built = Vec::with_capacity(targets.len());
        for (target, key) in targets.iter().zip(&keys) {
            let Some(result) = results.get(key) else {
                failures.push(format!("{key}: no result"));
                continue;
            };
            let Some(did) = result.status.did() else {
                failures.push(result_line(key, result));
                continue;
            };
            let mut outputs = BTreeMap::new();
            for name in &target.outputs {
                match result.outputs.get(name.as_str()) {
                    Some(path) => {
                        outputs.insert(name.clone(), path.clone());
                    }
                    None => {
                        failures.push(format!("{key}: no path reported for output '{name}'"));
                    }
                }
            }
            built.push(Answer {
                outputs,
                did,
                log: logs
                    .take(&self.dir().display(&target.derivation).to_string())
                    .unwrap_or_default(),
            });
        }
        if failures.is_empty() {
            Ok(built)
        } else {
            Err(self.failed("build", failures, logs.openings()))
        }
    }
}

/// what the daemon answered one build request.
struct Answered {
    /// each target's key, in the targets' order.
    keys: Vec<String>,
    results: HashMap<String, BuildResult>,
    logs: Logs,
}

/// a build's mode as the worker protocol sends it. a check builds outputs that are already valid
/// again and compares the bytes, and the conformance checks hold every implementation to that.
/// the mode between them, a repair, is one Shikumi never asks for.
#[derive(Debug, Clone, Copy)]
enum Mode {
    Normal = 0,
    Check = 2,
}

impl StoreTransport for WorkerStore {
    type Hold = WorkerHold;

    async fn trust(&self) -> Result<Trust, TransportError> {
        self.open().await?;
        Ok(self.hello().trust)
    }

    /// opens the connections a build takes first, side by side: two for operations, one of which
    /// its hold keeps for good (see [`StoreTransport::hold`]), and one for NAR reads. it returns
    /// once they're open, and the rest of the operations pool opens in a task the store owns.
    /// docs/architecture/store-transport.md says why the pool opens this way.
    async fn open(&self) -> Result<(), TransportError> {
        self.opened
            .get_or_try_init(|| async {
                tokio::try_join!(self.operations.fill(2), self.nars.greet())?;
                let rest = self.operations.limit() - 1;
                if rest > 0 {
                    let operations = Arc::clone(&self.operations);
                    let _ = self.filling.set(Filling(tokio::spawn(async move {
                        // a greet that fails here is met again, and said, by the operation that
                        // then opens its own.
                        let _ = operations.fill(rest).await;
                    })));
                }
                Ok(())
            })
            .await
            .copied()
    }

    async fn options(&self) -> Result<crate::ClientOptions, TransportError> {
        crate::ClientOptions::read().await
    }

    fn local(&self) -> bool {
        match self.endpoint() {
            Endpoint::Socket(_) => true,
            Endpoint::Ssh(_) => false,
        }
    }

    /// one for each operations slot, since each operation holds a pooled connection to its end.
    fn operations(&self) -> Option<NonZeroUsize> {
        NonZeroUsize::new(self.operations.limit())
    }

    /// the local daemon's, reached at its usual socket, when every path is named in the store
    /// directory it keeps them in.
    fn local_roots(&self) -> Option<crate::LocalRoots> {
        let local = *self.endpoint() == Endpoint::local();
        (local && *self.dir() == StoreDir::default())
            .then(crate::LocalRoots::default_local)
            .flatten()
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        // a `.drv` is a text file addressed by its contents and references. the daemon checks the
        // address, and on registering it checks the output paths inside against its own
        // computation (`registerValidPath` in CppNix 2.35.3 `src/libstore/local-store.cc`).
        self.add_paths(
            derivations
                .iter()
                .map(|drv| Added::Derivation(drv))
                .collect(),
        )
        .await?;
        Ok(derivations.iter().map(|drv| drv.path().clone()).collect())
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        self.add_paths(sources.into_iter().map(Added::Source).collect())
            .await
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<Answer>, TransportError> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let answered = self.build_results(targets, told, Mode::Normal).await?;
        self.built_outputs(targets, answered)
    }

    async fn check(&self, targets: &[BuildTarget]) -> Result<Vec<Checked>, TransportError> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        // each target is a request of its own. in one request, a daemon gives up on the targets
        // left once one is found not to reproduce, and reports them as failures with no message,
        // as Lix 2.95.4 did in the conformance checks.
        let checks = targets
            .iter()
            .map(|target| self.build_results(std::slice::from_ref(target), None, Mode::Check));
        let (mut failures, mut openings) = (Vec::new(), Vec::new());
        let mut checked = Vec::with_capacity(targets.len());
        for (target, answered) in targets.iter().zip(join_all(checks.collect()).await?) {
            let Answered {
                keys,
                results,
                mut logs,
            } = answered;
            let key = &keys[0];
            let same = match results.get(key) {
                Some(result) if result.status == wire::BuildStatus::NotDeterministic => false,
                Some(result) if result.status.succeeded() => true,
                Some(result) => {
                    failures.push(result_line(key, result));
                    openings.extend(logs.openings());
                    continue;
                }
                None => {
                    failures.push(format!("{key}: no result"));
                    continue;
                }
            };
            checked.push(Checked {
                same,
                log: logs
                    .take(&self.dir().display(&target.derivation).to_string())
                    .unwrap_or_default(),
            });
        }
        if failures.is_empty() {
            Ok(checked)
        } else {
            Err(self.failed("check", failures, openings.into()))
        }
    }

    /// a temporary root per path on connections of the hold's own, then a validity query of each
    /// path on the connection that has its root. the daemon drops a connection's temporary roots
    /// when it closes, which is when the hold is dropped.
    ///
    /// the hold's first call takes each connection, idle from the pool or opened, and every later
    /// call keeps them. a large hold spreads over several. calls made
    /// at once go to the daemon together, as one request. a call that stops part way, by an error
    /// or by being dropped, leaves half a reply on it, so the hold refuses further calls. what it
    /// already holds stays held.
    async fn hold(
        &self,
        hold: &WorkerHold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        // as many connections as a validity query of these paths would open fresh, so a large
        // build's hold spreads over daemon processes and an edit's stays on one.
        let lanes = (paths.len() / FRESH).clamp(1, self.operations.limit());
        hold.grow(
            self.dir(),
            paths,
            lanes,
            || self.operations.take_unpooled(),
            self.endpoint(),
        )
        .await
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        let dir = self.dir();
        let valid = self
            .fan_out(paths, |chunk| async move {
                let mut connection = self.operations.acquire().await?;
                connection
                    .writer
                    .message
                    .u64(op::QUERY_VALID_PATHS)
                    .paths(dir, chunk.iter())
                    // don't substitute, since validity here means in this store now.
                    .u64(0);
                connection.writer.flush().await?;
                connection.reader.finish_work("query validity").await?;
                let valid: BTreeSet<StorePath> = connection.reader.decoder.paths(dir).await?;
                connection.release();
                Ok(valid)
            })
            .await?;
        Ok(valid.into_iter().flatten().collect())
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        let dir = self.dir();
        let infos = self
            .fan_out(paths, |chunk| async move {
                let mut connection = self.operations.acquire().await?;
                let Connection { reader, writer, .. } = &mut *connection;
                let write = async {
                    for path in chunk {
                        writer.message.u64(op::QUERY_PATH_INFO).path(dir, path);
                        writer.send().await?;
                    }
                    writer.flush().await
                };
                let read = async {
                    let mut infos = Vec::with_capacity(chunk.len());
                    for path in chunk {
                        reader.finish_work("query path info").await?;
                        if !reader.decoder.bool().await? {
                            return Err(self.failed(
                                "query path info",
                                vec![format!("'{}' isn't valid", dir.display(path))],
                                Box::default(),
                            ));
                        }
                        infos.push(reader.decoder.path_info(dir, path.clone()).await?);
                    }
                    Ok(infos)
                };
                let infos = exchange(write, read).await?;
                connection.release();
                Ok(infos)
            })
            .await?;
        Ok(infos.into_iter().flatten().collect())
    }

    fn read_nar(&self, info: &PathInfo) -> NarReader {
        let pool = self.nars.clone();
        let path = info.path.clone();
        let size = info.nar_size;
        let opening = async move {
            let mut connection = pool.acquire().await.map_err(io::Error::other)?;
            connection
                .writer
                .message
                .u64(op::NAR_FROM_PATH)
                .path(&pool.dir, &path);
            connection.writer.flush().await.map_err(io::Error::other)?;
            connection
                .reader
                .finish_work("read a NAR")
                .await
                .map_err(io::Error::other)?;
            // the NAR follows unframed, and nothing marks its end but its size.
            Ok(Box::new(ConnectionNar {
                connection: Some(connection),
                left: size,
            }) as NarReader)
        };
        Box::new(Verified::new(
            Lazy::new(Box::pin(opening)),
            self.dir().display(&info.path),
            info,
        ))
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        if roots.is_empty() {
            return Ok(());
        }
        if let Endpoint::Ssh(destination) = self.endpoint() {
            return Err(TransportError::Unsupported(format!(
                "an indirect root is a link on the daemon's machine, and the daemon at ssh-ng://{destination} is reached through ssh; root paths there from that machine"
            )));
        }
        let links = crate::links::make_links(
            roots
                .iter()
                .map(|root| (root.link.clone(), self.dir().display(&root.path)))
                .collect(),
        )
        .await?;
        let mut connection = self.operations.acquire().await?;
        let Connection { reader, writer, .. } = &mut *connection;
        let write = async {
            for link in &links {
                writer
                    .message
                    .u64(op::ADD_INDIRECT_ROOT)
                    .string(&link.to_string_lossy());
                writer.send().await?;
            }
            writer.flush().await
        };
        let read = async {
            for _ in &links {
                reader.finish_work("add an indirect root").await?;
                reader.decoder.u64().await?;
            }
            Ok(())
        };
        exchange(write, read).await?;
        connection.release();
        Ok(())
    }
}

/// writes a request while reading its replies, so neither side blocks on a full pipe. the daemon
/// logs while it reads, and pipelined replies arrive while requests still go out. the first error
/// from either side ends both.
async fn exchange<T>(
    write: impl Future<Output = Result<(), TransportError>>,
    read: impl Future<Output = Result<T, TransportError>>,
) -> Result<T, TransportError> {
    tokio::pin!(write, read);
    let mut written = false;
    loop {
        tokio::select! {
            result = &mut write, if !written => {
                result?;
                written = true;
            }
            result = &mut read => {
                let value = result?;
                if !written {
                    write.await?;
                }
                return Ok(value);
            }
        }
    }
}

/// the order to send paths in so each one's references in the batch arrive first, keeping input
/// order otherwise.
fn reference_order(items: &[Added<'_>]) -> Result<Vec<usize>, TransportError> {
    let index: HashMap<&StorePath, usize> = items
        .iter()
        .enumerate()
        .map(|(i, item)| (item.path(), i))
        .collect();
    let waits_for: Vec<Vec<usize>> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            item.references()
                .filter_map(|reference| index.get(reference).copied())
                .filter(|&j| j != i)
                .collect()
        })
        .collect();
    Ok(shikumi_parallel::batch::Graph::new(&waits_for).order()?)
}

/// one path an `AddMultipleToStore` stream carries. a source's NAR comes from its reader. a
/// `.drv`'s is rendered from its text only when the stream reaches it, so a batch of them holds one
/// NAR at a time.
enum Added<'a> {
    Source(SourceNar),
    Derivation(&'a StoreDerivation),
}

impl Added<'_> {
    fn path(&self) -> &StorePath {
        match self {
            Self::Source(source) => source.address.path(),
            Self::Derivation(drv) => drv.path(),
        }
    }

    /// what the path refers to, which in a batch has to arrive before it.
    fn references(&self) -> Box<dyn Iterator<Item = &StorePath> + '_> {
        match self {
            Self::Source(source) => Box::new(source.address.references().iter()),
            Self::Derivation(drv) => Box::new(
                drv.input_sources()
                    .iter()
                    .chain(drv.input_derivations().map(|(path, _)| path)),
            ),
        }
    }
}

/// a path waiting its turn in the stream, with the first bytes of its NAR once they're read.
struct Queued<'a> {
    added: Added<'a>,
    head: Option<Vec<u8>>,
}

/// how many sources past the one streaming have their NARs opened early.
const AHEAD: usize = 2;

/// opens the NARs of the sources about to be sent by reading their first bytes, at most a
/// `frame` each, all at once.
async fn prime<'q, 'a: 'q>(
    ahead: impl Iterator<Item = &'q mut Queued<'a>>,
    frame: usize,
) -> Result<(), TransportError> {
    let opening = ahead
        .filter(|queued| queued.head.is_none())
        .filter_map(|queued| match &mut queued.added {
            Added::Source(source) => Some((source, &mut queued.head)),
            Added::Derivation(_) => None,
        })
        .map(|(source, head)| async move {
            let want = usize::try_from(source.nar_size.min(frame as u64)).expect("at most a frame");
            let mut first = vec![0; want];
            let read = source
                .nar
                .read(&mut first)
                .await
                .map_err(|error| TransportError::Nar {
                    path: source.address.path().to_string(),
                    source: error,
                })?;
            first.truncate(read);
            *head = Some(first);
            Ok(())
        })
        .collect();
    join_all(opening).await.map(drop)
}

/// one path's info and exactly its NAR's bytes, as frames.
async fn send(
    writer: &mut Writer,
    dir: &StoreDir,
    header: &mut Encoder,
    buffer: &mut [u8],
    queued: Queued<'_>,
    stages: &AddStages,
) -> Result<(), TransportError> {
    header.bytes.clear();
    match queued.added {
        Added::Derivation(drv) => {
            let nar = NarNode::regular(false, drv.aterm().as_bytes().to_vec())
                .to_nar()
                .expect("a regular file always serializes");
            header.path_info(
                dir,
                drv.path(),
                drv.references().iter(),
                (&nar.hash, nar.bytes.len() as u64),
                drv.content_address(),
            );
            frame(writer, &header.bytes, stages).await?;
            for chunk in nar.bytes.chunks(buffer.len()) {
                frame(writer, chunk, stages).await?;
            }
            Ok(())
        }
        Added::Source(mut source) => {
            let address = &source.address;
            header.path_info(
                dir,
                address.path(),
                address.references().iter(),
                (address.nar_hash(), source.nar_size),
                address.content_address(),
            );
            frame(writer, &header.bytes, stages).await?;
            let path = dir.display(address.path());
            let failed = |error| TransportError::Nar {
                path: path.clone(),
                source: error,
            };
            let mut left = source.nar_size;
            if let Some(head) = queued.head {
                frame(writer, &head, stages).await?;
                left -= head.len() as u64;
                if head.is_empty() && left > 0 {
                    return Err(failed(short(left, source.nar_size)));
                }
            }
            while left > 0 {
                let want = buffer
                    .len()
                    .min(usize::try_from(left).unwrap_or(usize::MAX));
                let waiting = InStage::enter(&stages.source);
                let got = source.nar.read(&mut buffer[..want]).await.map_err(failed)?;
                drop(waiting);
                if got == 0 {
                    return Err(failed(short(left, source.nar_size)));
                }
                frame(writer, &buffer[..got], stages).await?;
                left -= got as u64;
            }
            // the daemon reads exactly the declared size, so bytes past it would be lost
            // silently, and a reader that verifies its NAR only fails once it's read to its end.
            if source.nar.read(&mut buffer[..1]).await.map_err(failed)? != 0 {
                return Err(failed(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("runs past its declared {} bytes", source.nar_size),
                )));
            }
            Ok(())
        }
    }
}

/// hands `bytes` to the connection as one frame, counted in `stages` while it waits there and in
/// the bytes sent once it's taken.
async fn frame(
    writer: &mut Writer,
    bytes: &[u8],
    stages: &AddStages,
) -> Result<(), TransportError> {
    let writing = InStage::enter(&stages.writing);
    let framed = writer.frame(bytes).await;
    drop(writing);
    stages
        .bytes
        .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
    framed
}

fn short(left: u64, size: u64) -> io::Error {
    io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("ended {left} bytes short of its declared {size}"),
    )
}

fn result_line(key: &str, result: &BuildResult) -> String {
    let mut line = format!("{key}: {}", result.status);
    if !result.error.is_empty() {
        line.push_str(": ");
        line.push_str(result.error.trim_end());
    }
    line
}

/// the NAR `NarFromPath` sends after its reply, read straight off the connection. the connection
/// goes back to the pool once the last byte is read. dropped before then, it's closed, since the
/// rest of the NAR would still be on it.
struct ConnectionNar {
    connection: Option<Pooled>,
    left: u64,
}

impl AsyncRead for ConnectionNar {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let Some(connection) = this.connection.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        if this.left == 0 {
            if let Some(connection) = this.connection.take() {
                connection.release();
            }
            return Poll::Ready(Ok(()));
        }
        let source = Pin::new(connection.reader.decoder.reader());
        let read = if buf.remaining() as u64 <= this.left {
            let before = buf.filled().len();
            ready!(source.poll_read(cx, buf))?;
            buf.filled().len() - before
        } else {
            let want = usize::try_from(this.left).expect("less than a buffer's remaining space");
            let mut limited = ReadBuf::new(buf.initialize_unfilled_to(want));
            ready!(source.poll_read(cx, &mut limited))?;
            let read = limited.filled().len();
            buf.advance(read);
            read
        };
        if read == 0 && buf.remaining() > 0 {
            this.connection = None;
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "the daemon closed the connection {} bytes before the NAR's end",
                    this.left
                ),
            )));
        }
        this.left -= read as u64;
        if this.left == 0
            && let Some(connection) = this.connection.take()
        {
            connection.release();
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;
    use std::time::Duration;

    use crate::{ClientOptions, Did};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    use super::wire::{
        ACTIVITY_BUILD, MAGIC_DAEMON, RESULT_BUILD_LOG_LINE, STDERR_ERROR, STDERR_LAST,
        STDERR_NEXT, STDERR_RESULT, STDERR_START_ACTIVITY, version_word,
    };

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// the daemon's half of a 1.35 handshake, as Lix 2.95.4 answers it, for an untrusted client.
    async fn greet(stream: &mut UnixStream) {
        let mut hello = [0; 16];
        stream.read_exact(&mut hello).await.unwrap();
        let mut reply = Encoder::default();
        reply.u64(MAGIC_DAEMON).u64(version_word(35));
        stream.write_all(&reply.bytes).await.unwrap();
        let mut flags = [0; 16];
        stream.read_exact(&mut flags).await.unwrap();
        let mut reply = Encoder::default();
        reply.string("2.95.4").u64(2).u64(STDERR_LAST);
        stream.write_all(&reply.bytes).await.unwrap();
    }

    async fn read_op(stream: &mut UnixStream) -> u64 {
        let mut word = [0; 8];
        stream.read_exact(&mut word).await.unwrap();
        u64::from_le_bytes(word)
    }

    /// how many connections a store of one slot opens as it connects. that's one for its
    /// operations slot, one for a hold and one for NARs.
    const CONNECTED: usize = 3;

    /// accepts and greets the connections a store opens as it connects, and returns the one the
    /// first operation comes on, with that operation, and the others, which are kept open. they
    /// open side by side, so which one carries operations isn't known until one does.
    async fn first_operation(listener: &UnixListener) -> (UnixStream, u64, Vec<UnixStream>) {
        let mut streams = Vec::new();
        for _ in 0..CONNECTED {
            let (mut stream, _) = listener.accept().await.unwrap();
            greet(&mut stream).await;
            streams.push(stream);
        }
        next_operation(streams).await
    }

    /// the stream of `streams` the next operation comes on, with that operation, and the rest.
    /// each is read until one gives an operation. nothing is ever sent on the others meanwhile, so
    /// the reads dropped with them lost no bytes. readiness alone can't tell, since a stream whose
    /// greeting was just read can still report readable.
    async fn next_operation(mut streams: Vec<UnixStream>) -> (UnixStream, u64, Vec<UnixStream>) {
        let (index, op) = {
            let mut reads: Vec<_> = streams
                .iter_mut()
                .map(|stream| Box::pin(read_op(stream)))
                .collect();
            std::future::poll_fn(|cx| {
                reads
                    .iter_mut()
                    .enumerate()
                    .find_map(|(index, read)| match read.as_mut().poll(cx) {
                        std::task::Poll::Ready(op) => Some((index, op)),
                        std::task::Poll::Pending => None,
                    })
                    .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
            })
            .await
        };
        let stream = streams.swap_remove(index);
        (stream, op, streams)
    }

    fn target() -> BuildTarget {
        BuildTarget {
            derivation: StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a.drv")
                .unwrap(),
            outputs: BTreeSet::from([OutputName::new("out").unwrap()]),
        }
    }

    /// reads an `AddMultipleToStore` request, after its operation word, to its end and answers it,
    /// returning how many NAR and header bytes the stream held.
    async fn take_add(stream: &mut UnixStream) -> u64 {
        let mut flags = [0; 16];
        stream.read_exact(&mut flags).await.unwrap();
        let mut total = 0;
        loop {
            let mut word = [0; 8];
            stream.read_exact(&mut word).await.unwrap();
            let len = u64::from_le_bytes(word);
            if len == 0 {
                break;
            }
            let mut frame = vec![0; usize::try_from(len).unwrap()];
            stream.read_exact(&mut frame).await.unwrap();
            total += len;
        }
        let mut reply = Encoder::default();
        reply.u64(STDERR_LAST);
        stream.write_all(&reply.bytes).await.unwrap();
        total
    }

    fn source(name: &str, contents: &[u8], opening: crate::nar::Opening) -> SourceNar {
        let nar = NarNode::regular(false, contents.to_vec()).to_nar().unwrap();
        SourceNar {
            address: StoreDir::default()
                .source_address(
                    &shikumi_derivation::StoreName::new(name).unwrap(),
                    nar.hash,
                    shikumi_derivation::References::default(),
                )
                .unwrap(),
            nar_size: nar.bytes.len() as u64,
            nar: Box::new(Lazy::new(opening)),
        }
    }

    // a store given a frame size sends no NAR frame larger, and fills every frame but a NAR's
    // last. a 20 KiB source at 4 KiB goes as full frames of 4 KiB.
    #[test]
    fn the_frame_size_a_store_is_given_bounds_every_frame() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut stream, op, _others) = first_operation(&listener).await;
                assert_eq!(op, op::ADD_MULTIPLE_TO_STORE);
                let mut flags = [0; 16];
                stream.read_exact(&mut flags).await.unwrap();
                let mut lengths = Vec::new();
                loop {
                    let mut word = [0; 8];
                    stream.read_exact(&mut word).await.unwrap();
                    let len = u64::from_le_bytes(word);
                    if len == 0 {
                        break;
                    }
                    let mut frame = vec![0; usize::try_from(len).unwrap()];
                    stream.read_exact(&mut frame).await.unwrap();
                    lengths.push(len);
                }
                let mut reply = Encoder::default();
                reply.u64(STDERR_LAST);
                stream.write_all(&reply.bytes).await.unwrap();
                lengths
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap()
            .with_frame(NonZeroUsize::new(4096).unwrap());
            let contents = vec![7u8; 20 << 10];
            let bytes = NarNode::regular(false, contents.clone())
                .to_nar()
                .unwrap()
                .bytes;
            let sources = vec![source(
                "big",
                &contents,
                Box::pin(async move { Ok(Box::new(io::Cursor::new(bytes)) as NarReader) }),
            )];
            store.add_sources(sources).await.unwrap();
            let lengths = daemon.await.unwrap();
            // the batch's count and each path's info are frames too, all far under 4 KiB.
            assert!(lengths.iter().all(|&len| len <= 4096), "{lengths:?}");
            assert!(
                lengths.iter().filter(|&&len| len == 4096).count() >= 5,
                "{lengths:?}"
            );
        });
    }

    // a source's NAR opens on its first read, which for a NAR read from a daemon is a round trip.
    // here the first source can't open until the second has started opening, so the add finishes
    // only if later sources open while an earlier one streams. opened one after another, it hangs.
    #[test]
    fn a_later_source_opens_while_an_earlier_one_streams() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut stream, op, _others) = first_operation(&listener).await;
                assert_eq!(op, op::ADD_MULTIPLE_TO_STORE);
                take_add(&mut stream).await
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            let second_opening = Arc::new(tokio::sync::Notify::new());
            let (waits, signals) = (second_opening.clone(), second_opening);
            let first_bytes = NarNode::regular(false, b"first".to_vec())
                .to_nar()
                .unwrap()
                .bytes;
            let second_bytes = NarNode::regular(false, b"second".to_vec())
                .to_nar()
                .unwrap()
                .bytes;
            let sources = vec![
                source(
                    "first",
                    b"first",
                    Box::pin(async move {
                        waits.notified().await;
                        Ok(Box::new(io::Cursor::new(first_bytes)) as NarReader)
                    }),
                ),
                source(
                    "second",
                    b"second",
                    Box::pin(async move {
                        signals.notify_one();
                        Ok(Box::new(io::Cursor::new(second_bytes)) as NarReader)
                    }),
                ),
            ];
            tokio::time::timeout(Duration::from_secs(10), store.add_sources(sources))
                .await
                .expect("the second source opens while the first waits on it")
                .unwrap();
            assert!(daemon.await.unwrap() > 0);
        });
    }

    // an add moves through its stages as its awaits pass, and the store's view of it says which
    // one it's at. a second add waits for the one operations slot while the first's source won't
    // open. the first then sends and waits for a reply the daemon holds back. once the daemon
    // answers, both finish and count nowhere.
    #[test]
    fn the_store_says_which_await_each_add_is_at() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let answer = Arc::new(tokio::sync::Notify::new());
            let answering = answer.clone();
            let daemon = tokio::spawn(async move {
                let (mut stream, op, _others) = first_operation(&listener).await;
                assert_eq!(op, op::ADD_MULTIPLE_TO_STORE);
                answering.notified().await;
                let first = take_add(&mut stream).await;
                // the second add takes the connection the first gave back to the pool.
                assert_eq!(read_op(&mut stream).await, op::ADD_MULTIPLE_TO_STORE);
                first + take_add(&mut stream).await
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            let watching = store.watching();
            let open = Arc::new(tokio::sync::Notify::new());
            let opening = open.clone();
            // more than a socket buffer holds, so the stream waits on the daemon to read it.
            let big = vec![7u8; 4 << 20];
            let bytes = NarNode::regular(false, big.clone()).to_nar().unwrap().bytes;
            let sent = bytes.len() as u64;
            let first = vec![source(
                "first",
                &big,
                Box::pin(async move {
                    opening.notified().await;
                    Ok(Box::new(io::Cursor::new(bytes)) as NarReader)
                }),
            )];
            let second_bytes = NarNode::regular(false, b"second".to_vec())
                .to_nar()
                .unwrap()
                .bytes;
            let second = vec![source(
                "second",
                b"second",
                Box::pin(async move { Ok(Box::new(io::Cursor::new(second_bytes)) as NarReader) }),
            )];
            let adds = async {
                let (a, b) = tokio::join!(store.add_sources(first), async {
                    tokio::task::yield_now().await;
                    store.add_sources(second).await
                });
                a.and(b)
            };
            let watched = async {
                let until = |want: fn(&AddsNow) -> bool| {
                    let watching = watching.clone();
                    async move {
                        while !want(&watching.now()) {
                            tokio::task::yield_now().await;
                        }
                    }
                };
                until(|now| {
                    now.acquiring == 1 && now.sending == 1 && now.source == 1 && now.free_slots == 0
                })
                .await;
                open.notify_one();
                until(|now| now.source == 0 && now.writing == 1).await;
                answer.notify_one();
            };
            let (added, ()) = tokio::time::timeout(Duration::from_secs(10), async {
                tokio::join!(adds, watched)
            })
            .await
            .expect("an add's stages never showed as its awaits passed");
            added.unwrap();
            let now = watching.now();
            assert_eq!(
                (
                    now.acquiring,
                    now.sending,
                    now.reading,
                    now.source,
                    now.writing
                ),
                (0, 0, 0, 0, 0),
                "{now:?}"
            );
            assert!(
                now.bytes >= sent,
                "the stream's bytes weren't counted: {now:?}"
            );
            assert!(daemon.await.unwrap() > 0);
        });
    }

    /// what a fake daemon saw: each connection it accepted, with the operations sent on it.
    type Seen = Arc<std::sync::Mutex<Vec<Vec<u64>>>>;

    /// a procfs with no process in it, so a store's reading finds none and reads nothing of this
    /// machine's.
    fn no_processes() -> (tempfile::TempDir, served::Procfs) {
        let root = tempfile::tempdir().unwrap();
        let procfs = served::Procfs {
            root: root.path().to_owned(),
            clock: Ok(shikumi_parallel::sched::StartClock {
                ticks_per_second: 100,
                boot_ahead_ns: 0,
            }),
        };
        (root, procfs)
    }

    /// a daemon that greets every connection and answers validity queries with nothing valid,
    /// temporary roots with success, and a NAR read with `nar`, logging each operation against
    /// the connection it came on. it runs until the listener's task is dropped.
    fn fake_daemon(listener: UnixListener, nar: Vec<u8>) -> (Seen, tokio::task::JoinHandle<()>) {
        let seen: Seen = Arc::default();
        let log = seen.clone();
        let accepting = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let index = {
                    let mut seen = log.lock().unwrap();
                    seen.push(Vec::new());
                    seen.len() - 1
                };
                let (log, nar) = (log.clone(), nar.clone());
                connections.spawn(async move {
                    greet(&mut stream).await;
                    let (read, mut write) = stream.into_split();
                    let mut decoder = super::wire::Decoder::new(
                        tokio::io::BufReader::new(read),
                        Arc::from("fake"),
                    );
                    let dir = StoreDir::default();
                    while let Ok(op) = decoder.u64().await {
                        log.lock().unwrap()[index].push(op);
                        let mut reply = Encoder::default();
                        match op {
                            op::QUERY_VALID_PATHS => {
                                decoder.paths::<Vec<StorePath>>(&dir).await.unwrap();
                                decoder.u64().await.unwrap();
                                reply.u64(STDERR_LAST).u64(0);
                            }
                            op::ADD_TEMP_ROOT => {
                                decoder.string().await.unwrap();
                                reply.u64(STDERR_LAST).u64(1);
                            }
                            op::NAR_FROM_PATH => {
                                decoder.string().await.unwrap();
                                reply.u64(STDERR_LAST);
                                reply.bytes.extend_from_slice(&nar);
                            }
                            other => panic!("the fake daemon doesn't answer op {other}"),
                        }
                        write.write_all(&reply.bytes).await.unwrap();
                    }
                });
            }
        });
        (seen, accepting)
    }

    fn paths(count: usize) -> Vec<StorePath> {
        (0..count)
            .map(|i| {
                let hash = shikumi_derivation::Sha256::digest(&i.to_le_bytes()).to_base32();
                StorePath::from_base_name(&format!("{}-p{i}", &hash[..32])).unwrap()
            })
            .collect()
    }

    // a build's daemon connections are its pools' and its hold's, whatever its unit count. every
    // unit's queries, all at once, go over connections the pools keep, so a build of a thousand
    // units opens no more than one of a few hundred.
    #[test]
    fn a_build_s_connections_are_its_pools_whatever_its_unit_count() {
        let slots = NonZeroUsize::new(4).unwrap();
        let opened = |units: usize| {
            let directory = tempfile::tempdir().unwrap();
            let socket = directory.path().join("socket");
            runtime().block_on(async {
                let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
                let store = Arc::new(
                    WorkerStore::connect(
                        Endpoint::Socket(socket.clone()),
                        StoreDir::default(),
                        slots,
                    )
                    .await
                    .unwrap(),
                );
                let hold = WorkerHold::default();
                let named = paths(units);
                store.hold(&hold, &named).await.unwrap();
                let mut units = tokio::task::JoinSet::new();
                for path in named {
                    let store = store.clone();
                    units.spawn(async move { store.query_valid(&[path]).await.unwrap() });
                }
                while units.join_next().await.is_some() {}
                seen.lock().unwrap().len()
            })
        };
        let (few, many) = (opened(300), opened(1200));
        assert_eq!(few, many, "a larger build opened more connections");
        assert!(
            few <= CONNECTED + slots.get() + 1,
            "{few} connections is more than the pools and the hold keep"
        );
    }

    // an edit's validity query names a few hundred paths, which the daemon answers in well under
    // the cost of opening a connection, so splitting it across a connection the pool doesn't
    // have yet makes it slower, not faster. it has to go on the one connection already open.
    #[test]
    fn an_edit_sized_validity_query_opens_no_connection_of_its_own() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .unwrap();
            store.query_valid(&paths(300)).await.unwrap();
            let carried = seen
                .lock()
                .unwrap()
                .iter()
                .filter(|ops| ops.contains(&op::QUERY_VALID_PATHS))
                .count();
            assert_eq!(
                carried, 1,
                "a 300-path validity query was split across {carried} connections"
            );
        });
    }

    // a command that finds it needs no daemon opens no connection. a store opens none until it's
    // opened or used. opening it makes the three a build's first operations take, which a hold
    // and the queries after it reuse.
    #[test]
    fn a_store_opens_no_connection_until_it_s_opened_and_then_its_pools() {
        let slots = NonZeroUsize::new(4).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store =
                WorkerStore::new(Endpoint::Socket(socket.clone()), StoreDir::default(), slots);
            tokio::task::yield_now().await;
            assert_eq!(seen.lock().unwrap().len(), 0, "a new store connected");
            store.open().await.unwrap();
            store.open().await.unwrap();
            // a connection for each operations slot, one for the build's hold and one for NARs.
            // the first three open as `open` returns, the rest from the store's fill after it.
            let pools = slots.get() + 2;
            tokio::time::timeout(HANG, async {
                while seen.lock().unwrap().len() < pools {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the store's fill opened the rest of its pool");
            assert_eq!(seen.lock().unwrap().len(), pools);
            let hold = WorkerHold::default();
            store.hold(&hold, &paths(3)).await.unwrap();
            store.query_valid(&paths(3)).await.unwrap();
            assert_eq!(
                seen.lock().unwrap().len(),
                pools,
                "an operation opened its own"
            );
        });
    }

    /// a daemon that greets the first `greeted` connections and leaves every later one unanswered,
    /// and hands each accepted stream out, so a test can see which of them hang up.
    fn slow_daemon(
        listener: UnixListener,
        greeted: usize,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<UnixStream>,
        tokio::task::JoinHandle<()>,
    ) {
        let (accepted, streams) = tokio::sync::mpsc::unbounded_channel();
        let accepting = tokio::spawn(async move {
            let mut answered = 0;
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                if answered < greeted {
                    greet(&mut stream).await;
                    answered += 1;
                }
                let _ = accepted.send(stream);
            }
        });
        (streams, accepting)
    }

    /// how long a test waits for something the code under test has to do before calling it hung.
    /// it's far past what any load makes it take, so the wait fails only when it would never come.
    const HANG: Duration = Duration::from_secs(30);

    /// whether `stream`'s other end hung up within [`HANG`], so its reads reach the end. what's
    /// still unread, such as an unanswered greet's hello, is read past.
    async fn hung_up(stream: &mut UnixStream) -> bool {
        let mut buffer = [0; 64];
        let to_end = async {
            loop {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        };
        tokio::time::timeout(HANG, to_end).await.is_ok()
    }

    // a build opens its store when something first asks it. the three connections its first steps
    // take, the hold's, one for operations and the NAR one, are all it waits for. the rest of a
    // 16-slot pool answers off its path.
    #[test]
    fn opening_returns_once_its_first_three_connections_answer() {
        let slots = NonZeroUsize::new(16).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (_streams, _daemon) = slow_daemon(UnixListener::bind(&socket).unwrap(), 3);
            let store =
                WorkerStore::new(Endpoint::Socket(socket.clone()), StoreDir::default(), slots);
            let opened = tokio::time::timeout(HANG, store.open()).await;
            assert!(
                matches!(opened, Ok(Ok(()))),
                "the store waited on greets past its first three to open: {opened:?}"
            );
        });
    }

    // the store owns the rest of its pool's opening. dropped with greets still unanswered, it ends
    // them, and every connection it opened, idle or still greeting, is closed.
    #[test]
    fn dropping_a_store_ends_its_fill_and_closes_every_connection() {
        let slots = NonZeroUsize::new(4).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (mut streams, _daemon) = slow_daemon(UnixListener::bind(&socket).unwrap(), 3);
            let store =
                WorkerStore::new(Endpoint::Socket(socket.clone()), StoreDir::default(), slots);
            tokio::time::timeout(HANG, store.open())
                .await
                .expect("the store opened")
                .unwrap();
            // the pool's slots, one for the hold and one for NARs. the fill's three still greet.
            let mut accepted = Vec::new();
            while accepted.len() < slots.get() + 2 {
                let stream = tokio::time::timeout(HANG, streams.recv())
                    .await
                    .expect("the store's fill opened the rest of its pool")
                    .unwrap();
                accepted.push(stream);
            }
            drop(store);
            for (at, stream) in accepted.iter_mut().enumerate() {
                assert!(
                    hung_up(stream).await,
                    "connection {at} stayed open once the store dropped"
                );
            }
        });
    }

    // every connection the store's pools open is read back once, with when it began, connected
    // and was greeted in that order, and none given a process here. the fake daemon serves from
    // this process, and the store is given a procfs with no process in it.
    #[test]
    fn a_store_says_when_each_connection_it_opened_was_opened() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (_seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let (_proc, procfs) = no_processes();
            let store = WorkerStore::among(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
                (Arc::default(), procfs),
            );
            store.open().await.unwrap();
            let connections = store.connections().await;
            // the operations pool's two and the NAR reads' one.
            assert_eq!(connections.opened.len(), 3, "{connections:?}");
            assert_eq!((connections.open, connections.found), (3, 0));
            for opened in &connections.opened {
                assert!(
                    opened.began_ns <= opened.connected_ns
                        && opened.connected_ns <= opened.greeted_ns,
                    "{opened:?}"
                );
                assert_eq!(opened.served, None);
            }
            let again = store.connections().await;
            assert!(again.opened.is_empty());
            // read or not, a connection still open still counts against the daemon's processes.
            assert_eq!(again.open, 3);
        });
    }

    // a store reads the daemon's processes from the procfs its binary gave it, never this
    // machine's. one given a procfs with a `nix-daemon --for` this pid finds it, and one given none
    // finds nothing and reads nothing.
    #[test]
    fn a_store_reads_the_daemon_s_processes_only_from_the_procfs_it_is_given() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        let pid = std::process::id().to_string();
        let (_proc, planted) =
            served::tests::procfs(&[(4300, &["nix-daemon", "--for", &pid], 260, &[(1, 2)])]);
        runtime().block_on(async {
            let (_seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = |procfs: Option<&served::Procfs>| {
                let store = WorkerStore::new(
                    Endpoint::Socket(socket.clone()),
                    StoreDir::default(),
                    NonZeroUsize::MIN,
                );
                match procfs {
                    Some(procfs) => store.with_procfs(procfs.clone()),
                    None => store,
                }
            };
            let given = store(Some(&planted));
            given.open().await.unwrap();
            assert_eq!(given.connections().await.found, 1);
            let none = store(None);
            none.open().await.unwrap();
            let read = none.connections().await;
            assert_eq!((read.found, read.unread.len()), (0, 0), "{read:?}");
        });
    }

    // a process that opens and drops stores for weeks holds only what's open. each store's
    // connections join the process's local ones as they're greeted and leave them as the store
    // drops, read or not, while a store kept throughout keeps its own there.
    #[test]
    fn the_process_s_local_connections_are_what_its_live_stores_hold_open() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (_seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let local = Arc::new(served::Local::default());
            let (_proc, procfs) = no_processes();
            let store = || {
                WorkerStore::among(
                    Endpoint::Socket(socket.clone()),
                    StoreDir::default(),
                    NonZeroUsize::MIN,
                    (local.clone(), procfs.clone()),
                )
            };
            let kept = store();
            kept.open().await.unwrap();
            assert_eq!(local.len(), 3);
            for round in 0..50 {
                let dropped = store();
                dropped.open().await.unwrap();
                assert_eq!(local.len(), 6, "round {round}");
                if round % 2 == 0 {
                    assert_eq!(dropped.connections().await.open, 6);
                }
                drop(dropped);
                assert_eq!(local.len(), 3, "round {round}");
            }
            assert_eq!(kept.connections().await.open, 3);
            drop(kept);
            assert_eq!(local.len(), 0);
        });
    }

    // a fill dropped before its greets first ran, as a store dropped straight after `open` drops
    // its fill, still ends every greet it counted. one left pending would keep each later caller
    // with no idle connection waiting for it for good.
    #[test]
    fn a_fill_dropped_before_its_greets_run_leaves_none_pending() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (_seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let pool = Arc::new(Pool::new(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
                connection::Shared::new(Arc::default()),
            ));
            // polled once, the fill spawns its greets, and it's dropped before this task yields,
            // so the one-thread runtime hasn't run any of them.
            let mut fill = Box::pin(pool.fill(3));
            let first = std::future::poll_fn(|context| Poll::Ready(fill.as_mut().poll(context)));
            assert!(first.await.is_pending(), "the fill ended in its first poll");
            drop(fill);
            tokio::time::timeout(HANG, pool.take_unpooled())
                .await
                .expect("a caller waited on greets the dropped fill never ended")
                .unwrap();
        });
    }

    // an operation asked while the pool is still filling takes the fill's next connection rather
    // than greeting one of its own, which would put a handshake on its path and open more than the
    // pool's limit.
    #[test]
    fn an_operation_during_the_fill_takes_a_filled_connection() {
        let slots = NonZeroUsize::new(4).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = Arc::new(WorkerStore::new(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                slots,
            ));
            store.open().await.unwrap();
            let hold = WorkerHold::default();
            store.hold(&hold, &paths(3)).await.unwrap();
            let mut operations = tokio::task::JoinSet::new();
            for path in paths(slots.get()) {
                let store = store.clone();
                operations.spawn(async move { store.query_valid(&[path]).await.unwrap() });
            }
            while operations.join_next().await.is_some() {}
            assert_eq!(
                seen.lock().unwrap().len(),
                slots.get() + 2,
                "operations asked during the fill opened connections of their own"
            );
        });
    }

    // the first re-add of an edit reads a NAR, and a NAR pool that opens its first connection
    // only then puts a whole handshake on the edit's path. it has to be open by the time the
    // store is, so the read starts on a connection that's already there.
    #[test]
    fn the_first_nar_read_finds_its_connection_open() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        let nar = NarNode::regular(false, b"x".to_vec()).to_nar().unwrap();
        runtime().block_on(async {
            let (seen, _daemon) =
                fake_daemon(UnixListener::bind(&socket).unwrap(), nar.bytes.clone());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .unwrap();
            let opened = filled(&seen, 4).await;
            let info = PathInfo {
                path: paths(1).remove(0),
                nar_hash: nar.hash,
                nar_size: nar.bytes.len() as u64,
                references: BTreeSet::new(),
                deriver: None,
            };
            let mut read = Vec::new();
            store.read_nar(&info).read_to_end(&mut read).await.unwrap();
            assert_eq!(read, nar.bytes);
            let seen = seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                opened,
                "the first NAR read opened a connection; the store had {opened} open: {seen:?}"
            );
        });
    }

    // every check a build makes goes into one hold, so the build pays for one held connection,
    // and that connection keeps every path it was asked to hold.
    #[test]
    fn a_hold_that_grows_keeps_one_connection() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .unwrap();
            let before = filled(&seen, 4).await;
            let hold = WorkerHold::default();
            let all = paths(5);
            store.hold(&hold, &all[..2]).await.unwrap();
            store.hold(&hold, &all[2..]).await.unwrap();
            let seen = seen.lock().unwrap();
            let holding = held_on(&seen);
            assert_eq!(holding.len(), 1, "{seen:?}");
            let temp_roots = holding[0]
                .iter()
                .filter(|&&op| op == op::ADD_TEMP_ROOT)
                .count();
            assert_eq!(temp_roots, 5);
            assert_eq!(seen.len(), before, "{seen:?}");
        });
    }

    /// how many connections a store of `slots` has opened once its whole pool is open, a connection
    /// for each slot, one for the hold and one for NARs. its fill opens the rest after `open`
    /// returns, so a test counting what a later step opens starts from there.
    async fn filled(seen: &Seen, slots: usize) -> usize {
        let pool = slots + 2;
        tokio::time::timeout(HANG, async {
            while seen.lock().unwrap().len() < pool {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the store's fill opened the rest of its pool");
        seen.lock().unwrap().len()
    }

    /// the connections a hold's temporary roots went to.
    fn held_on(seen: &[Vec<u64>]) -> Vec<&Vec<u64>> {
        seen.iter()
            .filter(|ops| ops.contains(&op::ADD_TEMP_ROOT))
            .collect()
    }

    // a new connection costs a handshake, which a hold opened on the path of whatever first asked
    // it. a connection the pool has open and idle serves instead, and the pool opens another when
    // an operation needs one.
    #[test]
    fn a_hold_takes_a_connection_the_pool_has_idle() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .unwrap();
            let before = filled(&seen, 4).await;
            let hold = WorkerHold::default();
            store.hold(&hold, &paths(3)).await.unwrap();
            let opened = seen.lock().unwrap().len() - before;
            assert_eq!(opened, 0, "the hold opened {opened} connections of its own");
        });
    }

    // a build holds what it checks and then adds what it made, the hold on the connection it
    // took and the add on another. when the hold has taken the only one open, the add pays a
    // handshake on the build's path. the
    // store has to have one open for each.
    #[test]
    fn an_operation_after_a_hold_finds_its_connection_open() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .unwrap();
            let before = filled(&seen, 4).await;
            let hold = WorkerHold::default();
            store.hold(&hold, &paths(3)).await.unwrap();
            store.query_valid(&paths(3)).await.unwrap();
            let opened = seen.lock().unwrap().len() - before;
            assert_eq!(
                opened, 0,
                "a hold and an operation opened {opened} connections the store didn't have open"
            );
        });
    }

    // a build's units become ready together and their first operations run at once, as many as
    // the pool has slots, on the runtime thread that issues them. a connection opened for one of
    // them puts a connect and a handshake there, ahead of every unit asked after it. the store
    // has one open for each slot once the build's hold has taken its own.
    #[test]
    fn operations_that_run_at_once_after_a_hold_find_their_connections_open() {
        let slots = NonZeroUsize::new(4).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = Arc::new(
                WorkerStore::connect(Endpoint::Socket(socket.clone()), StoreDir::default(), slots)
                    .await
                    .unwrap(),
            );
            let hold = WorkerHold::default();
            store.hold(&hold, &paths(3)).await.unwrap();
            let before = filled(&seen, 4).await;
            let mut operations = tokio::task::JoinSet::new();
            for path in paths(slots.get()) {
                let store = store.clone();
                operations.spawn(async move { store.query_valid(&[path]).await.unwrap() });
            }
            while operations.join_next().await.is_some() {}
            let opened = seen.lock().unwrap().len() - before;
            assert_eq!(
                opened,
                0,
                "{} operations at once opened {opened} connections of their own",
                slots.get()
            );
        });
    }

    // a build's units grow its one hold as each finds an index hit. taken in turn, each would wait
    // for every earlier one's round trip on the hold's connection. calls made at once go to the
    // daemon together instead.
    #[test]
    fn holds_grown_at_once_go_to_the_daemon_together() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = Arc::new(
                WorkerStore::connect(
                    Endpoint::Socket(socket.clone()),
                    StoreDir::default(),
                    NonZeroUsize::new(4).unwrap(),
                )
                .await
                .unwrap(),
            );
            let before = filled(&seen, 4).await;
            let hold = Arc::new(WorkerHold::default());
            let all = paths(32);
            let mut growing = tokio::task::JoinSet::new();
            for path in all.clone() {
                let (store, hold) = (store.clone(), hold.clone());
                growing.spawn(async move { store.hold(&hold, &[path]).await.unwrap() });
            }
            while let Some(grown) = growing.join_next().await {
                grown.unwrap();
            }
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), before, "{seen:?}");
            let holding = held_on(&seen);
            assert_eq!(holding.len(), 1, "{seen:?}");
            let queries = holding[0]
                .iter()
                .filter(|&&op| op == op::QUERY_VALID_PATHS)
                .count();
            let temp_roots = holding[0]
                .iter()
                .filter(|&&op| op == op::ADD_TEMP_ROOT)
                .count();
            assert_eq!(temp_roots, all.len());
            assert!(
                queries <= 2,
                "{} calls growing the hold at once took {queries} round trips",
                all.len()
            );
        });
    }

    // a daemon answers one connection's temporary roots one after another, so a hold of a large
    // build's every path spreads over a connection for each batch worth opening one for, as a
    // validity query does, and every path is held once, on one of them.
    #[test]
    fn a_hold_worth_several_connections_spreads_over_them() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(16).unwrap(),
            )
            .await
            .unwrap();
            let all = paths(3 * FRESH);
            let hold = WorkerHold::default();
            store.hold(&hold, &all).await.unwrap();
            let seen = seen.lock().unwrap();
            let holding = held_on(&seen);
            assert_eq!(
                holding.len(),
                3,
                "{} connections held the paths",
                holding.len()
            );
            let temp_roots: usize = holding
                .iter()
                .map(|ops| ops.iter().filter(|&&op| op == op::ADD_TEMP_ROOT).count())
                .sum();
            assert_eq!(temp_roots, all.len());
        });
    }

    // a build hands its hold's connections to the worktree's owner as duplicates and then drops
    // the hold. the daemon keeps a connection's temporary roots only while the connection lasts,
    // so dropping the hold must close the build's descriptors without ending the connection the
    // owner still has open.
    #[test]
    fn a_hold_s_connection_outlives_the_hold_while_a_duplicate_of_it_is_open() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let (_seen, _daemon) = fake_daemon(UnixListener::bind(&socket).unwrap(), Vec::new());
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::new(4).unwrap(),
            )
            .await
            .unwrap();
            let hold = WorkerHold::default();
            store.hold(&hold, &paths(3)).await.unwrap();
            let mut duplicates = hold
                .sockets()
                .expect("a local daemon's idle hold can be handed over")
                .unwrap();
            assert_eq!(duplicates.len(), 1);
            drop(hold);
            let duplicate = std::os::unix::net::UnixStream::from(duplicates.remove(0));
            duplicate.set_nonblocking(true).unwrap();
            let mut duplicate = UnixStream::from_std(duplicate).unwrap();
            let mut query = Encoder::default();
            query
                .u64(op::QUERY_VALID_PATHS)
                .paths(&StoreDir::default(), paths(1).iter())
                .u64(0);
            let asked = duplicate.write_all(&query.bytes).await;
            assert!(
                asked.is_ok(),
                "dropping the hold shut the connection its duplicate shares: {asked:?}"
            );
            let mut reply = [0; 16];
            let answered =
                tokio::time::timeout(Duration::from_secs(10), duplicate.read_exact(&mut reply))
                    .await
                    .expect("the daemon answers the duplicate");
            assert!(
                answered.is_ok(),
                "the daemon ended the connection when the hold was dropped: {answered:?}"
            );
            assert_eq!(reply[..8], STDERR_LAST.to_le_bytes());
        });
    }

    #[test]
    fn the_handshake_reports_the_negotiated_version_and_trust() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                for _ in 0..CONNECTED {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    greet(&mut stream).await;
                }
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            daemon.await.unwrap();
            assert_eq!(store.protocol(), "1.35");
            assert_eq!(store.daemon_version(), "2.95.4");
            assert_eq!(store.trust().await.unwrap(), Trust::Untrusted);
        });
    }

    /// tells a fake daemon's connection how a build was told, if it was, and returns the operations
    /// it read with their fields, a SetOptions's thirteen words, then the build's code. the daemon
    /// hangs up once it has the build, so the build fails at once.
    fn told_to_daemon(told: Option<Told>) -> Vec<(u64, Vec<u64>)> {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut stream, mut op, _others) = first_operation(&listener).await;
                let mut seen = Vec::new();
                while op == op::SET_OPTIONS {
                    let mut fields = Vec::new();
                    for _ in 0..13 {
                        fields.push(read_op(&mut stream).await);
                    }
                    let mut reply = Encoder::default();
                    reply.u64(STDERR_LAST);
                    stream.write_all(&reply.bytes).await.unwrap();
                    seen.push((op, fields));
                    op = read_op(&mut stream).await;
                }
                seen.push((op, Vec::new()));
                seen
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            let built = store.build(&[target()], told).await;
            assert!(built.is_err(), "the fake daemon never answers the build");
            daemon.await.unwrap()
        })
    }

    // a told build sets every field SetOptions carries, so each one but its cores and jobs has to
    // be what the client's configuration says, never a constant of Shikumi's. a daemon's
    // max-silent-time watchdog or `substitute = false` would otherwise be switched off.
    #[test]
    fn a_told_build_tells_the_daemon_the_client_configuration() {
        let options = ClientOptions {
            keep_failed: true,
            keep_going: true,
            fallback: true,
            max_silent_time: 4321,
            substitute: false,
        };
        let told = Told {
            cores: NonZeroU32::new(3).unwrap(),
            options,
        };
        let seen = told_to_daemon(Some(told));
        // keepFailed, keepGoing, tryFallback, verbosity, maxBuildJobs, maxSilentTime,
        // useBuildHook, verboseBuild, logType, printBuildTrace, buildCores, useSubstitutes, and
        // no overrides.
        assert_eq!(
            seen,
            [
                (
                    op::SET_OPTIONS,
                    vec![1, 1, 1, 0, 1, 4321, 1, 0, 0, 0, 3, 0, 0]
                ),
                (op::BUILD_PATHS_WITH_RESULTS, Vec::new()),
            ]
        );
        let untold = told_to_daemon(None);
        assert_eq!(untold, [(op::BUILD_PATHS_WITH_RESULTS, Vec::new())]);
    }

    // a daemon keeps what a connection told it for as long as the connection lasts, so a build
    // told nothing that ran on a told connection would build under the told settings, not the
    // daemon's own. an untold build has to close a told connection rather than use it.
    #[test]
    fn an_untold_build_never_runs_on_a_told_connection() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        let told = Told {
            cores: NonZeroU32::new(2).unwrap(),
            options: ClientOptions {
                keep_failed: false,
                keep_going: false,
                fallback: false,
                max_silent_time: 0,
                substitute: true,
            },
        };
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut stream, op, others) = first_operation(&listener).await;
                assert_eq!(op, op::SET_OPTIONS);
                for _ in 0..13 {
                    read_op(&mut stream).await;
                }
                let mut reply = Encoder::default();
                reply.u64(STDERR_LAST);
                stream.write_all(&reply.bytes).await.unwrap();
                assert_eq!(read_op(&mut stream).await, op::BUILD_PATHS_WITH_RESULTS);
                for _ in 0..read_op(&mut stream).await {
                    let length = read_op(&mut stream).await;
                    let mut text = vec![0; length.div_ceil(8) as usize * 8];
                    stream.read_exact(&mut text).await.unwrap();
                }
                read_op(&mut stream).await;
                // no results, so the build fails and its connection goes back to the pool.
                let mut reply = Encoder::default();
                reply.u64(STDERR_LAST).u64(0);
                stream.write_all(&reply.bytes).await.unwrap();
                // the next thing on the told connection is its end, or the untold build.
                let mut next = [0; 8];
                let read = stream.read(&mut next).await.unwrap();
                drop(others);
                read
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            assert!(store.build(&[target()], Some(told)).await.is_err());
            let untold =
                tokio::time::timeout(Duration::from_secs(10), store.build(&[target()], None)).await;
            assert!(!matches!(untold, Ok(Ok(_))), "the fake daemon never builds");
            let read = daemon.await.unwrap();
            assert_eq!(read, 0, "the untold build was sent on the told connection");
        });
    }

    /// one result of a `BuildPathsWithResults` reply at the version the fake daemon speaks: its
    /// status, no error, and `out` at a path of its own for a build that gave one.
    fn result(reply: &mut Encoder, key: &str, status: u64, out: Option<&str>) {
        reply.string(key).u64(status).string("");
        // times built, not deterministic, start and stop.
        reply.u64(1).u64(0).u64(0).u64(0);
        reply.u64(u64::from(out.is_some()));
        if let Some(out) = out {
            reply
                .string(&format!("sha256:{}!out", "0".repeat(64)))
                .string(&format!("{{\"outPath\":\"{out}\"}}"));
        }
    }

    /// answers the request `store` sends for `targets` with `answer`, and gives what the store made
    /// of it.
    fn answered(
        targets: &[BuildTarget],
        answer: impl FnOnce(&mut Encoder) + Send + 'static,
    ) -> Result<Vec<Answer>, TransportError> {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut stream, op, others) = first_operation(&listener).await;
                assert_eq!(op, op::BUILD_PATHS_WITH_RESULTS);
                for _ in 0..read_op(&mut stream).await {
                    let length = read_op(&mut stream).await;
                    let mut text = vec![0; length.div_ceil(8) as usize * 8];
                    stream.read_exact(&mut text).await.unwrap();
                }
                read_op(&mut stream).await;
                let mut reply = Encoder::default();
                answer(&mut reply);
                stream.write_all(&reply.bytes).await.unwrap();
                let mut rest = Vec::new();
                let _ = stream.read_to_end(&mut rest).await;
                drop(others);
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            let built = store.build(targets, None).await;
            drop(store);
            daemon.await.unwrap();
            built
        })
    }

    // the daemon interleaves the lines of builds that run together, one of them of something no
    // target is, under one activity each. every target gets its own lines, whichever came first,
    // and says whether it was built for this request, substituted or there already.
    #[test]
    fn each_target_of_a_build_gets_what_was_done_for_it_and_its_own_lines() {
        let named = |letter: char| {
            let base = format!("{}-{letter}", letter.to_string().repeat(32));
            let target = BuildTarget {
                derivation: StorePath::from_base_name(&format!("{base}.drv")).unwrap(),
                outputs: BTreeSet::from([OutputName::new("out").unwrap()]),
            };
            (target, format!("/nix/store/{base}"))
        };
        let (targets, outs): (Vec<BuildTarget>, Vec<String>) =
            ['a', 'b', 'c', 'd', 'f'].map(named).into_iter().unzip();
        let built = answered(&targets, move |reply| {
            let start = |reply: &mut Encoder, id: u64, drv: &str| {
                // a build activity at info level. its fields are its `.drv`, a machine and a round.
                reply
                    .u64(STDERR_START_ACTIVITY)
                    .u64(id)
                    .u64(3)
                    .u64(ACTIVITY_BUILD);
                reply.string("building").u64(4);
                reply.u64(1).string(drv).u64(1).string("");
                reply.u64(0).u64(1).u64(0).u64(1).u64(0);
            };
            let line = |reply: &mut Encoder, id: u64, text: &str| {
                reply
                    .u64(STDERR_RESULT)
                    .u64(id)
                    .u64(RESULT_BUILD_LOG_LINE)
                    .u64(1);
                reply.u64(1).string(text);
            };
            start(reply, 7, &format!("{}.drv", outs[0]));
            start(
                reply,
                9,
                "/nix/store/gggggggggggggggggggggggggggggggg-g.drv",
            );
            line(reply, 9, "a dependency's line");
            start(reply, 8, &format!("{}.drv", outs[1]));
            line(reply, 8, "the first of b");
            line(reply, 7, "the first of a");
            line(reply, 7, "");
            line(reply, 8, "the second of b");
            line(reply, 7, "the third of a");
            reply.u64(STDERR_LAST).u64(5);
            for (out, status) in outs.iter().zip([0, 0, 1, 2, 13]) {
                result(reply, &format!("{out}.drv!out"), status, Some(out));
            }
        })
        .unwrap();
        let said: Vec<(Did, &str)> = built
            .iter()
            .map(|answer| (answer.did, answer.log.text()))
            .collect();
        assert_eq!(
            said,
            [
                (Did::Built, "the first of a\n\nthe third of a\n"),
                (Did::Built, "the first of b\nthe second of b\n"),
                (Did::Substituted, ""),
                (Did::Had, ""),
                (Did::Had, ""),
            ]
        );
        assert_eq!(built[1].log.first(), Some("the first of b"));
        assert!(built.iter().all(|answer| answer.outputs.len() == 1));
    }

    // a build whose future is dropped, as a cancelled command's would be, must hang up on the
    // daemon. that hangup is what makes the daemon stop the build.
    #[test]
    fn a_dropped_build_closes_its_connection() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut stream, op, _others) = first_operation(&listener).await;
                // the build never finishes. this returns once the client hangs up.
                let mut rest = Vec::new();
                stream.read_to_end(&mut rest).await.unwrap();
                op
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            let building =
                tokio::time::timeout(Duration::from_millis(100), store.build(&[target()], None))
                    .await;
            assert!(building.is_err(), "the build can't have finished");
            let op = tokio::time::timeout(Duration::from_secs(10), daemon)
                .await
                .expect("the daemon sees the connection close once the build is dropped")
                .unwrap();
            assert_eq!(op, op::BUILD_PATHS_WITH_RESULTS);
        });
    }

    // the daemon's own words, and what it logged first, reach the caller. the connection that
    // carried the error isn't used again.
    #[test]
    fn a_daemon_error_reaches_the_caller_and_retires_its_connection() {
        let directory = tempfile::tempdir().unwrap();
        let socket = directory.path().join("socket");
        runtime().block_on(async {
            let listener = UnixListener::bind(&socket).unwrap();
            let daemon = tokio::spawn(async move {
                let (mut first, op, others) = first_operation(&listener).await;
                assert_eq!(op, op::QUERY_VALID_PATHS);
                let mut reply = Encoder::default();
                reply
                    .u64(STDERR_NEXT)
                    .string("checking paths\n")
                    .u64(STDERR_ERROR)
                    .string("Error")
                    .u64(0)
                    .string("Error")
                    .string("you are not privileged to do that")
                    .u64(0)
                    .u64(0);
                first.write_all(&reply.bytes).await.unwrap();
                let (mut second, op, _others) = next_operation(others).await;
                assert_eq!(op, op::QUERY_VALID_PATHS);
                let mut reply = Encoder::default();
                reply.u64(STDERR_LAST).u64(0);
                second.write_all(&reply.bytes).await.unwrap();
                // keep both open until the client is done, so a reuse of the first would hang
                // rather than fail on a closed socket.
                let mut rest = Vec::new();
                second.read_to_end(&mut rest).await.unwrap();
                drop(first);
            });
            let store = WorkerStore::connect(
                Endpoint::Socket(socket.clone()),
                StoreDir::default(),
                NonZeroUsize::MIN,
            )
            .await
            .unwrap();
            let error = store.query_valid(&[target().derivation]).await.unwrap_err();
            let message = error.to_string();
            assert!(
                message.contains("you are not privileged to do that"),
                "{message}"
            );
            assert!(message.contains("checking paths"), "{message}");
            let valid = tokio::time::timeout(
                Duration::from_secs(10),
                store.query_valid(&[target().derivation]),
            )
            .await
            .expect("the second query goes out on another connection")
            .unwrap();
            assert!(valid.is_empty());
            store.close().await.unwrap();
            daemon.await.unwrap();
        });
    }
}
