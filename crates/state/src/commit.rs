//! the committer: the one thread that runs this process's writes. each write a caller asks for
//! joins a bounded queue, and the committer takes everything waiting there into one transaction,
//! each write under a savepoint of its own, then answers every caller once that transaction has
//! committed, and, when what it kept is a kind whose loss isn't a miss, once the WAL holding it is
//! on the disk. why writes are grouped, what a failure takes with it, what a lost commit costs and
//! how long the thread lives are in docs/explanation/architecture.md, under Caches and roots.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use rusqlite::{Connection, TransactionBehavior};
use tokio::sync::{mpsc, oneshot};

use crate::StateError;
use crate::database::{Read, Write, failure};
use crate::durability::Durability;

/// writes waiting for the committer before a caller has to wait to queue its own. a build's
/// writes are a few hundred bytes of closure each, so this bounds memory, not throughput.
const QUEUE: usize = 1024;
/// the most writes one transaction takes, so one commit's batch, and the time its callers wait
/// for it, stays short however far behind the committer is.
const GROUP: usize = 256;

/// what a write's caller hears: its value or its error, or the panic it raised.
type Answer<T> = std::thread::Result<Result<T, StateError>>;

/// a queued write, with the caller waiting for it.
trait Job: Send {
    /// runs the write in the committer's open transaction, and says whether what it did stays.
    fn run(&mut self, write: &Write<'_>) -> bool;
    /// answers the caller once the transaction has ended, with `failed` when it didn't commit.
    fn answer(self: Box<Self>, failed: Option<&StateError>, path: &Path);
}

struct Queued<T, F> {
    run: Option<F>,
    value: Option<Answer<T>>,
    reply: oneshot::Sender<Answer<T>>,
}

impl<T, F> Job for Queued<T, F>
where
    T: Send,
    F: FnOnce(&Write<'_>) -> Result<T, StateError> + Send,
{
    fn run(&mut self, write: &Write<'_>) -> bool {
        let run = self.run.take().expect("a queued write runs once");
        // a panic stays with the write that raised it: its savepoint rolls back, the rest of the
        // group commits, and the caller's thread carries on with it.
        let value = std::panic::catch_unwind(AssertUnwindSafe(|| run(write)));
        let kept = matches!(value, Ok(Ok(_)));
        self.value = Some(value);
        kept
    }

    fn answer(mut self: Box<Self>, failed: Option<&StateError>, path: &Path) {
        // a write that never ran goes before its caller hears, so nothing it holds outlives the
        // answer.
        drop(self.run.take());
        let answer = match (self.value.take(), failed) {
            (Some(Err(panic)), _) => Err(panic),
            (Some(Ok(Err(error))), _) => Ok(Err(error)),
            (Some(Ok(Ok(value))), None) => Ok(Ok(value)),
            (_, Some(failure)) => Ok(Err(shared(failure, path))),
            (None, None) => Ok(Err(StateError::Stopped {
                path: path.to_owned(),
            })),
        };
        // a caller that stopped waiting gave up on the answer, not on the write.
        let _ = self.reply.send(answer);
    }
}

/// the copy of a transaction's failure each write in it is answered with.
fn shared(failure: &StateError, path: &Path) -> StateError {
    match failure {
        StateError::Busy { path, waited } => StateError::Busy {
            path: path.clone(),
            waited: *waited,
        },
        other => StateError::Group {
            path: path.to_owned(),
            detail: other.to_string(),
        },
    }
}

/// what a test reads about how writes were grouped: write transactions committed, and writes
/// asked for that haven't started running yet.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Probe {
    pub(crate) commits: std::sync::atomic::AtomicUsize,
    pub(crate) waiting: std::sync::atomic::AtomicUsize,
    /// each commit's durability, in commit order.
    pub(crate) durabilities: std::sync::Mutex<Vec<Durability>>,
}

pub(crate) struct Committer {
    path: PathBuf,
    queue: Option<mpsc::Sender<Box<dyn Job>>>,
    thread: Option<JoinHandle<()>>,
    #[cfg(test)]
    pub(crate) probe: std::sync::Arc<Probe>,
}

impl Committer {
    /// starts the committer on `connection`, which it keeps for its whole life.
    pub(crate) fn start(connection: Connection, path: &Path) -> Result<Self, StateError> {
        let (queue, waiting) = mpsc::channel(QUEUE);
        #[cfg(test)]
        let probe = std::sync::Arc::new(Probe::default());
        let thread = std::thread::Builder::new()
            .name("shikumi-state-commit".to_owned())
            .spawn({
                let path = path.to_owned();
                #[cfg(test)]
                let probe = probe.clone();
                move || {
                    let _site = shikumi_parallel::thread_site();
                    commit(
                        connection,
                        &path,
                        waiting,
                        #[cfg(test)]
                        &probe,
                    )
                }
            })
            .map_err(|source| StateError::Io {
                path: path.to_owned(),
                source,
            })?;
        Ok(Self {
            path: path.to_owned(),
            queue: Some(queue),
            thread: Some(thread),
            #[cfg(test)]
            probe,
        })
    }

    /// queues `run` and waits for its answer, which comes once its transaction has committed. a
    /// caller dropped while it waits leaves the write queued, and it still commits.
    pub(crate) async fn write<T, F>(&self, run: F) -> Result<T, StateError>
    where
        T: Send + 'static,
        F: FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    {
        let (job, answer) = self.job(run);
        self.queue().send(job).await.map_err(|_| self.stopped())?;
        self.answered(answer.await)
    }

