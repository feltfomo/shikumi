//! one daemon connection, from its handshake to its close, and the pool that bounds how many are
//! open. docs/architecture/store-transport.md says when a connection is reused or closed.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};

use shikumi_derivation::StoreDir;
use shikumi_parallel::process::{Child, OnDrop};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::served::{Local, Opened, Opening, Openings};
use super::wire::{
    ACTIVITY_BUILD, Decoder, Encoder, MAGIC_ACCESS_DENIED, MAGIC_CLIENT, MAGIC_DAEMON,
    MINIMUM_MINOR, OFFERED_MINOR, RESULT_BUILD_LOG_LINE, STDERR_ERROR, STDERR_LAST, STDERR_NEXT,
    STDERR_READ, STDERR_RESULT, STDERR_START_ACTIVITY, STDERR_STOP_ACTIVITY, STDERR_WRITE, op,
    version_word,
};
use crate::options::{SetOptions, Told};
use crate::{BuildLog, TransportError, Trust};

/// how many of the daemon's last log lines an error carries.
const LOG_LINES: usize = 25;

/// what the builders of one request's targets printed, each by its target's `.drv`, as the daemon
/// writes the path. a build of anything else the request needed isn't kept.
#[derive(Debug, Default)]
pub(crate) struct Logs {
    of: HashMap<String, BuildLog>,
    /// the target each of the daemon's running build activities is of.
    running: HashMap<u64, String>,
}

impl Logs {
    pub(crate) fn of(targets: impl IntoIterator<Item = String>) -> Self {
        Self {
            of: targets
                .into_iter()
                .map(|target| (target, BuildLog::default()))
                .collect(),
            running: HashMap::new(),
        }
    }

    /// a build activity `id` started for `derivation`. a target built twice in one request, as one
    /// whose output is checked, keeps its last build's log, which is the one its answer is of.
    fn started(&mut self, id: u64, derivation: String) {
        if let Some(log) = self.of.get_mut(&derivation) {
            *log = BuildLog::default();
            self.running.insert(id, derivation);
        }
    }

    fn line(&mut self, id: u64, line: &str) {
        if let Some(log) = self
            .running
            .get(&id)
            .and_then(|derivation| self.of.get_mut(derivation))
        {
            log.push(line);
        }
    }

    pub(crate) fn take(&mut self, derivation: &str) -> BuildLog {
        self.of.remove(derivation).unwrap_or_default()
    }
}
/// big enough that a NAR goes out in few writes, small enough to cost nothing per connection.
const BUFFER: usize = 64 * 1024;

/// the local daemon's socket where Nix puts it by default, which every implementation does.
pub const LOCAL_SOCKET: &str = "/nix/var/nix/daemon-socket/socket";

/// where a daemon is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// the local daemon's socket, usually [`LOCAL_SOCKET`].
    Socket(PathBuf),
    /// a daemon on another machine, through `ssh <destination> nix-daemon --stdio`, which is what
    /// an `ssh-ng://` store runs on every implementation. the daemon there judges the login user,
    /// so trust follows that user, not this one.
    Ssh(String),
}

impl Endpoint {
    pub fn local() -> Self {
        Self::Socket(PathBuf::from(LOCAL_SOCKET))
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Socket(path) => write!(f, "unix://{}", path.display()),
            Self::Ssh(destination) => write!(f, "ssh-ng://{destination}"),
        }
    }
}

/// what the daemon said about itself in the handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hello {
    pub(crate) minor: u8,
    pub(crate) daemon_version: String,
    pub(crate) trust: Trust,
}

pub(crate) type Incoming = Decoder<BufReader<Box<dyn AsyncRead + Send + Unpin>>>;

/// the daemon's side of a connection, with the log lines of the operation in progress.
pub(crate) struct Reader {
    pub(crate) decoder: Incoming,
    log: VecDeque<String>,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reader")
            .field("endpoint", self.decoder.endpoint())
            .field("log", &self.log)
            .finish_non_exhaustive()
    }
}

