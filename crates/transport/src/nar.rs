//! NAR readers: of a valid path's NAR, shared by both transports, one that opens its source on the
//! first read and one that holds the source to the size and hash the daemon recorded; and, for a
//! NAR serialized as it's sent, one that reads what a producer writes on the blocking pool, which
//! starts on the first read, with no more producers running at once than the process has cores
//! for its CPU-bound work.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, ready};

use sha2::Digest;
use shikumi_derivation::Sha256;
use tokio::io::{AsyncRead, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{NarReader, PathInfo};

pub(crate) type Opening = Pin<Box<dyn Future<Output = io::Result<NarReader>> + Send>>;

/// a reader that starts its source, a process or a connection, only when it's first read, so a
/// batch of them costs nothing until each one's turn comes.
pub(crate) struct Lazy {
    state: State,
}

enum State {
    Opening(Opening),
    Reading(NarReader),
    Failed,
}

impl Lazy {
    pub(crate) fn new(opening: Opening) -> Self {
        Self {
            state: State::Opening(opening),
        }
    }
}

impl AsyncRead for Lazy {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                State::Opening(opening) => match ready!(opening.as_mut().poll(cx)) {
                    Ok(reader) => this.state = State::Reading(reader),
                    Err(error) => {
                        this.state = State::Failed;
                        return Poll::Ready(Err(error));
                    }
                },
                State::Reading(reader) => return Pin::new(reader).poll_read(cx, buf),
                State::Failed => {
                    return Poll::Ready(Err(io::Error::other(
                        "reading a NAR whose source already failed to open",
                    )));
                }
            }
        }
    }
}

/// how many bytes a reader of a large NAR gathers before it hands them to the pool to hash. at
/// most two batches per reader are in memory, one gathering and one hashing.
const BATCH: usize = 1 << 20;

/// the hash of a NAR so far, carried from one batch to the next, with the batch's buffer coming
/// back to be filled again. hashing is sequential, so the batches of one NAR hash one after
/// another; different NARs hash side by side.
type Hashing = Pin<Box<dyn Future<Output = (sha2::Sha256, Vec<u8>)> + Send>>;

/// passes a NAR through, failing at the end unless it was exactly the recorded size and hash. a
/// short or altered NAR would otherwise reach whatever consumes it, such as a re-add that the
/// daemon then refuses with a less useful message, or worse, a reader that trusts it.
///
/// the bytes go to the consumer as they arrive. the thread that polls this is one of the
/// runtime's, so how they're hashed depends on the recorded size. a NAR below
/// [`shikumi_parallel::POOL_FROM`], as most store paths are, is hashed as it's read, each poll
/// hashing only what that poll read: less than the pool's wake would cost, and never more than a
/// read's buffer at once. a larger one has a copy of its bytes hashed on the data-parallel pool, a
/// batch at a time, so a long hash never holds the runtime's thread from every other task. a
/// reader whose hashing falls a whole batch behind waits for it, so memory stays bounded however
/// fast the source is. the two batches' buffers trade places for the whole read, since a fresh one
/// per batch costs a page fault per page and a copy each time it grows.
pub(crate) struct Verified<R> {
    inner: R,
    path: String,
    expected_size: u64,
    expected_hash: Sha256,
    read: u64,
    /// whether the NAR is small enough to hash as it's read rather than on the pool.
    inline: bool,
    /// bytes read and not yet handed to the pool.
    gathered: Vec<u8>,
    /// the other batch's buffer, emptied, once the pool has handed it back.
    spare: Vec<u8>,
    hash: Hash,
    phase: Phase,
}

/// where the hash so far is: here, or with the pool hashing a batch, which hands it back.
enum Hash {
    Idle(sha2::Sha256),
    Busy(Hashing),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// passing bytes through as the source gives them.
    Reading,
    /// the source ended at the recorded size; what's left is the last batch and the comparison.
    Draining,
    /// the end, or a failure, has been returned.
    Done,
}

impl<R> Verified<R> {
    pub(crate) fn new(inner: R, path: String, info: &PathInfo) -> Self {
        Self {
            inner,
            path,
            expected_size: info.nar_size,
            expected_hash: info.nar_hash,
            read: 0,
            inline: info.nar_size < shikumi_parallel::POOL_FROM as u64,
            gathered: Vec::new(),
            spare: Vec::new(),
            hash: Hash::Idle(sha2::Sha256::new()),
            phase: Phase::Reading,
        }
    }

