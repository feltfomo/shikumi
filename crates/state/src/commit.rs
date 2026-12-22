//! the committer, the one thread that runs this process's writes. it takes everything its bounded
//! queue holds into one transaction, each write under a savepoint of its own. when it answers,
//! why writes are grouped, what a failure takes with it, what a lost commit costs, how long the
//! thread lives and why it never checkpoints are in docs/architecture/roots-and-state.md.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, TransactionBehavior};
use shikumi_parallel::thread::Dedicated;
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

/// what a write's caller hears: its value or its error, or the panic it raised, and when its parts
/// ran.
type Answer<T> = (std::thread::Result<Result<T, StateError>>, WriteTimes);

/// when a write's parts ran, each from and to on the monotonic clock, one after another in the
/// order of the fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WriteTimes {
    /// waiting in the committer's queue until its group's transaction began.
    pub queue: (u64, u64),
    /// that transaction's wait for SQLite's write lock.
    pub lock: (u64, u64),
    /// the writes of its group that ran before it.
    pub before: (u64, u64),
    /// its own run.
    pub rows: (u64, u64),
    /// the writes of its group that ran after it.
    pub after: (u64, u64),
    /// SQLite's commit.
    pub commit: (u64, u64),
    /// the WAL's sync where the group asked for one, empty where it didn't.
    pub sync: (u64, u64),
    /// the WAL's size in pages at the commit's hook, none where the commit called no hook.
    pub wal_pages: Option<u32>,
}

/// when a group's transaction took SQLite's write lock, when it committed and what the WAL's hook
/// saw inside that commit, and when its WAL was synced.
#[derive(Debug, Clone, Copy, Default)]
struct Ended {
    lock: (u64, u64),
    commit: (u64, u64),
    hooked: Option<Hooked>,
    sync: (u64, u64),
}

/// what the WAL's hook saw of the commit that called it: the WAL's size in pages then.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Hooked {
    pages: u32,
}

/// the hook SQLite calls inside each commit of `connection` once the commit's frames are in the
/// WAL. it takes the place of SQLite's own, `sqlite3WalDefaultHook` (sqlite3.c 3.54.1), which
/// would checkpoint inside the commit once the WAL reached its threshold. this one checkpoints
/// nothing, so a commit never pays for the WAL's size, and only keeps what it saw for the
/// commit's times. the database's checkpointer copies the WAL.
fn watch_wal(
    connection: &mut Connection,
    path: &Path,
) -> Result<std::sync::Arc<Mutex<Option<Hooked>>>, StateError> {
    let seen = std::sync::Arc::new(Mutex::new(None));
    let hook = {
        let seen = std::sync::Arc::clone(&seen);
        move |_: &mut rusqlite::hooks::Wal, pages: std::ffi::c_int| {
            *seen.lock().expect("no panic holds the WAL hook's reading") = Some(Hooked {
                pages: u32::try_from(pages).unwrap_or(0),
            });
            Ok(())
        }
    };
    connection
        .wal_hook(Some(hook))
        .map_err(failure(path, "watch the WAL"))?;
    Ok(seen)
}

/// whether the committer is committing its group now, which the commit hook of [`commits_alone`]
/// reads.
type Committing = std::sync::Arc<std::sync::atomic::AtomicBool>;

/// has SQLite roll back every commit of `connection` the committer didn't ask for. a statement can
/// end the group's transaction itself, as an `OR ROLLBACK` whose constraint fails does, and each
/// one its write runs after that would commit by itself.
fn commits_alone(connection: &mut Connection) -> rusqlite::Result<Committing> {
    let committing = Committing::default();
    connection.commit_hook(Some({
        let committing = committing.clone();
        move || !committing.load(std::sync::atomic::Ordering::Relaxed)
    }))?;
    Ok(committing)
}