impl Reader {
    fn log(&mut self, line: &str) {
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line.to_owned());
    }

    /// reads the daemon's log and error stream up to the end of an operation's work, after which
    /// its reply follows. the daemon's own words come back in the error when it fails.
    pub(crate) async fn finish_work(
        &mut self,
        operation: &'static str,
    ) -> Result<(), TransportError> {
        self.finish_builds(operation, &mut Logs::default()).await
    }

    /// [`Reader::finish_work`], keeping in `logs` what each of its targets' builders printed.
    pub(crate) async fn finish_builds(
        &mut self,
        operation: &'static str,
        logs: &mut Logs,
    ) -> Result<(), TransportError> {
        loop {
            match self.decoder.u64().await? {
                STDERR_LAST => {
                    self.log.clear();
                    return Ok(());
                }
                STDERR_ERROR => {
                    let message = self.decoder.error().await?;
                    return Err(TransportError::Daemon {
                        endpoint: self.decoder.endpoint().to_string(),
                        operation,
                        message,
                        log: self.log.drain(..).collect(),
                    });
                }
                STDERR_NEXT => {
                    let line = self.decoder.text().await?;
                    self.log(&line);
                }
                STDERR_START_ACTIVITY => {
                    let id = self.decoder.u64().await?;
                    let _level = self.decoder.u64().await?;
                    let kind = self.decoder.u64().await?;
                    let _text = self.decoder.text().await?;
                    let field = self.decoder.fields().await?;
                    let _parent = self.decoder.u64().await?;
                    if kind == ACTIVITY_BUILD
                        && let Some(derivation) = field
                    {
                        logs.started(id, derivation);
                    }
                }
                STDERR_STOP_ACTIVITY => {
                    let _id = self.decoder.u64().await?;
                }
                STDERR_RESULT => {
                    let id = self.decoder.u64().await?;
                    let kind = self.decoder.u64().await?;
                    let field = self.decoder.fields().await?;
                    if kind == RESULT_BUILD_LOG_LINE
                        && let Some(line) = field
                    {
                        logs.line(id, &line);
                        self.log(&line);
                    }
                }
                // no daemon sends these to a 1.35 to 1.37 client. they exist for operations this
                // client never sends.
                STDERR_READ | STDERR_WRITE => {
                    return Err(self
                        .decoder
                        .protocol("the daemon asked to stream data an operation doesn't carry"));
                }
                other => {
                    return Err(self
                        .decoder
                        .protocol(format!("unknown log message {other:#x}")));
                }
            }
        }
    }
}

/// this client's side of a connection. requests are encoded, then written in one go.
pub(crate) struct Writer {
    stream: BufWriter<Box<dyn AsyncWrite + Send + Unpin>>,
    endpoint: Arc<str>,
    pub(crate) message: Encoder,
}

impl fmt::Debug for Writer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Writer")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl Writer {
    fn failed(&self, source: std::io::Error) -> TransportError {
        TransportError::Connection {
            endpoint: self.endpoint.to_string(),
            source,
        }
    }

    /// writes the encoded message into the buffer, which goes out when it fills or on `flush`.
    pub(crate) async fn send(&mut self) -> Result<(), TransportError> {
        let bytes = std::mem::take(&mut self.message.bytes);
        let result = self.stream.write_all(&bytes).await;
        self.message.bytes = bytes;
        self.message.bytes.clear();
        result.map_err(|source| self.failed(source))
    }

    pub(crate) async fn flush(&mut self) -> Result<(), TransportError> {
        self.send().await?;
        self.stream
            .flush()
            .await
            .map_err(|source| self.failed(source))
    }

    /// one frame of a framed stream: its length, then its bytes, unpadded.
    pub(crate) async fn frame(&mut self, bytes: &[u8]) -> Result<(), TransportError> {
        self.send().await?;
        let written = async {
            self.stream
                .write_all(&(bytes.len() as u64).to_le_bytes())
                .await?;
            self.stream.write_all(bytes).await
        };
        written.await.map_err(|source| self.failed(source))
    }
}