    fn mismatch(&mut self, detail: String) -> io::Error {
        self.phase = Phase::Done;
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the NAR of '{}' {detail}", self.path),
        )
    }

    /// hands what's gathered to the pool, if there is any and no batch is being hashed.
    fn hand_off(&mut self) {
        if self.gathered.is_empty() {
            return;
        }
        let placeholder = Hash::Idle(sha2::Sha256::new());
        match std::mem::replace(&mut self.hash, placeholder) {
            Hash::Idle(mut hasher) => {
                let batch = std::mem::replace(&mut self.gathered, std::mem::take(&mut self.spare));
                self.hash = Hash::Busy(Box::pin(shikumi_parallel::run(move || {
                    hasher.update(&batch);
                    (hasher, batch)
                })));
            }
            busy => self.hash = busy,
        }
    }

    /// takes the hash back from a finished batch; pending while one is still being hashed.
    fn poll_hashed(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Hash::Busy(hashing) = &mut self.hash {
            let (hasher, mut batch) = ready!(hashing.as_mut().poll(cx));
            batch.clear();
            self.hash = Hash::Idle(hasher);
            self.spare = batch;
        }
        Poll::Ready(())
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Verified<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        match this.phase {
            Phase::Done => return Poll::Ready(Ok(())),
            Phase::Draining => {
                // the last batch, if the pool hashes this NAR, then the comparison.
                loop {
                    ready!(this.poll_hashed(cx));
                    if this.gathered.is_empty() {
                        break;
                    }
                    this.hand_off();
                }
                let Hash::Idle(hasher) =
                    std::mem::replace(&mut this.hash, Hash::Idle(sha2::Sha256::new()))
                else {
                    unreachable!("the last batch was taken back above")
                };
                let hash = Sha256::from_bytes(hasher.finalize().into());
                if hash != this.expected_hash {
                    let expected = this.expected_hash.to_hex();
                    return Poll::Ready(Err(this.mismatch(format!(
                        "hashes to {}, not the recorded {expected}",
                        hash.to_hex()
                    ))));
                }
                this.phase = Phase::Done;
                return Poll::Ready(Ok(()));
            }
            Phase::Reading => {}
        }
        if this.gathered.len() >= BATCH {
            ready!(this.poll_hashed(cx));
            this.hand_off();
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        let fresh = &buf.filled()[before..];
        if fresh.is_empty() {
            if this.read != this.expected_size {
                let (read, expected) = (this.read, this.expected_size);
                return Poll::Ready(Err(
                    this.mismatch(format!("ended after {read} of {expected} bytes"))
                ));
            }
            // the consumer sees the end only once the hash agrees, so it never takes a NAR that
            // turns out wrong for a whole one.
            this.phase = Phase::Draining;
            this.hand_off();
            return Pin::new(this).poll_read(cx, buf);
        }
        this.read += fresh.len() as u64;
        if this.read > this.expected_size {
            let expected = this.expected_size;
            return Poll::Ready(Err(
                this.mismatch(format!("runs past its recorded {expected} bytes"))
            ));
        }
        if this.inline {
            let Hash::Idle(hasher) = &mut this.hash else {
                unreachable!("a NAR hashed as it's read never hands a batch to the pool")
            };
            hasher.update(fresh);
            return Poll::Ready(Ok(()));
        }
        if this.gathered.capacity() == 0 {
            // sized once for the whole batch, or the rest of the NAR if that's smaller, so it
            // never grows by copying.
            let left = usize::try_from(this.expected_size - (this.read - fresh.len() as u64))
                .unwrap_or(usize::MAX);
            this.gathered.reserve_exact(left.min(BATCH + fresh.len()));
        }
        this.gathered.extend_from_slice(fresh);
        if this.gathered.len() >= BATCH && matches!(this.hash, Hash::Idle(_)) {
            this.hand_off();
        }
        Poll::Ready(Ok(()))
    }
}

/// how much of a produced NAR waits between its producer and its reader, in chunks of [`CHUNK`].
const CHUNKS: usize = 4;
const CHUNK: usize = 64 << 10;

/// what writes a produced NAR.
type Produce = Box<dyn FnOnce(&mut dyn io::Write) -> io::Result<()> + Send>;

/// the producers that may run at once, across the process: as many as its data-parallel pool
/// has threads, since each one reads files and serializes, which is work for a core.
fn producers() -> &'static Arc<Semaphore> {
    static PRODUCERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PRODUCERS.get_or_init(|| Arc::new(Semaphore::new(shikumi_parallel::threads())))
}