/// a queued write, with the caller waiting for it.
trait Job: Send {
    /// runs the write in the committer's open transaction, and says whether what it did stays.
    fn run(&mut self, write: &Write<'_>) -> bool;
    /// answers the caller once the transaction has ended, with `failed` when it didn't commit.
    fn answer(self: Box<Self>, failed: Option<&StateError>, path: &Path, ended: Ended);
}

struct Queued<T, F> {
    run: Option<F>,
    value: Option<std::thread::Result<Result<T, StateError>>>,
    reply: oneshot::Sender<Answer<T>>,
    queued_ns: u64,
    /// its own run, once it has run.
    rows: Option<(u64, u64)>,
}

impl<T, F> Job for Queued<T, F>
where
    T: Send,
    F: FnOnce(&Write<'_>) -> Result<T, StateError> + Send,
{
    fn run(&mut self, write: &Write<'_>) -> bool {
        let run = self.run.take().expect("a queued write runs once");
        let from = shikumi_parallel::monotonic_ns();
        // a panic stays with the write that raised it. its savepoint rolls back, the rest of the
        // group commits, and the caller's thread carries on with it.
        let value = std::panic::catch_unwind(AssertUnwindSafe(|| run(write)));
        self.rows = Some((from, shikumi_parallel::monotonic_ns()));
        let kept = matches!(value, Ok(Ok(_)));
        self.value = Some(value);
        kept
    }

    fn answer(mut self: Box<Self>, failed: Option<&StateError>, path: &Path, ended: Ended) {
        // a write that never ran has its own run where the commit began, so its parts still
        // follow each other.
        let rows = self.rows.unwrap_or((ended.commit.0, ended.commit.0));
        let times = WriteTimes {
            queue: (self.queued_ns, ended.lock.0.max(self.queued_ns)),
            lock: ended.lock,
            before: (ended.lock.1, rows.0),
            rows,
            after: (rows.1, ended.commit.0),
            commit: ended.commit,
            sync: ended.sync,
            wal_pages: ended.hooked.map(|hooked| hooked.pages),
        };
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
        let _ = self.reply.send((answer, times));
    }
}

/// the copy of a transaction's failure each write in it is answered with.
fn shared(failure: &StateError, path: &Path) -> StateError {
    match failure {
        StateError::Busy { path, waited } => StateError::Busy {
            path: path.clone(),
            waited: *waited,
        },
        StateError::Group { path, detail } => StateError::Group {
            path: path.clone(),
            detail: detail.clone(),
        },
        other => StateError::Group {
            path: path.to_owned(),
            detail: other.to_string(),
        },
    }
}

/// what a test reads about how writes were grouped.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Probe {
    /// write transactions committed.
    pub(crate) commits: std::sync::atomic::AtomicUsize,
    /// writes asked for that haven't started running yet.
    pub(crate) waiting: std::sync::atomic::AtomicUsize,
    /// each commit's durability, in commit order.
    pub(crate) durabilities: std::sync::Mutex<Vec<Durability>>,
    /// nanoseconds a durable commit's WAL sync is held for, so a test can plant a slow disk.
    pub(crate) sync_delay_ns: std::sync::atomic::AtomicU64,
    /// a checkpoint held open until the test lets it go, so a test orders a commit against it
    /// rather than timing one. it holds whether it's armed, whether the checkpoint has begun its
    /// hold, and whether it's let go.
    pub(crate) checkpoint_hold: std::sync::Mutex<CheckpointHold>,
    pub(crate) checkpoint_held: std::sync::Condvar,
    /// [`CHECKPOINTS_BACK`] as the committer started.
    checkpoints_back: std::sync::atomic::AtomicBool,
}

/// where a planted checkpoint hold stands.
#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct CheckpointHold {
    pub(crate) armed: bool,
    pub(crate) holding: bool,
    pub(crate) released: bool,
}