/// a daemon socket's writing half that only closes its descriptor when dropped. tokio's own shuts
/// the socket's writing down on drop (tokio 1.54.1 `src/net/unix/split_owned.rs`), and a shutdown
/// acts on the socket, not the descriptor. so it would reach the duplicate a hold hands another
/// process, and the daemon would end that connection and drop its temporary roots. the connection
/// still ends when its last descriptor closes, and [`Connection::close`] still shuts it down.
struct SocketWriter(Option<tokio::net::unix::OwnedWriteHalf>);

impl SocketWriter {
    fn half(&mut self) -> Pin<&mut tokio::net::unix::OwnedWriteHalf> {
        Pin::new(
            self.0
                .as_mut()
                .expect("only drop takes the half, and nothing writes after it"),
        )
    }
}

impl AsyncWrite for SocketWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.get_mut().half().poll_write(cx, bytes)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        self.get_mut().half().poll_write_vectored(cx, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.0.as_ref().is_some_and(AsyncWrite::is_write_vectored)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.get_mut().half().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.get_mut().half().poll_shutdown(cx)
    }
}

impl Drop for SocketWriter {
    fn drop(&mut self) {
        if let Some(half) = self.0.take() {
            half.forget();
        }
    }
}

pub(crate) struct Connection {
    pub(crate) reader: Reader,
    pub(crate) writer: Writer,
    /// the ssh process for an `ssh-ng` connection. it's killed if the connection is dropped.
    child: Option<Child>,
    /// a duplicate of a local daemon connection's socket, closed with the connection. a hold hands
    /// it to a process that takes its temporary roots over. none over `ssh-ng`.
    pub(crate) socket: Option<std::os::fd::OwnedFd>,
    pub(crate) minor: u8,
    /// what this connection last told its daemon, which keeps it for the connection's daemon
    /// process until it's told otherwise.
    pub(crate) told: Option<SetOptions>,
    /// when it was opened, which its store keeps, and which says it's closed once it's dropped.
    pub(crate) opening: Opened,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("reader", &self.reader)
            .field("minor", &self.minor)
            .field("ssh", &self.child.as_ref().and_then(Child::id))
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// a connection to `endpoint`, counted in `local` while it's open when that's a daemon here.
    pub(crate) async fn open(
        endpoint: &Endpoint,
        label: Arc<str>,
        local: &Arc<Local>,
    ) -> Result<(Self, Hello), TransportError> {
        let began_ns = shikumi_parallel::monotonic_ns();
        let mut socket = None;
        let (read, write, child): (
            Box<dyn AsyncRead + Send + Unpin>,
            Box<dyn AsyncWrite + Send + Unpin>,
            _,
        ) = match endpoint {
            Endpoint::Socket(path) => {
                let failed = |source| TransportError::Connection {
                    endpoint: label.to_string(),
                    source,
                };
                let stream = tokio::net::UnixStream::connect(path)
                    .await
                    .map_err(failed)?;
                socket = Some(
                    std::os::fd::AsFd::as_fd(&stream)
                        .try_clone_to_owned()
                        .map_err(failed)?,
                );
                let (read, write) = stream.into_split();
                (Box::new(read), Box::new(SocketWriter(Some(write))), None)
            }
            Endpoint::Ssh(destination) => {
                // no agent or X11 forwarding, no tty, and no prompt a program can't answer. the
                // remote program is what Nix's own `ssh-ng` client runs. ssh's own messages go to
                // this process's stderr, as Nix's do.
                let mut command = shikumi_descriptors::command("ssh");
                command
                    .args([
                        destination.as_str(),
                        "-x",
                        "-a",
                        "-T",
                        "-o",
                        "BatchMode=yes",
                    ])
                    .args(["--", "nix-daemon", "--stdio"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit());
                let mut child = shikumi_parallel::process::spawn(command, OnDrop::Kill)
                    .await
                    .map_err(|source| TransportError::Spawn {
                        program: "ssh".to_owned(),
                        source,
                    })?;
                let read = child.stdout.take().expect("stdout is piped");
                let write = child.stdin.take().expect("stdin is piped");
                (Box::new(read), Box::new(write), Some(child))
            }
        };
        let mut connection = Self {
            reader: Reader {
                decoder: Decoder::new(BufReader::with_capacity(BUFFER, read), label.clone()),
                log: VecDeque::new(),
            },
            writer: Writer {
                stream: BufWriter::with_capacity(BUFFER, write),
                endpoint: label,
                message: Encoder::default(),
            },
            child,
            socket,
            minor: 0,
            told: None,
            // a stand-in until the daemon answers, which no one reads. a connection's opening is
            // kept, and counted among the process's local ones, only once it's greeted, as the one
            // below.
            opening: Opened::new(Opening::new(began_ns, began_ns, began_ns), None),
        };
        let connected_ns = shikumi_parallel::monotonic_ns();
        let hello = connection.handshake().await?;
        let greeted_ns = shikumi_parallel::monotonic_ns();
        connection.opening = Opened::new(
            Opening::new(began_ns, connected_ns, greeted_ns),
            match endpoint {
                Endpoint::Socket(_) => Some(local.clone()),
                Endpoint::Ssh(_) => None,
            },
        );
        connection.minor = hello.minor;
        Ok((connection, hello))
    }

    /// tells the daemon what a request building `jobs` targets at once is told, unless it was last
    /// told the same, see [`SetOptions`].
    pub(crate) async fn build_with(&mut self, told: Told, jobs: u64) -> Result<(), TransportError> {
        let options = SetOptions::of(told, jobs);
        if self.told == Some(options) {
            return Ok(());
        }
        self.writer.message.u64(op::SET_OPTIONS);
        for word in options.words() {
            self.writer.message.u64(word);
        }
        self.writer.flush().await?;
        self.reader.finish_work("set options").await?;
        self.told = Some(options);
        Ok(())
    }

    /// the version exchange and the daemon's account of itself, as `BasicClientConnection`'s
    /// `handshake` and `postHandshake` do it in CppNix 2.35.3
    /// `src/libstore/worker-protocol-connection.cc`.
    async fn handshake(&mut self) -> Result<Hello, TransportError> {
        self.writer
            .message
            .u64(MAGIC_CLIENT)
            .u64(version_word(OFFERED_MINOR));
        self.writer.flush().await?;
        let decoder = &mut self.reader.decoder;
        match decoder.u64().await? {
            MAGIC_DAEMON => {}
            MAGIC_ACCESS_DENIED => {
                return Err(TransportError::Unsupported(format!(
                    "the daemon at {} denied access; check its 'allowed-users' setting",
                    decoder.endpoint()
                )));
            }
            other => {
                return Err(decoder.protocol(format!("greeting {other:#x} isn't the daemon's")));
            }
        }
        let word = decoder.u64().await?;
        let (major, minor) = (word >> 8, (word & 0xff) as u8);
        if major != 1 || minor < MINIMUM_MINOR {
            return Err(TransportError::Unsupported(format!(
                "the daemon at {} speaks worker protocol {major}.{minor}; this client needs 1.{MINIMUM_MINOR} or later",
                decoder.endpoint()
            )));
        }
        // Lix answers with its own 1.35 whatever is offered and never lowers it, and CppNix lowers
        // to what's offered, so the smaller of the two is what both ends speak.
        let minor = minor.min(OFFERED_MINOR);
        // the obsolete CPU affinity flag and reserve-space flag, both off.
        self.writer.message.u64(0).u64(0);
        self.writer.flush().await?;
        let decoder = &mut self.reader.decoder;
        let daemon_version = decoder.text().await?;
        let trust = match decoder.u64().await? {
            0 => Trust::Unknown,
            1 => Trust::Trusted,
            2 => Trust::Untrusted,
            other => return Err(decoder.protocol(format!("trust word {other}"))),
        };
        self.reader.finish_work("open the connection").await?;
        Ok(Hello {
            minor,
            daemon_version,
            trust,
        })
    }

    /// ends the connection the way the daemon expects a client to. it sends no more requests,
    /// then waits until the daemon has hung up its end. so whatever the daemon held for this
    /// connection is released by the time this returns.
    async fn close(mut self) -> Result<(), TransportError> {
        let endpoint = self.writer.endpoint.to_string();
        let failed = |source| TransportError::Connection {
            endpoint: endpoint.clone(),
            source,
        };
        self.writer.flush().await?;
        self.writer.stream.shutdown().await.map_err(failed)?;
        drop(self.writer);
        tokio::io::copy(self.reader.decoder.reader(), &mut tokio::io::sink())
            .await
            .map_err(failed)?;
        if let Some(mut child) = self.child.take() {
            child.wait().await.map_err(failed)?;
        }
        Ok(())
    }
}

/// at most `limit` connections, opened when first needed and kept for the next operation.
#[derive(Debug)]
pub(crate) struct Pool {
    endpoint: Endpoint,
    label: Arc<str>,
    pub(crate) dir: StoreDir,
    idle: Mutex<Vec<Connection>>,
    slots: Arc<Semaphore>,
    limit: usize,
    /// what the daemon said of itself, from whichever connection of the store opened first.
    hello: Arc<OnceLock<Hello>>,
    /// greets a [`Pool::fill`] started that haven't ended. while there are any, a caller with no
    /// idle connection waits for one rather than opening its own beside them.
    filling: AtomicUsize,
    /// told whenever a connection goes idle or a fill's greet ends, opened or not.
    changed: Notify,
    /// when each connection the store opened was opened, shared by its pools.
    openings: Arc<Openings>,
    local: Arc<Local>,
}

/// what every pool of one store shares. it's what the daemon said of itself, from whichever
/// connection opened first, and when each connection was opened. it's also the process's
/// connections to daemons here, which a connection to one joins while it's open.
#[derive(Clone)]
pub(crate) struct Shared {
    pub(crate) hello: Arc<OnceLock<Hello>>,
    pub(crate) openings: Arc<Openings>,
    pub(crate) local: Arc<Local>,
}

impl Shared {
    pub(crate) fn new(local: Arc<Local>) -> Self {
        Self {
            hello: Arc::default(),
            openings: Arc::default(),
            local,
        }
    }
}

impl Pool {
    pub(crate) fn new(
        endpoint: Endpoint,
        dir: StoreDir,
        limit: NonZeroUsize,
        Shared {
            hello,
            openings,
            local,
        }: Shared,
    ) -> Self {
        Self {
            label: Arc::from(endpoint.to_string()),
            endpoint,
            dir,
            idle: Mutex::new(Vec::new()),
            slots: Arc::new(Semaphore::new(limit.get())),
            limit: limit.get(),
            hello,
            filling: AtomicUsize::new(0),
            changed: Notify::new(),
            openings,
            local,
        }
    }