/// a NAR read as `produce` writes it, on Tokio's blocking pool, so a NAR serialized from disk
/// streams to the daemon without ever being whole in memory: at most a few chunks wait between
/// the two. nothing starts until the first read, as for every NAR reader, and then only once one
/// of the process's [`producers`] is free, so a batch of thousands holds no file open and no
/// thread until its turn, in whatever order its readers are read. an error `produce` returns
/// reaches the reader in the NAR's place. once the reader is dropped, the producer's next write
/// fails and it ends there, so it never outlives its reader by more than one chunk's work.
pub fn produced(
    produce: impl FnOnce(&mut dyn io::Write) -> io::Result<()> + Send + 'static,
) -> NarReader {
    Box::new(Produced {
        state: Producing::Waiting {
            produce: Some(Box::new(produce)),
            permit: Box::pin(producers().clone().acquire_owned()),
        },
        current: Vec::new(),
        at: 0,
    })
}

/// the writing end of [`produced`]: it gathers writes into chunks and sends each whole one.
struct Chunks {
    sender: tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
}

impl Chunks {
    fn send(&mut self) -> io::Result<()> {
        if self.chunk.is_empty() {
            return Ok(());
        }
        let chunk = std::mem::replace(&mut self.chunk, Vec::with_capacity(CHUNK));
        self.sender
            .blocking_send(Ok(chunk))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the NAR's reader is gone"))
    }
}

impl io::Write for Chunks {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let taken = bytes.len().min(CHUNK - self.chunk.len());
        self.chunk.extend_from_slice(&bytes[..taken]);
        if self.chunk.len() == CHUNK {
            self.send()?;
        }
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// the reading end of [`produced`].
struct Produced {
    state: Producing,
    current: Vec<u8>,
    at: usize,
}

type Permit =
    Pin<Box<dyn Future<Output = Result<OwnedSemaphorePermit, tokio::sync::AcquireError>> + Send>>;

enum Producing {
    /// not read yet, or waiting for a producer to be free.
    Waiting {
        produce: Option<Produce>,
        permit: Permit,
    },
    Reading(tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>),
}

impl Producing {
    /// the producer, started on the blocking pool with the permit it holds until it ends.
    fn start(produce: Produce, permit: OwnedSemaphorePermit) -> Self {
        let (sender, chunks) = tokio::sync::mpsc::channel(CHUNKS);
        tokio::task::spawn_blocking(move || {
            let mut writer = Chunks {
                sender,
                chunk: Vec::with_capacity(CHUNK),
            };
            let ended = produce(&mut writer).and_then(|()| writer.send());
            if let Err(error) = ended {
                // a reader that's gone has nothing left to tell.
                let _ = writer.sender.blocking_send(Err(error));
            }
            drop(writer);
            drop(permit);
        });
        Self::Reading(chunks)
    }
}

impl AsyncRead for Produced {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Producing::Waiting { produce, permit } = &mut this.state {
            let permit =
                ready!(permit.as_mut().poll(cx)).expect("the producers' semaphore is never closed");
            let produce = produce
                .take()
                .expect("a waiting reader starts its producer once");
            this.state = Producing::start(produce, permit);
        }
        let Producing::Reading(chunks) = &mut this.state else {
            unreachable!("a reader that isn't waiting is reading");
        };
        while this.at == this.current.len() {
            match ready!(chunks.poll_recv(cx)) {
                Some(Ok(chunk)) => {
                    this.current = chunk;
                    this.at = 0;
                }
                Some(Err(error)) => return Poll::Ready(Err(error)),
                None => return Poll::Ready(Ok(())),
            }
        }
        let taken = buf.remaining().min(this.current.len() - this.at);
        buf.put_slice(&this.current[this.at..this.at + taken]);
        this.at += taken;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shikumi_derivation::{NarNode, StorePath};
    use tokio::io::AsyncReadExt;

    fn info(bytes: &[u8]) -> PathInfo {
        PathInfo {
            path: StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a").unwrap(),
            nar_hash: Sha256::digest(bytes),
            nar_size: bytes.len() as u64,
            references: Default::default(),
            deriver: None,
        }
    }