    /// [`Committer::write`] for a caller off the runtime, which blocks while it waits.
    pub(crate) fn write_blocking<T, F>(&self, run: F) -> Result<T, StateError>
    where
        T: Send + 'static,
        F: FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    {
        let (job, answer) = self.job(run);
        self.queue()
            .blocking_send(job)
            .map_err(|_| self.stopped())?;
        self.answered(answer.blocking_recv())
    }

    fn job<T, F>(&self, run: F) -> (Box<dyn Job>, oneshot::Receiver<Answer<T>>)
    where
        T: Send + 'static,
        F: FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    {
        #[cfg(test)]
        self.probe
            .waiting
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (reply, answer) = oneshot::channel();
        let job = Box::new(Queued {
            run: Some(run),
            value: None,
            reply,
        });
        (job, answer)
    }

    fn queue(&self) -> &mpsc::Sender<Box<dyn Job>> {
        self.queue
            .as_ref()
            .expect("the queue closes only when the committer is dropped")
    }

    fn answered<T>(
        &self,
        answer: Result<Answer<T>, oneshot::error::RecvError>,
    ) -> Result<T, StateError> {
        match answer {
            Ok(Ok(result)) => result,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            // the committer went without answering, so the write may or may not have committed.
            Err(_) => Err(self.stopped()),
        }
    }

    fn stopped(&self) -> StateError {
        StateError::Stopped {
            path: self.path.clone(),
        }
    }
}

impl Drop for Committer {
    fn drop(&mut self) {
        // closing the queue ends the committer's loop once it has answered what's queued.
        drop(self.queue.take());
        let Some(thread) = self.thread.take() else {
            return;
        };
        // the last handle can go inside a write, on the committer itself, which can't wait for
        // its own end; it's already on its way out of the loop.
        if thread.thread().id() == std::thread::current().id() {
            return;
        }
        // the committer answers what's queued before it ends, each commit waiting for the disk,
        // so on a runtime the wait goes to its blocking pool rather than holding a worker. nothing
        // awaits that join, and a runtime shutting down may drop it unstarted; losing it loses
        // nothing, since the closed queue ends the committer's loop whether or not the wait ever
        // runs, so the drain finishes either way. a write still queued here is one whose caller
        // stopped waiting for its answer, and nothing waits on it: a hand-over's rows and records
        // are one write its build waits on.
        match tokio::runtime::Handle::try_current() {
            Ok(_) => {
                shikumi_parallel::start_blocking(move || thread.join());
            }
            Err(_) => {
                let _ = thread.join();
            }
        }
    }
}

/// the committer's loop: a group of everything waiting, up to [`GROUP`], per transaction.
fn commit(
    mut connection: Connection,
    path: &Path,
    mut waiting: mpsc::Receiver<Box<dyn Job>>,
    #[cfg(test)] probe: &Probe,
) {
    let mut group: Vec<Box<dyn Job>> = Vec::with_capacity(GROUP);
    let mut wal = Wal::new(path);
    while let Some(first) = waiting.blocking_recv() {
        group.push(first);
        while group.len() < GROUP {
            match waiting.try_recv() {
                Ok(job) => group.push(job),
                Err(_) => break,
            }
        }
        let failed = run_group(
            &mut connection,
            path,
            &mut group,
            #[cfg(test)]
            probe,
        )
        .and_then(|durability| match durability {
            Durability::Synchronous => wal.sync(),
            Durability::Lossy => Ok(()),
        })
        .err();
        for job in group.drain(..) {
            job.answer(failed.as_ref(), path);
        }
    }
}

/// runs a group in one transaction and commits it, returning the strictest durability of the
/// writes it kept.
fn run_group(
    connection: &mut Connection,
    path: &Path,
    group: &mut [Box<dyn Job>],
    #[cfg(test)] probe: &Probe,
) -> Result<Durability, StateError> {
    let mut durability = Durability::Lossy;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failure(path, "start a write"))
        .map_err(|error| crate::database::waited(error, path))?;
    for job in group.iter_mut() {
        transaction
            .execute_batch("SAVEPOINT queued")
            .map_err(failure(path, "start a queued write"))?;
        #[cfg(test)]
        probe
            .waiting
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        let write = Write::new(Read {
            connection: &transaction,
            path,
        });
        let kept = job.run(&write);
        if kept {
            durability = durability.max(write.durability());
        }
        let end = if kept {
            "RELEASE queued"
        } else {
            "ROLLBACK TO queued; RELEASE queued"
        };
        transaction
            .execute_batch(end)
            .map_err(failure(path, "end a queued write"))?;
    }
    transaction
        .commit()
        .map_err(failure(path, "commit a write"))
        .map_err(|error| crate::database::waited(error, path))?;
    #[cfg(test)]
    {
        probe
            .commits
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        probe
            .durabilities
            .lock()
            .expect("no panic holds the probe")
            .push(durability);
    }
    Ok(durability)
}

/// the database's WAL, which a durable commit syncs before its writers hear it committed: the
/// commit's frames, and every earlier commit's, are then on the disk. it's opened on the first
/// sync, since the file exists once a write has committed, and kept for the committer's life.
struct Wal {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl Wal {
    fn new(database: &Path) -> Self {
        let mut path = database.as_os_str().to_owned();
        path.push("-wal");
        Self {
            path: PathBuf::from(path),
            file: None,
        }
    }

    fn sync(&mut self) -> Result<(), StateError> {
        let io = |source| StateError::Io {
            path: self.path.clone(),
            source,
        };
        let file = match &self.file {
            Some(file) => file,
            None => self
                .file
                .insert(std::fs::File::open(&self.path).map_err(io)?),
        };
        file.sync_data().map_err(io)
    }
}