    fn keep_idle(&self, connection: Connection) {
        self.idle
            .lock()
            .expect("no panic holds the pool's lock")
            .push(connection);
        self.changed.notify_waiters();
    }

    /// an idle connection, or a new one once no fill's greet is still pending. a fill opening
    /// connections already will hand one over sooner than a handshake of the caller's own.
    async fn idle_or_new(&self) -> Result<Connection, TransportError> {
        loop {
            // armed before the checks, so a connection kept or a greet ended between them wakes it.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let idle = self
                .idle
                .lock()
                .expect("no panic holds the pool's lock")
                .pop();
            if let Some(connection) = idle {
                return Ok(connection);
            }
            if self.filling.load(Ordering::Acquire) == 0 {
                return self.connection().await;
            }
            changed.await;
        }
    }

    /// a new connection, whose handshake tells the store who it's talking to if none has yet.
    async fn connection(&self) -> Result<Connection, TransportError> {
        let (connection, hello) =
            Connection::open(&self.endpoint, self.label.clone(), &self.local).await?;
        self.hello.get_or_init(|| hello);
        self.openings.keep(connection.opening.opening.clone());
        Ok(connection)
    }

    pub(crate) fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub(crate) fn limit(&self) -> usize {
        self.limit
    }

    /// how many operation slots no operation holds now.
    pub(crate) fn free_slots(&self) -> usize {
        self.slots.available_permits()
    }