    fn read_all(reader: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let mut reader = reader;
            let mut out = Vec::new();
            reader.read_to_end(&mut out).await.map(|_| out)
        })
    }

    #[test]
    fn a_nar_of_the_recorded_size_and_hash_passes_through() {
        let nar = NarNode::regular(false, b"x".to_vec()).to_nar().unwrap();
        let verified = Verified::new(&nar.bytes[..], "a".to_owned(), &info(&nar.bytes));
        assert_eq!(read_all(verified).unwrap(), nar.bytes);
    }

    #[test]
    fn a_short_nar_fails_at_its_end() {
        let nar = NarNode::regular(false, b"x".to_vec()).to_nar().unwrap();
        let short = &nar.bytes[..nar.bytes.len() - 8];
        let error = read_all(Verified::new(short, "a".to_owned(), &info(&nar.bytes))).unwrap_err();
        assert!(error.to_string().contains("ended after"), "{error}");
    }

    #[test]
    fn an_altered_nar_of_the_right_size_fails_on_its_hash() {
        let nar = NarNode::regular(false, b"x".to_vec()).to_nar().unwrap();
        let altered = NarNode::regular(false, b"y".to_vec()).to_nar().unwrap();
        let verified = Verified::new(&altered.bytes[..], "a".to_owned(), &info(&nar.bytes));
        let error = read_all(verified).unwrap_err();
        assert!(error.to_string().contains("hashes to"), "{error}");
    }

    /// the CPU time this thread spends in `work`, as the kernel counts it for the thread alone.
    fn thread_cpu<T>(work: impl FnOnce() -> T) -> (T, std::time::Duration) {
        fn now() -> std::time::Duration {
            let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
            // SAFETY: getrusage writes one struct into the pointer, which lives for the call.
            let status = unsafe { libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) };
            assert_eq!(status, 0, "getrusage failed");
            // SAFETY: getrusage returned 0, so it filled the struct.
            let usage = unsafe { usage.assume_init() };
            let time = |t: libc::timeval| {
                std::time::Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000)
            };
            time(usage.ru_utime) + time(usage.ru_stime)
        }
        let start = now();
        let value = work();
        (value, now() - start)
    }

    // the thread that polls a NAR reader is one of the runtime's, and hashing there holds it from
    // every other task for as long as the hash takes. reading has to cost that thread less than
    // hashing the same bytes would; a reader that hashes as it's polled always costs more.
    #[test]
    fn verifying_a_nar_leaves_the_hashing_off_the_reading_thread() {
        let bytes: Vec<u8> = (0..(8 * BATCH) as u32).map(|i| (i % 251) as u8).collect();
        let (hash, hashing) = thread_cpu(|| Sha256::digest(&bytes));
        let info = PathInfo {
            nar_hash: hash,
            ..info(b"")
        };
        let info = PathInfo {
            nar_size: bytes.len() as u64,
            ..info
        };
        let ((), reading) = thread_cpu(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut verified = Verified::new(&bytes[..], "a".to_owned(), &info);
                let mut buffer = vec![0; 64 * 1024];
                while verified.read(&mut buffer).await.unwrap() > 0 {}
            });
        });
        assert!(
            reading < hashing,
            "reading the NAR cost its thread {reading:?}, and hashing it costs {hashing:?}: the hash runs on the thread that reads"
        );
    }

    /// holds every thread of the pool until it's dropped, so nothing handed to the pool meanwhile
    /// can finish.
    struct Occupied {
        release: std::sync::Arc<std::sync::Barrier>,
    }

    impl Occupied {
        fn pool() -> Self {
            use std::sync::{Arc, Barrier};
            let threads = shikumi_parallel::threads();
            let started = Arc::new(Barrier::new(threads + 1));
            let release = Arc::new(Barrier::new(threads + 1));
            for _ in 0..threads {
                let (started, release) = (started.clone(), release.clone());
                shikumi_parallel::rayon::spawn(move || {
                    started.wait();
                    release.wait();
                });
            }
            started.wait();
            Self { release }
        }
    }

    impl Drop for Occupied {
        fn drop(&mut self) {
            self.release.wait();
        }
    }

    /// polls `reader` to its end with a waker that does nothing; false if it ever has to wait.
    fn reads_without_waiting(reader: &mut (impl AsyncRead + Unpin)) -> bool {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let mut buf = ReadBuf::new(&mut buffer);
            match Pin::new(&mut *reader).poll_read(&mut cx, &mut buf) {
                Poll::Ready(Ok(())) if buf.filled().is_empty() => return true,
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(error)) => panic!("{error}"),
                Poll::Pending => return false,
            }
        }
    }

    // a NAR below the cutoff costs less to hash where it's read than the pool's wake would, so
    // it never waits on the pool; from the cutoff up the hash goes to the pool, off the thread
    // that reads. with every pool thread held, the first has to finish and the second can't.
    #[test]
    fn a_small_nar_hashes_where_it_s_read_and_a_large_one_on_the_pool() {
        let of = |size: usize| (0..size).map(|i| (i % 251) as u8).collect::<Vec<u8>>();
        let (small, large) = (
            of(shikumi_parallel::POOL_FROM - 1),
            of(shikumi_parallel::POOL_FROM),
        );
        let pool = Occupied::pool();
        let mut reading = Verified::new(&small[..], "a".to_owned(), &info(&small));
        assert!(
            reads_without_waiting(&mut reading),
            "a NAR below the cutoff waited on the pool to hash it"
        );
        let mut reading = Verified::new(&large[..], "a".to_owned(), &info(&large));
        assert!(
            !reads_without_waiting(&mut reading),
            "a NAR at the cutoff was hashed while every pool thread was held"
        );
        drop(pool);
        read_all(reading).unwrap();
    }

    #[test]
    fn a_lazy_reader_opens_only_when_read() {
        let opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = opened.clone();
        let lazy = Lazy::new(Box::pin(async move {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(&b"bytes"[..]) as NarReader)
        }));
        assert!(!opened.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(read_all(lazy).unwrap(), b"bytes");
        assert!(opened.load(std::sync::atomic::Ordering::SeqCst));
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    // what a producer writes, in writes of any size, reads back whole and in order, across the
    // chunks it's sent in.
    #[test]
    fn a_produced_nar_reads_back_as_written() {
        let written: Vec<u8> = (0..(3 * CHUNK + 17)).map(|i| (i % 251) as u8).collect();
        let expected = written.clone();
        let read = runtime().block_on(async move {
            let mut reader = produced(move |out| {
                for piece in written.chunks(1000) {
                    out.write_all(piece)?;
                }
                Ok(())
            });
            let mut read = Vec::new();
            reader.read_to_end(&mut read).await.map(|_| read)
        });
        assert_eq!(read.unwrap(), expected);
    }

    #[test]
    fn a_producer_s_error_reaches_the_reader() {
        let read = runtime().block_on(async {
            let mut reader = produced(|out| {
                out.write_all(b"part")?;
                Err(io::Error::other("the file changed"))
            });
            let mut read = Vec::new();
            reader.read_to_end(&mut read).await
        });
        assert_eq!(read.unwrap_err().to_string(), "the file changed");
    }

    // a batch of produced NARs far larger than the process's producers runs no producer before
    // it's read, and never more at once than the bound, however its readers are read: here all
    // of them side by side, each producer writing more than its channel holds, so a producer runs
    // until its reader has taken nearly all of it.
    #[test]
    fn producers_start_when_read_and_no_more_than_the_bound_run_at_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bound = shikumi_parallel::threads();
        let (running, most, started) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let read = runtime().block_on(async {
            let readers: Vec<NarReader> = (0..4 * bound + 3)
                .map(|_| {
                    let (running, most, started) = (running.clone(), most.clone(), started.clone());
                    produced(move |out| {
                        started.fetch_add(1, Ordering::SeqCst);
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        let wrote = (0..4 * CHUNKS).try_for_each(|_| out.write_all(&[1; CHUNK]));
                        running.fetch_sub(1, Ordering::SeqCst);
                        wrote
                    })
                })
                .collect();
            tokio::task::yield_now().await;
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(
                started.load(Ordering::SeqCst),
                0,
                "a producer started before its NAR was read"
            );
            let mut reading = tokio::task::JoinSet::new();
            for mut reader in readers {
                reading.spawn(async move {
                    let mut read = Vec::new();
                    reader.read_to_end(&mut read).await.map(|_| read.len())
                });
            }
            let mut read = 0;
            while let Some(done) = reading.join_next().await {
                read += done.unwrap().unwrap();
            }
            read
        });
        assert_eq!(read, (4 * bound + 3) * 4 * CHUNKS * CHUNK);
        let most = most.load(Ordering::SeqCst);
        assert!(
            (1..=bound).contains(&most),
            "{most} producers ran at once, beyond the bound of {bound}"
        );
    }

    // a reader that's dropped part way leaves the producer to fail its next write and end, rather
    // than to block for ever on a channel nobody reads.
    #[test]
    fn a_producer_ends_once_its_reader_is_gone() {
        let (ended, told) = std::sync::mpsc::channel();
        runtime().block_on(async move {
            let mut reader = produced(move |out| {
                let wrote = (0..).try_for_each(|_| out.write_all(&[0; CHUNK]));
                ended.send(wrote.is_err()).unwrap();
                Ok(())
            });
            let mut first = [0; 10];
            reader.read_exact(&mut first).await.unwrap();
        });
        let failed = told
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the producer was still writing ten seconds after its reader went");
        assert!(failed);
    }
}