#[cfg(test)]
impl Probe {
    /// holds the checkpoint running on this thread, where a test armed a hold, until it's let go.
    pub(crate) fn hold_checkpoint(&self) {
        let mut hold = self
            .checkpoint_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !hold.armed {
            return;
        }
        hold.holding = true;
        self.checkpoint_held.notify_all();
        while !hold.released {
            hold = self
                .checkpoint_held
                .wait(hold)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// waits until an armed checkpoint has begun its hold.
    pub(crate) fn checkpoint_holding(&self) {
        let mut hold = self
            .checkpoint_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !hold.holding {
            hold = self
                .checkpoint_held
                .wait(hold)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    /// lets a held checkpoint go.
    pub(crate) fn release_checkpoint(&self) {
        self.checkpoint_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .released = true;
        self.checkpoint_held.notify_all();
    }
}

pub(crate) struct Committer {
    path: PathBuf,
    queue: Option<mpsc::Sender<Box<dyn Job>>>,
    /// joined as the committer drops, off any runtime worker, as [`Dedicated`] does.
    thread: Option<Dedicated<()>>,
    #[cfg(test)]
    pub(crate) probe: std::sync::Arc<Probe>,
}

impl Committer {
    /// starts the committer on `connection`, which it keeps for its whole life, once SQLite's own
    /// checkpoint is off on it. the committer never checkpoints, so a commit costs its rows and
    /// nothing that grows with the WAL. nothing but the committer commits on it either. a
    /// connection that can't promise both isn't started.
    pub(crate) fn start(mut connection: Connection, path: &Path) -> Result<Self, StateError> {
        checkpoints_off(&connection).map_err(|source| StateError::Database {
            path: path.to_owned(),
            operation: "turn off SQLite's automatic checkpoint for the committer",
            source,
        })?;
        let committing = commits_alone(&mut connection)
            .map_err(failure(path, "watch the committer's commits"))?;
        let (queue, waiting) = mpsc::channel(QUEUE);
        #[cfg(test)]
        let probe = std::sync::Arc::new(Probe {
            checkpoints_back: std::sync::atomic::AtomicBool::new(
                CHECKPOINTS_BACK.with(std::cell::Cell::get),
            ),
            ..Probe::default()
        });
        let thread = shikumi_parallel::thread::dedicated("state-commit", {
            let path = path.to_owned();
            #[cfg(test)]
            let probe = probe.clone();
            move || {
                commit(
                    connection,
                    (&path, &committing),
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
    pub(crate) async fn write<T, F>(&self, run: F) -> Result<(T, WriteTimes), StateError>
    where
        T: Send + 'static,
        F: FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    {
        let (job, answer) = self.job(run);
        self.queue().send(job).await.map_err(|_| self.stopped())?;
        self.answered(answer.await)
    }

    /// [`Committer::write`] for a caller off the runtime, which blocks while it waits.
    pub(crate) fn write_blocking<T, F>(&self, run: F) -> Result<(T, WriteTimes), StateError>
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
            queued_ns: shikumi_parallel::monotonic_ns(),
            rows: None,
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
    ) -> Result<(T, WriteTimes), StateError> {
        match answer {
            Ok((Ok(result), times)) => result.map(|value| (value, times)),
            Ok((Err(panic), _)) => std::panic::resume_unwind(panic),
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
        // closing the queue ends the committer's loop once it has answered what's queued, so the
        // join that follows, on the thread's drop, ends whether or not it's waited for. a write
        // still queued here is one whose caller stopped waiting for its answer, and nothing waits
        // on it. a hand-over's rows and records are one write its build waits on.
        drop(self.queue.take());
        drop(self.thread.take());
    }
}

/// turns SQLite's automatic checkpoint off on `connection`, or gives the error SQLite gave. a
/// test makes it refuse on its thread.
fn checkpoints_off(connection: &Connection) -> rusqlite::Result<()> {
    #[cfg(test)]
    if REFUSE_CHECKPOINTS_OFF.with(std::cell::Cell::get) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    connection.pragma_update(None, "wal_autocheckpoint", 0)
}

/// SQLite's own `wal_autocheckpoint`, in pages, which a committer that lost [`checkpoints_off`]
/// would run with (libsqlite3-sys 0.39.1, sqlite3/sqlite3.c, `SQLITE_DEFAULT_WAL_AUTOCHECKPOINT`).
#[cfg(test)]
pub(crate) const AUTOCHECKPOINT_DEFAULT: u32 = 1000;

#[cfg(test)]
thread_local! {
    /// set, [`checkpoints_off`] on this thread fails as SQLite refusing the pragma would.
    pub(crate) static REFUSE_CHECKPOINTS_OFF: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// set, a committer started on this thread gives SQLite's own checkpoint back once its hook is
    /// in, so a test can show its check fails on a committer that checkpoints.
    pub(crate) static CHECKPOINTS_BACK: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// the committer's loop, which takes a group of everything waiting, up to [`GROUP`], per
/// transaction.
fn commit(
    mut connection: Connection,
    (path, committing): (&Path, &Committing),
    mut waiting: mpsc::Receiver<Box<dyn Job>>,
    #[cfg(test)] probe: &std::sync::Arc<Probe>,
) {
    let mut group: Vec<Box<dyn Job>> = Vec::with_capacity(GROUP);
    let mut wal = Wal::new(path);
    // `start` turned SQLite's automatic checkpoint off, which also takes its hook away (sqlite3.c
    // 3.54.1, `sqlite3_wal_autocheckpoint`). so a connection that then refuses the watching hook
    // still checkpoints nothing, and all that's lost is the commits' split.
    let hooked = watch_wal(&mut connection, path).ok();
    // a test's committer that checkpoints, as one that lost both the setting and the hook would.
    // the pragma puts SQLite's own hook back in place of the watching one.
    #[cfg(test)]
    if probe
        .checkpoints_back
        .load(std::sync::atomic::Ordering::SeqCst)
    {
        let _ = connection.pragma_update(None, "wal_autocheckpoint", AUTOCHECKPOINT_DEFAULT);
    }
    while let Some(first) = waiting.blocking_recv() {
        group.push(first);
        while group.len() < GROUP {
            match waiting.try_recv() {
                Ok(job) => group.push(job),
                Err(_) => break,
            }
        }
        let mut ended = Ended::default();
        let seen = |taken: &mut Option<Hooked>| {
            if let Some(hooked) = &hooked {
                *taken = hooked
                    .lock()
                    .expect("no panic holds the WAL hook's reading")
                    .take();
            }
        };
        // a commit that writes no frame calls no hook, so an earlier commit's reading goes first.
        seen(&mut None);
        let ran = run_group(
            &mut connection,
            (path, committing),
            (&mut group, &mut ended),
            #[cfg(test)]
            probe,
        );
        ended.commit.1 = shikumi_parallel::monotonic_ns();
        seen(&mut ended.hooked);
        ended.sync = (ended.commit.1, ended.commit.1);
        let failed = match ran {
            Ok(Durability::Synchronous) => {
                #[cfg(test)]
                shikumi_parallel::pause(std::time::Duration::from_nanos(
                    probe
                        .sync_delay_ns
                        .load(std::sync::atomic::Ordering::SeqCst),
                ));
                let synced = wal.sync();
                ended.sync.1 = shikumi_parallel::monotonic_ns();
                synced.err()
            }
            Ok(Durability::Lossy) => None,
            Err(error) => Some(error),
        };
        for job in group.drain(..) {
            job.answer(failed.as_ref(), path, ended);
        }
    }
}

/// runs a group in one transaction and commits it, returning the strictest durability of the
/// writes it kept, and marks in `ended` when it took the write lock and began to commit. a write
/// that ended the transaction fails the group there, with the writes after it not run.
fn run_group(
    connection: &mut Connection,
    (path, committing): (&Path, &Committing),
    (group, ended): (&mut [Box<dyn Job>], &mut Ended),
    #[cfg(test)] probe: &Probe,
) -> Result<Durability, StateError> {
    let mut durability = Durability::Lossy;
    let began = shikumi_parallel::monotonic_ns();
    // a failed begin leaves every part from here empty at the commit's start.
    ended.lock = (began, began);
    ended.commit.0 = began;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failure(path, "start a write"))
        .map_err(|error| crate::database::waited(error, path))?;
    ended.lock.1 = shikumi_parallel::monotonic_ns();
    ended.commit.0 = ended.lock.1;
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
        if transaction.is_autocommit() {
            return Err(StateError::Group {
                path: path.to_owned(),
                detail: "a write grouped with it, or this one, ended the transaction".to_owned(),
            });
        }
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
    ended.commit.0 = shikumi_parallel::monotonic_ns();
    committing.store(true, std::sync::atomic::Ordering::Relaxed);
    let committed = transaction.commit();
    committing.store(false, std::sync::atomic::Ordering::Relaxed);
    committed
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

/// the database's WAL, which a durable commit syncs before its writers hear it committed. the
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