    /// how many connections are open and waiting for an operation now.
    pub(crate) fn idle(&self) -> usize {
        self.idle
            .lock()
            .expect("no panic holds the pool's lock")
            .len()
    }

    /// waits for a free slot and returns an idle connection, or a new one.
    pub(crate) async fn acquire(self: &Arc<Self>) -> Result<Pooled, TransportError> {
        let permit = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .expect("the pool's semaphore is never closed");
        let connection = self.idle_or_new().await?;
        Ok(Pooled {
            connection: Some(connection),
            pool: self.clone(),
            _permit: permit,
        })
    }

    /// a connection that leaves the pool for good and takes no slot, for a hold. the hold keeps it
    /// for as long as the caller keeps the hold, and a slot held that long could starve every
    /// operation. an idle one is taken if there is one. a new connection costs a handshake on the
    /// path of whatever asked, and on a socket-activated daemon a process of its own. the pool
    /// opens another when an operation next needs one.
    pub(crate) async fn take_unpooled(&self) -> Result<Connection, TransportError> {
        self.idle_or_new().await
    }

    /// opens a connection outside any slot and keeps it idle for the first operation.
    pub(crate) async fn greet(&self) -> Result<(), TransportError> {
        let connection = self.connection().await?;
        self.keep_idle(connection);
        Ok(())
    }

    /// opens `count` connections side by side outside any slot and keeps them idle, so the
    /// operations that run together first find them open. dropped part way, it ends every greet
    /// still unanswered, which closes its connection.
    pub(crate) async fn fill(self: &Arc<Self>, count: usize) -> Result<(), TransportError> {
        let mut opening = tokio::task::JoinSet::new();
        for _ in 0..count {
            let pending = Pending::start(self);
            opening.spawn(async move { pending.0.greet().await });
        }
        while let Some(opened) = opening.join_next().await {
            opened.expect("a greeting is never aborted while its fill runs, and doesn't panic")?;
        }
        Ok(())
    }
}

/// a fill's greet from its spawn until it ends, answered, failed or dropped. when it ends, callers
/// waiting for a connection look again, and open their own once none is pending. it's made before
/// the spawn and moved into the task, so a task aborted before its first poll still drops it.
struct Pending(Arc<Pool>);

impl Pending {
    fn start(pool: &Arc<Pool>) -> Self {
        pool.filling.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(pool))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.filling.fetch_sub(1, Ordering::AcqRel);
        self.0.changed.notify_waiters();
    }
}

impl Pool {
    /// closes every idle connection and waits for each daemon to hang up.
    pub(crate) async fn close_idle(&self) -> Result<(), TransportError> {
        let idle = std::mem::take(&mut *self.idle.lock().expect("no panic holds the pool's lock"));
        for connection in idle {
            connection.close().await?;
        }
        Ok(())
    }
}

/// a connection out of the pool. dropped, it closes the connection. only [`Pooled::release`]
/// returns it for reuse, which a caller does once an operation's reply has been read in full.
///
/// after an error the stream may hold half a reply. the daemon also drops a connection itself
/// after an error raised before an operation starts (`processConnection` in CppNix 2.35.3
/// `src/libstore/daemon.cc`, and in Lix 2.95.4 and 2.96.0 `lix/libstore/daemon.cc`). closing ends
/// whatever the daemon was doing for it, since the daemon watches its end for a hangup and
/// interrupts a running build.
#[derive(Debug)]
pub(crate) struct Pooled {
    connection: Option<Connection>,
    pool: Arc<Pool>,
    _permit: OwnedSemaphorePermit,
}

impl Pooled {
    pub(crate) fn release(mut self) {
        let connection = self
            .connection
            .take()
            .expect("a pooled connection is released once");
        self.pool.keep_idle(connection);
    }
}

impl std::ops::Deref for Pooled {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.connection.as_ref().expect("held until released")
    }
}

impl std::ops::DerefMut for Pooled {
    fn deref_mut(&mut self) -> &mut Connection {
        self.connection.as_mut().expect("held until released")
    }
}
