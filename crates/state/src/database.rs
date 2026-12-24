//! the database file and the transactions every access goes through. every write starts with
//! `BEGIN IMMEDIATE`, and a write that finds the lock taken waits in the busy handler below, so
//! contention costs time, never a write. within one process every write goes through its
//! committer, so the busy handler only ever waits for another process. why, and how reads run
//! beside the committer, is in docs/architecture/roots-and-state.md, "Transactions", "The
//! committer" and "Reads".

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::{CachedStatement, Connection, ErrorCode, OptionalExtension, TransactionBehavior};
use shikumi_derivation::StorePath;

use crate::StateError;
use crate::commit::Committer;
use crate::durability::{Durability, Kind};
use crate::schema;

/// how long a transaction waits for another command's write before it gives up. every write is
/// a short batch, so a wait this long means a command is stuck, not busy.
const WAIT: Duration = Duration::from_secs(60);
/// connections kept open for reads, and how many reads run at once. a read past them waits for one
/// to come back. a build starts a lookup per unit as units become ready, and a wide graph readies a
/// thousand at once. run together, each would open a connection of its own, three descriptors and
/// a WAL handshake apiece, and run out of descriptors. they're all opened with the database, since
/// a build reads while its compilers run, and opening one then is file work beside them.
const IDLE: usize = 8;

/// what the busy handler tells a [`Contention`] observer while a transaction waits for another
/// command's write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    /// the wait started, once per wait, so a command can say why it's paused.
    Waiting,
    /// one of its sleeps between retries, between two `shikumi_parallel::monotonic_ns` readings,
    /// so a trace can time the wait.
    Slept { from_ns: u64, to_ns: u64 },
}

/// called as a transaction waits for another command holding the write lock, as the wait starts
/// and after each sleep in it.
pub type Contention = Arc<dyn Fn(Busy) + Send + Sync>;

/// the per-user state database. cloning it shares the same connections and committer. its calls
/// block. async code uses the `_blocking` forms, which wait without holding a runtime worker.
#[derive(Clone)]
pub struct Database {
    inner: Arc<Inner>,
    /// the boot a kept session's record is taken and checked in.
    boot: crate::Boot,
    clock: crate::WallClock,
}

struct Inner {
    path: PathBuf,
    /// the kept connections no read holds.
    idle: Mutex<Vec<Connection>>,
    /// signalled as a read gives its connection back to `idle`.
    returned: Condvar,
    /// a permit per read an async caller has on the blocking pool, [`IDLE`] in all, so an async
    /// read waits for its turn without holding a blocking thread.
    running: Arc<tokio::sync::Semaphore>,
    /// writes asked for through any handle on this database, failed ones included.
    writes: AtomicU64,
    /// reads waiting for a kept connection to come back, for a test.
    #[cfg(test)]
    waiting: std::sync::atomic::AtomicUsize,
    committer: Committer,
    /// the one connection that checkpoints the WAL, apart from the committer's, which never does,
    /// so a commit costs its rows and its commit and nothing that grows with the WAL.
    checkpointer: Mutex<Connection>,
}

/// what one passive checkpoint did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checkpointed {
    /// the WAL's size in frames.
    pub wal_frames: u64,
    /// the frames it copied into the database file, which stop at the oldest snapshot a reader
    /// holds.
    pub copied: u64,
    /// when it ran, on the monotonic clock.
    pub ran: (u64, u64),
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

/// a read transaction: one consistent snapshot of the database for as long as it's open.
#[derive(Debug)]
pub struct Read<'a> {
    pub(crate) connection: &'a Connection,
    pub(crate) path: &'a Path,
}

/// a write transaction. it holds the write lock from its start, and everything it does commits
/// together or not at all. it reads what it's about to change through [`Read`], and sees what
/// writes grouped before it in the same transaction did.
///
/// a commit may skip waiting for the disk only when every row it changed was changed by a write
/// that declared a lossy kind, so a write that forgets to declare its kind costs a sync, never a
/// record.
#[derive(Debug)]
pub struct Write<'a> {
    read: Read<'a>,
    /// SQLite's count of changed rows when the transaction began.
    began: u64,
    /// the rows changed by outermost writes of a lossy kind.
    lossy: Cell<u64>,
    /// a write of a kind whose loss isn't a miss was made.
    synchronous: Cell<bool>,
    /// how many declared writes are running, so a write inside another is counted once.
    depth: Cell<u32>,
}

impl<'a> Write<'a> {
    pub(crate) fn new(read: Read<'a>) -> Self {
        let began = read.connection.total_changes();
        Self {
            read,
            began,
            lossy: Cell::new(0),
            synchronous: Cell::new(false),
            depth: Cell::new(0),
        }
    }

    /// runs `write`, a write of `kind`, counting what it changed toward its transaction's
    /// durability. outside this crate, [`Statements`] is the only thing that prepares a statement
    /// that can change a row, so no write there goes without a kind.
    pub fn writing<T>(
        &self,
        kind: Kind,
        write: impl FnOnce(&Statements<'_>) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        if kind.durability() == Durability::Synchronous {
            self.synchronous.set(true);
        }
        let before = self.connection.total_changes();
        self.depth.set(self.depth.get() + 1);
        let written = write(&Statements {
            connection: self.connection,
            path: self.path,
        });
        self.depth.set(self.depth.get() - 1);
        if self.depth.get() == 0 && kind.durability() == Durability::Lossy {
            let changed = self.connection.total_changes() - before;
            self.lossy.set(self.lossy.get() + changed);
        }
        written
    }

    /// what its commit has to do. it waits for the disk unless every row it changed was a lossy
    /// write's.
    pub(crate) fn durability(&self) -> Durability {
        let changed = self.connection.total_changes() - self.began;
        if self.synchronous.get() || changed > self.lossy.get() {
            Durability::Synchronous
        } else {
            Durability::Lossy
        }
    }
}

/// what a declared write prepares its statements from.
#[derive(Debug)]
pub struct Statements<'a> {
    connection: &'a Connection,
    path: &'a Path,
}

impl<'a> Statements<'a> {
    /// the statement `sql` over rows, which `operation` names in a failure, prepared once for
    /// each connection.
    pub fn prepare(
        &self,
        operation: &'static str,
        sql: &str,
    ) -> Result<CachedStatement<'a>, StateError> {
        over_rows(self.connection, self.path, operation, sql)
    }
}

/// the words a statement over rows starts with.
const OVER_ROWS: [&str; 6] = ["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "REPLACE"];

/// `sql` prepared on `connection`, refused unless it's a statement over rows. the transaction is
/// the database's to begin and end, and SQLite calls a statement that ends one read-only
/// (libsqlite3-sys 0.39.1, sqlite3/sqlite3.c, `sqlite3_stmt_readonly`), so the text decides. a
/// statement over rows can still end one, which the committer sees after each write.
fn over_rows<'a>(
    connection: &'a Connection,
    path: &Path,
    operation: &'static str,
    sql: &str,
) -> Result<CachedStatement<'a>, StateError> {
    let word = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or_default();
    if !OVER_ROWS.iter().any(|one| one.eq_ignore_ascii_case(word)) {
        return Err(failure(path, operation)(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_AUTH),
            Some(format!("'{word}' doesn't start a statement over rows")),
        )));
    }
    connection
        .prepare_cached(sql)
        .map_err(failure(path, operation))
}

impl<'a> Deref for Write<'a> {
    type Target = Read<'a>;

    fn deref(&self) -> &Read<'a> {
        &self.read
    }
}

impl<'a> Read<'a> {
    /// the database's file, which a row's error names.
    pub fn path(&self) -> &'a Path {
        self.path
    }

    /// the statement `sql`, which `operation` names in a failure, prepared once for each
    /// connection. one that could change a row is refused, since only [`Write::writing`] declares
    /// what losing the change costs.
    pub fn reading(
        &self,
        operation: &'static str,
        sql: &str,
    ) -> Result<CachedStatement<'a>, StateError> {
        let statement = over_rows(self.connection, self.path, operation, sql)?;
        if statement.readonly() {
            Ok(statement)
        } else {
            Err(self.fail(operation)(rusqlite::Error::InvalidQuery))
        }
    }

    /// what `read` takes from the row `sql` finds for each of `paths`, for those it finds one for.
    /// `sql` finds a row by a path's base name, its one parameter, so it costs an indexed read a
    /// path. `operation` names it in a failure.
    pub fn each<'p, R>(
        &self,
        operation: &'static str,
        sql: &str,
        paths: impl IntoIterator<Item = &'p StorePath>,
        read: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<R>,
    ) -> Result<HashMap<StorePath, R>, StateError> {
        let mut statement = self.reading(operation, sql)?;
        let mut found = HashMap::new();
        for path in paths {
            let row = statement
                .query_row([path.base_name()], &read)
                .optional()
                .map_err(self.fail(operation))?;
            if let Some(row) = row {
                found.insert(path.clone(), row);
            }
        }
        Ok(found)
    }

    /// the store path the row of `of` names by its base name, `name`.
    pub(crate) fn names(&self, of: &StorePath, name: &str) -> Result<StorePath, StateError> {
        StorePath::from_base_name(name).map_err(|error| StateError::Row {
            path: self.path.to_owned(),
            detail: format!("the row of '{}' names '{name}': {error}", of.base_name()),
        })
    }

    /// the error for a failed statement, naming the database and what it was doing.
    pub fn fail(&self, operation: &'static str) -> impl FnOnce(rusqlite::Error) -> StateError + 'a {
        failure(self.path, operation)
    }
}

impl Database {
    /// opens the database at `path`, creating it and its directory if they're missing, and brings
    /// its schema up to this version's. no kept session's record is trusted by its stats until
    /// [`Database::with_boot`] gives it the boot its binary made.
    pub fn open(path: &Path) -> Result<Self, StateError> {
        Self::open_with(path, None)
    }

    /// opens the database as [`Database::open`] does, calling `on_contention` whenever a
    /// transaction has to wait for another command's write.
    pub fn open_with(path: &Path, on_contention: Option<Contention>) -> Result<Self, StateError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| StateError::Io {
                path: parent.to_owned(),
                source,
            })?;
        }
        let mut connection = connect(path, on_contention.clone())?;
        schema::migrate(&mut connection, path)?;
        let mut idle = Vec::with_capacity(IDLE);
        idle.push(connection);
        for _ in 1..IDLE {
            idle.push(connect(path, on_contention.clone())?);
        }
        let inner = Inner {
            path: path.to_owned(),
            idle: Mutex::new(idle),
            returned: Condvar::new(),
            running: Arc::new(tokio::sync::Semaphore::new(IDLE)),
            committer: Committer::start(connect(path, on_contention.clone())?, path)?,
            checkpointer: Mutex::new(connect(path, on_contention)?),
            writes: AtomicU64::new(0),
            #[cfg(test)]
            waiting: std::sync::atomic::AtomicUsize::new(0),
        };
        Ok(Self {
            inner: Arc::new(inner),
            boot: crate::Boot::unknown(),
            clock: crate::WallClock::host(),
        })
    }

    /// this database in the boot `boot` names, its binary's or a test's own.
    pub fn with_boot(mut self, boot: crate::Boot) -> Self {
        self.boot = boot;
        self
    }

    /// the boot a kept session's record is taken and checked in.
    pub fn boot(&self) -> &crate::Boot {
        &self.boot
    }

    /// this database with its rows dated by `clock`, a test's own.
    pub fn with_clock(mut self, clock: crate::WallClock) -> Self {
        self.clock = clock;
        self
    }

    /// the time now, in milliseconds since the Unix epoch, as the state's rows are dated.
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// copies what it can of the WAL into the database file with a passive checkpoint, on the
    /// checkpointer's own connection. it takes SQLite's checkpoint lock and never the writer's
    /// (sqlite3.c 3.54.1, `sqlite3WalCheckpoint`, which takes WAL_WRITE_LOCK only for a mode past
    /// passive), so commits go on beside it. it stops at a reader's snapshot rather than wait for
    /// it, and the next checkpoint carries on. the worktree's owner runs it after its upkeep, and
    /// no build does before it returns.
    pub fn checkpoint(&self) -> Result<Checkpointed, StateError> {
        let path = &self.inner.path;
        let connection = self
            .inner
            .checkpointer
            .lock()
            .expect("no panic holds the checkpointer's connection");
        let from = shikumi_parallel::monotonic_ns();
        #[cfg(test)]
        self.inner.committer.probe.hold_checkpoint();
        let (wal_frames, copied) = connection
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
            })
            .map_err(failure(path, "checkpoint the WAL"))?;
        let count = |frames: i64| u64::try_from(frames).unwrap_or(0);
        Ok(Checkpointed {
            wal_frames: count(wal_frames),
            copied: count(copied),
            ran: (from, shikumi_parallel::monotonic_ns()),
        })
    }

    /// what the committer counted, for a test.
    #[cfg(test)]
    pub(crate) fn probe(&self) -> &crate::commit::Probe {
        &self.inner.committer.probe
    }

    /// how many writes callers have asked for through any handle on this database, so a test can
    /// check what a path costs in writes.
    pub fn writes(&self) -> u64 {
        self.inner.writes.load(Ordering::Relaxed)
    }

    /// runs `run` in a write transaction and commits what it did, or rolls all of it back when it
    /// fails. the committer runs it, grouped with whatever else is queued, and this blocks until
    /// that commits, so async code calls [`Database::write_blocking`] instead.
    pub fn write<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        self.write_timed(run).map(|(value, _)| value)
    }

    /// [`Database::write`], with when each part of the write ran, for a caller that traces where
    /// its write's time went.
    pub fn write_timed<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> Result<(T, crate::WriteTimes), StateError> {
        self.inner.writes.fetch_add(1, Ordering::Relaxed);
        self.inner.committer.write_blocking(run)
    }

    /// runs `run` in a read transaction, which sees one snapshot and never waits for a writer. it
    /// waits for a kept connection when every one is lent, so `run` never reads the database
    /// again itself. with every connection lent to such reads, none would come back.
    pub fn read<T>(
        &self,
        run: impl FnOnce(&Read<'_>) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        let path = &self.inner.path;
        self.inner.with_connection(|connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Deferred)
                .map_err(failure(path, "start a read"))?;
            let value = run(&Read {
                connection: &transaction,
                path,
            })?;
            transaction.commit().map_err(failure(path, "end a read"))?;
            Ok(value)
        })
    }

    /// [`Database::write`] for async code. the write waits in the committer's queue and its
    /// transaction runs on the committer's thread, so neither the wait for the lock nor the one for
    /// the disk holds one of the runtime's worker threads.
    pub async fn write_blocking<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        self.write_blocking_timed(run).await.map(|(value, _)| value)
    }

    /// [`Database::write_blocking`], with when each part of the write ran, as
    /// [`Database::write_timed`] gives them.
    pub async fn write_blocking_timed<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> Result<(T, crate::WriteTimes), StateError> {
        self.inner.writes.fetch_add(1, Ordering::Relaxed);
        self.inner.committer.write(run).await
    }

    /// [`Database::read`] on Tokio's blocking pool, waiting its turn among the [`IDLE`] that run at
    /// once without holding a thread. the job names the caller's line as the call that started
    /// it, so a trace's wait line for it says which read it was.
    #[track_caller]
    pub fn read_blocking<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Read<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> impl Future<Output = Result<T, StateError>> + Send + 'static {
        let (database, site) = (self.clone(), std::panic::Location::caller());
        async move {
            // the turn moves into the read's closure, so a caller dropped while the read runs
            // still holds it until the read ends.
            let turn = database
                .inner
                .running
                .clone()
                .acquire_owned()
                .await
                .expect("the database's semaphore is never closed");
            joined(
                shikumi_parallel::start_blocking_from(site, move || {
                    let read = database.read(run);
                    drop(turn);
                    read
                })
                .await,
            )
        }
    }
}

/// a blocking read's result. a panic inside it carries on in the caller, as it would have if the
/// read had run there.
fn joined<T>(
    result: Result<Result<T, StateError>, tokio::task::JoinError>,
) -> Result<T, StateError> {
    match result {
        Ok(value) => value,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(StateError::Cancelled),
    }
}

fn connect(path: &Path, on_contention: Option<Contention>) -> Result<Connection, StateError> {
    let mut connection = Connection::open(path).map_err(failure(path, "open"))?;
    // WAL is a property of the file and persists, so setting it again is a no-op once one
    // connection has. it's what lets a read run while another command writes.
    let mode: String = connection
        .pragma_update_and_check(None, "journal_mode", "wal", |row| row.get(0))
        .map_err(failure(path, "switch to WAL"))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(StateError::Row {
            path: path.to_owned(),
            detail: format!("its journal mode stays '{mode}' when set to WAL"),
        });
    }
    // the last connection of a database to close checkpoints the whole WAL inside its close
    // (libsqlite3-sys 0.39.1, sqlite3/sqlite3.c, `sqlite3WalClose`), which a build waits on as it
    // drops its database. the worktree owner's checkpointer is the one connection that copies the
    // WAL, so none checkpoints as it closes.
    let off = connection
        .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(failure(path, "turn off the checkpoint on close"))?;
    if !off {
        return Err(StateError::Row {
            path: path.to_owned(),
            detail: "SQLite keeps checkpointing as its last connection closes".to_owned(),
        });
    }
    // in WAL mode NORMAL can lose the last commits on power loss, and keeps the database whole.
    // a commit whose loss isn't only a miss is made durable by the committer, which syncs the
    // WAL before its writers hear it committed, as FULL would at the commit. SQLite refuses to
    // change the level inside a transaction, so it can't follow what the transaction wrote.
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(failure(path, "set synchronous"))?;
    let mut started = Instant::now();
    connection
        .busy_handler(Some(move |count: i32| {
            // SQLite counts from 0 for each lock it waits on, so 0 starts a new wait.
            if count == 0 {
                started = Instant::now();
                if let Some(observer) = &on_contention {
                    observer(Busy::Waiting);
                }
            }
            if started.elapsed() >= WAIT {
                return false;
            }
            // short sleeps first, since most writes finish in a millisecond or two, doubling
            // to no more than 32 ms so a long write isn't followed by a long idle wait.
            let from_ns = shikumi_parallel::monotonic_ns();
            std::thread::sleep(Duration::from_millis(1 << count.clamp(0, 5)));
            if let Some(observer) = &on_contention {
                observer(Busy::Slept {
                    from_ns,
                    to_ns: shikumi_parallel::monotonic_ns(),
                });
            }
            true
        }))
        .map_err(failure(path, "set its busy handler"))?;
    Ok(connection)
}

/// a failure because the busy handler gave up, said as the wait it was.
pub(crate) fn waited(error: StateError, path: &Path) -> StateError {
    match error {
        StateError::Database { source, .. }
            if source.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) =>
        {
            StateError::Busy {
                path: path.to_owned(),
                waited: WAIT,
            }
        }
        error => error,
    }
}

impl Inner {
    fn with_connection<T>(
        &self,
        run: impl FnOnce(&mut Connection) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        let mut idle = self.idle();
        let connection = loop {
            if let Some(connection) = idle.pop() {
                break connection;
            }
            #[cfg(test)]
            self.waiting.fetch_add(1, Ordering::SeqCst);
            idle = self
                .returned
                .wait(idle)
                .expect("the connection list's lock is never poisoned");
            #[cfg(test)]
            self.waiting.fetch_sub(1, Ordering::SeqCst);
        };
        drop(idle);
        let mut lent = Lent {
            inner: self,
            connection: Some(connection),
        };
        let connection = lent
            .connection
            .as_mut()
            .expect("a lent connection is held until it's given back");
        run(connection).map_err(|error| waited(error, &self.path))
    }

    fn idle(&self) -> MutexGuard<'_, Vec<Connection>> {
        self.idle
            .lock()
            .expect("the connection list's lock is never poisoned")
    }
}

/// a kept connection a read holds. it goes back as the read ends, a panicking one included, since
/// a connection lost would leave every later read past the rest waiting for it.
struct Lent<'a> {
    inner: &'a Inner,
    connection: Option<Connection>,
}

impl Drop for Lent<'_> {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            self.inner.idle().push(connection);
            self.inner.returned.notify_one();
        }
    }
}

/// the error for a failed statement. the path is copied only when one fails, since this is made
/// for every statement.
pub(crate) fn failure<'a>(
    path: &'a Path,
    operation: &'static str,
) -> impl FnOnce(rusqlite::Error) -> StateError + 'a {
    move |source| StateError::Database {
        path: path.to_owned(),
        operation,
        source,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write as _};
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    use super::*;

    const DATABASE: &str = "SHIKUMI_STATE_CONTENDER";
    const COUNTER: &str = "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-counter";
    const SAYS: &str = "contender: ";

    // a statement that would change a row is refused before it runs where it's asked for as a
    // read, inside a write's transaction too, so no write escapes declaring its kind. one that
    // begins or ends a transaction is refused there and in a declared write.
    #[test]
    fn a_statement_asked_for_as_a_read_never_changes_a_row() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let refused = |sql: &str, result: Result<(), StateError>| {
            let error = result.expect_err(sql).to_string();
            assert!(error.contains("plant a statement"), "{sql}: {error}");
        };
        let insert = "INSERT INTO worktrees (roots) VALUES ('/w')";
        for sql in [
            insert,
            "COMMIT",
            " rollback",
            "SAVEPOINT planted",
            "RELEASE planted",
        ] {
            let planted = |read: &Read<'_>| read.reading("plant a statement", sql).map(drop);
            refused(sql, database.read(planted));
            refused(
                sql,
                database.write(move |write| write.reading("plant a statement", sql).map(drop)),
            );
            if sql != insert {
                refused(
                    sql,
                    database.write(move |write| {
                        write.writing(Kind::Worktrees, |statements| {
                            statements.prepare("plant a statement", sql).map(drop)
                        })
                    }),
                );
            }
        }
        let rows: i64 = database
            .read(|read| {
                read.reading("count the worktrees", "SELECT count(*) FROM worktrees")?
                    .query_row([], |row| row.get(0))
                    .map_err(read.fail("count the worktrees"))
            })
            .unwrap();
        assert_eq!(rows, 0);
    }

    fn counter(read: &Read<'_>) -> i64 {
        read.connection
            .query_row(
                "SELECT last_used_ms FROM warm WHERE path = ?1",
                [COUNTER],
                |row| row.get(0),
            )
            .unwrap()
    }

    // a database takes its kept sessions' boot from its binary, never from this machine. one given
    // none has no boot whose stats vouch for a session, and one given a planted boot has that one.
    #[test]
    fn a_database_vouches_only_in_the_boot_its_binary_gave_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite");
        let given_none = Database::open(&path).unwrap();
        assert!(
            given_none.boot().id().is_err(),
            "a database given no boot read one: {:?}",
            given_none.boot().id()
        );
        drop(given_none);
        let planted = directory.path().join("boot_id");
        std::fs::write(&planted, "planted\n").unwrap();
        let given = Database::open(&path)
            .unwrap()
            .with_boot(crate::Boot::at(&planted));
        assert_eq!(given.boot().id().unwrap(), "planted");
    }

    // a database whose committer can't turn SQLite's own checkpoint off doesn't open. its commits
    // would checkpoint inside themselves again, the stall the committer exists to keep off them.
    #[test]
    fn a_committer_that_can_t_turn_sqlite_s_checkpoint_off_doesn_t_start() {
        let directory = tempfile::tempdir().unwrap();
        crate::commit::REFUSE_CHECKPOINTS_OFF.with(|refuse| refuse.set(true));
        let opened = Database::open(&directory.path().join("state.sqlite"));
        crate::commit::REFUSE_CHECKPOINTS_OFF.with(|refuse| refuse.set(false));
        let Err(refused) = opened else {
            panic!("the database opened with SQLite's checkpoint still on in its committer");
        };
        assert!(
            refused.to_string().contains("checkpoint"),
            "the refusal doesn't name what failed: {refused}"
        );
    }

    // a write held up by another command's says the wait once as it starts, and each sleep of it
    // with its two clock readings, which together cover most of the hold.
    #[test]
    fn a_write_held_up_by_another_s_names_each_sleep_of_its_wait() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite");
        let holder = Database::open(&path).unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&events);
        let (slept, sleeps) = std::sync::mpsc::channel::<()>();
        let slept = Mutex::new(slept);
        let observer: Contention = Arc::new(move |busy| {
            seen.lock().unwrap().push(busy);
            if matches!(busy, Busy::Slept { .. }) {
                let _ = slept.lock().unwrap().send(());
            }
        });
        let waiter = Database::open_with(&path, Some(observer)).unwrap();
        // the holder keeps the lock for the waiter's first five sleeps, 31 ms at the least,
        // however late the waiter asks for it.
        let hold = 5;
        std::thread::scope(|scope| {
            let (holding, held) = std::sync::mpsc::channel();
            scope.spawn(move || {
                holder
                    .write(move |_| {
                        holding.send(()).unwrap();
                        assert_eq!(sleeps.iter().take(hold).count(), hold);
                        Ok(())
                    })
                    .unwrap();
            });
            held.recv().unwrap();
            waiter.write(|_| Ok(())).unwrap();
        });
        let events = events.lock().unwrap();
        assert_eq!(events.first(), Some(&Busy::Waiting), "{events:?}");
        let slept: u64 = events
            .iter()
            .filter_map(|busy| match *busy {
                Busy::Slept { from_ns, to_ns } => Some(to_ns - from_ns),
                Busy::Waiting => None,
            })
            .sum();
        assert!(
            slept >= 20_000_000,
            "the sleeps came to {slept} ns of a hold {hold} sleeps long: {events:?}"
        );
    }

    // a write behind another command's write lock and behind a write of its own process's queued
    // before it says where its time went. its parts are the queue while the committer ran the
    // earlier write's group, the next transaction's wait for the lock, its own rows and the
    // commit, in order, with nothing overlapping.
    #[test]
    fn a_timed_write_splits_its_wait_into_queue_lock_rows_and_commit() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite");
        let holder = Database::open(&path).unwrap();
        // the holder keeps the lock until the writer's busy handler says it's waiting for it, so
        // the writer waits whatever either thread's start costs.
        let (waiting, waited) = std::sync::mpsc::channel::<()>();
        let waiting = Mutex::new(waiting);
        let contention: Contention = Arc::new(move |busy| {
            if matches!(busy, Busy::Waiting) {
                let _ = waiting.lock().unwrap().send(());
            }
        });
        let writer = Database::open_with(&path, Some(contention)).unwrap();
        let times = std::thread::scope(|scope| {
            let (holding, held) = std::sync::mpsc::channel();
            scope.spawn(move || {
                holder
                    .write(move |_| {
                        holding.send(()).unwrap();
                        waited.recv().unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            held.recv().unwrap();
            let (_, times) = writer
                .write_timed(|_| {
                    std::thread::sleep(Duration::from_millis(10));
                    Ok(())
                })
                .unwrap();
            times
        });
        let length = |(from, to): (u64, u64)| to.saturating_sub(from);
        assert!(
            length(times.lock) > 0,
            "the wait for the other command's lock wasn't its lock part: {times:?}"
        );
        assert!(
            length(times.rows) >= 10_000_000,
            "the write's own run wasn't its rows: {times:?}"
        );
        let order = [
            times.queue,
            times.lock,
            times.before,
            times.rows,
            times.after,
            times.commit,
            times.sync,
        ];
        assert!(
            order.windows(2).all(|pair| pair[0].1 <= pair[1].0),
            "the parts overlap or run out of order: {times:?}"
        );
    }

    /// one command's read-modify-write of a counter, run in its own process by the test below.
    /// it reads the counter, says so, waits for a line on stdin, then writes the value plus one.
    /// it says when it has to wait for the lock, and when it's done.
    #[test]
    #[ignore = "a child process of two_processes_never_lose_a_write"]
    fn contender() {
        // run on its own, as `--run-ignored` would, it has nothing to do, and passing then
        // would vouch for nothing.
        let path = std::env::var_os(DATABASE)
            .expect("two_processes_never_lose_a_write runs this; it's no test alone");
        let say = |line: String| {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{SAYS}{line}").unwrap();
            out.flush().unwrap();
        };
        let waiting: Contention = Arc::new(move |busy| {
            if busy == Busy::Waiting {
                say("waiting".to_owned());
            }
        });
        let database = Database::open_with(Path::new(&path), Some(waiting)).unwrap();
        database
            .write(move |write| {
                let value = counter(write);
                say(format!("read {value}"));
                std::io::stdin()
                    .lock()
                    .read_line(&mut String::new())
                    .unwrap();
                write
                    .connection
                    .execute(
                        "UPDATE warm SET last_used_ms = ?1 WHERE path = ?2",
                        rusqlite::params![value + 1, COUNTER],
                    )
                    .unwrap();
                Ok(())
            })
            .unwrap();
        say("done".to_owned());
    }

    /// a contender process, killed if the test ends while it's still running.
    struct Contender {
        child: Child,
        stdin: ChildStdin,
        stdout: BufReader<ChildStdout>,
    }

    impl Contender {
        fn start(database: &Path) -> Self {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "database::tests::contender",
                    "--ignored",
                    "--nocapture",
                ])
                .env(DATABASE, database)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap());
            Self {
                child,
                stdin,
                stdout,
            }
        }

        /// the contender's next line, skipping what the test harness prints around it.
        fn says(&mut self) -> String {
            loop {
                let mut line = String::new();
                assert_ne!(
                    self.stdout.read_line(&mut line).unwrap(),
                    0,
                    "a contender exited before saying what it did"
                );
                if let Some(said) = line.trim_end().strip_prefix(SAYS) {
                    return said.to_owned();
                }
            }
        }

        fn go(&mut self) {
            writeln!(self.stdin).unwrap();
        }

        fn finish(mut self) {
            assert_eq!(self.says(), "done");
            assert!(self.child.wait().unwrap().success());
        }
    }

    impl Drop for Contender {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    // the interleaving that loses an update without the write lock. the first process has read
    // the counter and not yet written it when the second starts. holding the lock from the
    // start makes the second wait, which it says, and then read the first's value. a deferred
    // transaction would let the second read the same value, and one increment would be lost or
    // fail on a stale snapshot. this fails either way.
    #[test]
    fn two_processes_never_lose_a_write() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite");
        let database = Database::open(&path).unwrap();
        database
            .write(|write| {
                write
                    .connection
                    .execute(
                        "INSERT INTO warm (path, last_used_ms) VALUES (?1, 0)",
                        [COUNTER],
                    )
                    .map_err(write.fail("insert the counter"))?;
                Ok(())
            })
            .unwrap();

        let mut first = Contender::start(&path);
        assert_eq!(first.says(), "read 0");
        let mut second = Contender::start(&path);
        let blocked = second.says();
        first.go();
        first.finish();
        if blocked == "waiting" {
            assert_eq!(second.says(), "read 1");
        }
        second.go();
        second.finish();

        assert_eq!(
            blocked, "waiting",
            "the second writer read while the first held its read, so its write could be lost"
        );
        database
            .read(|read| {
                assert_eq!(counter(read), 2, "an increment was lost");
                let check: String = read
                    .connection
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                    .unwrap();
                assert_eq!(check, "ok");
                Ok(())
            })
            .unwrap();
    }

    // a build readies units by the thousand and each looks itself up as it starts. a connection
    // for every lookup would run the process out of descriptors. reads run no more at once than
    // the connections kept for them, and writes one at a time on the committer's.
    #[test]
    fn async_transactions_run_no_more_at_once_than_the_connections_kept() {
        use std::sync::atomic::AtomicUsize;
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        // running and most, for reads and then for writes.
        let counts: Arc<[AtomicUsize; 4]> = Arc::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut tasks = tokio::task::JoinSet::new();
            for i in 0..64 {
                let (database, counts) = (database.clone(), counts.clone());
                let kind = if i % 2 == 0 { 0 } else { 2 };
                tasks.spawn(async move {
                    let transaction = move |_: &Read<'_>| {
                        let now = counts[kind].fetch_add(1, Ordering::SeqCst) + 1;
                        counts[kind + 1].fetch_max(now, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(20));
                        counts[kind].fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    };
                    if kind == 0 {
                        database.read_blocking(transaction).await
                    } else {
                        database
                            .write_blocking(move |write| transaction(write))
                            .await
                    }
                });
            }
            while let Some(joined) = tasks.join_next().await {
                joined.unwrap().unwrap();
            }
        });
        let reads = counts[1].load(Ordering::SeqCst);
        let writes = counts[3].load(Ordering::SeqCst);
        assert!(
            reads <= IDLE,
            "{reads} reads ran at once, past the {IDLE} connections kept for them"
        );
        assert_eq!(
            writes, 1,
            "{writes} writes ran at once beside the committer"
        );
    }

    // a read on the blocking pool is a job of the caller's. the job, and the wait line a trace
    // makes of it, name the line that asked for the read, not the database's own.
    #[test]
    fn a_blocking_read_s_job_names_its_caller() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (site, asked_at) = runtime.block_on(async {
            let reading = database.read_blocking(|_| Ok(shikumi_parallel::site()));
            // the read's call, two lines up, past this comment.
            let asked_at = line!() - 2;
            (reading.await.unwrap(), asked_at)
        });
        let site = site.expect("a blocking job names the call that started it");
        assert_eq!((site.file(), site.line()), (file!(), asked_at));
    }

    // every connection reads use is opened with the database, and as many reads as it keeps run
    // at once, none waiting for another. each read here waits inside its transaction until all of
    // them are in theirs, so they hold every connection at once, and a read short of one would
    // never end.
    #[test]
    fn reads_as_many_as_the_connections_kept_run_at_once() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let together = Arc::new(std::sync::Barrier::new(IDLE));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut reads = tokio::task::JoinSet::new();
            for _ in 0..IDLE {
                let (database, together) = (database.clone(), together.clone());
                reads.spawn(async move {
                    database
                        .read_blocking(move |_| {
                            together.wait();
                            Ok(())
                        })
                        .await
                });
            }
            while let Some(joined) = reads.join_next().await {
                joined.unwrap().unwrap();
            }
        });
    }

    // a build's units decide on the data-parallel pool, each reading the database there, so as
    // many reads as the pool has threads can start together, past the connections kept. each read
    // here holds its connection until every read is either inside its transaction or waiting for
    // a connection, so the reads past the kept ones are all started before any connection comes
    // back. none of them opens one, and all of them end.
    #[test]
    fn sync_reads_past_the_connections_kept_wait_for_one() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let reads = 2 * IDLE;
        let (inside, most) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let all_started = AtomicBool::new(false);
        std::thread::scope(|scope| {
            for _ in 0..reads {
                scope.spawn(|| {
                    database
                        .read(|_| {
                            let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                            most.fetch_max(now, Ordering::SeqCst);
                            while !all_started.load(Ordering::SeqCst) {
                                let waiting = database.inner.waiting.load(Ordering::SeqCst);
                                if inside.load(Ordering::SeqCst) + waiting == reads {
                                    all_started.store(true, Ordering::SeqCst);
                                }
                                std::thread::yield_now();
                            }
                            inside.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        })
                        .unwrap();
                });
            }
        });
        let most = most.load(Ordering::SeqCst);
        assert!(
            most <= IDLE,
            "{most} reads held a connection at once, past the {IDLE} kept"
        );
    }

    // writers that queue while another write runs share the next commit, so a build's thousand
    // writes pay a few fsyncs, not a thousand taken in turn through the lock. the first write here
    // runs until four more are waiting, so the four must commit together. one of them fails after
    // writing, and only its own row is gone.
    #[test]
    fn queued_writes_share_a_commit_and_a_failing_one_takes_only_its_own() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let path = |name: &str| {
            shikumi_derivation::StorePath::from_base_name(&format!(
                "0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}"
            ))
            .unwrap()
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (entered, running) = std::sync::mpsc::channel();
        let (release, go) = std::sync::mpsc::channel::<()>();
        let results = runtime.block_on(async {
            let first = {
                let (database, first) = (database.clone(), path("first"));
                tokio::spawn(async move {
                    database
                        .write_blocking(move |write| {
                            entered.send(()).unwrap();
                            go.recv().unwrap();
                            write.touch_warm(&[first], 1)
                        })
                        .await
                })
            };
            shikumi_parallel::blocking(move || running.recv().unwrap()).await;
            let mut queued = Vec::new();
            for name in ["b", "c", "d", "e"] {
                let (database, row) = (database.clone(), path(name));
                let fails = name == "c";
                queued.push(tokio::spawn(async move {
                    database
                        .write_blocking(move |write| {
                            write.touch_warm(&[row], 1)?;
                            if fails {
                                return Err(StateError::Cancelled);
                            }
                            Ok(())
                        })
                        .await
                }));
            }
            while database
                .inner
                .committer
                .probe
                .waiting
                .load(Ordering::SeqCst)
                < 4
            {
                tokio::task::yield_now().await;
            }
            release.send(()).unwrap();
            first.await.unwrap().unwrap();
            let mut results = Vec::new();
            for task in queued {
                results.push(task.await.unwrap());
            }
            results
        });
        assert!(results[0].is_ok() && results[2].is_ok() && results[3].is_ok());
        assert!(matches!(results[1], Err(StateError::Cancelled)));
        let commits = database
            .inner
            .committer
            .probe
            .commits
            .load(Ordering::SeqCst);
        assert_eq!(
            commits, 2,
            "the first write and four queued behind it took {commits} commits"
        );
        let warm: Vec<String> = database
            .read(|read| read.warm())
            .unwrap()
            .iter()
            .map(|(path, _)| path.store_name().as_str().to_owned())
            .collect();
        assert_eq!(warm, ["b", "d", "e", "first"]);
    }

    /// a write as a caller queues it.
    type Planted = Box<dyn FnOnce(&Write<'_>) -> Result<(), StateError> + Send>;

    // an `OR ROLLBACK` whose constraint fails ends the group's transaction from inside a declared
    // write, with what the writes before it did. the committer notices, whether or not that write
    // says it failed. every other write of the group hears why none of it committed, the ones not
    // yet run included, and nothing the write goes on to do commits by itself.
    #[test]
    fn a_write_that_ends_its_group_s_transaction_commits_nothing_and_its_group_hears() {
        const ENDS: &str = "INSERT OR ROLLBACK INTO worktrees (roots) VALUES ('/w')";
        for says_so in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
            let insert = |write: &Write<'_>, sql: &str| {
                write.writing(Kind::Worktrees, |statements| {
                    statements
                        .prepare("plant a row", sql)?
                        .execute([])
                        .map(drop)
                        .map_err(write.fail("plant a row"))
                })
            };
            let plain = move |write: &Write<'_>, roots: &str| {
                insert(
                    write,
                    &format!("INSERT INTO worktrees (roots) VALUES ('{roots}')"),
                )
            };
            database.write(move |write| plain(write, "/w")).unwrap();

            let waiting = &database.inner.committer.probe.waiting;
            let (entered, running) = std::sync::mpsc::channel();
            let (release, go) = std::sync::mpsc::channel::<()>();
            let (ending, went_on) = std::sync::mpsc::channel();
            let queued: [Planted; 3] = [
                Box::new(move |write| plain(write, "/before")),
                Box::new(move |write| {
                    let ended = insert(write, ENDS);
                    ending.send(plain(write, "/went-on")).unwrap();
                    if says_so { ended } else { Ok(()) }
                }),
                Box::new(move |write| plain(write, "/after")),
            ];
            // on one thread each write is sent in the poll that counts it, so the three are queued
            // in this order, behind the first and in one group.
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let heard: Vec<Result<(), StateError>> = runtime.block_on(async {
                let queue = |write: Planted| {
                    let database = database.clone();
                    tokio::spawn(async move { database.write_blocking(write).await })
                };
                let first = queue(Box::new(move |_| {
                    entered.send(()).unwrap();
                    go.recv().unwrap();
                    Ok(())
                }));
                shikumi_parallel::blocking(move || running.recv().unwrap()).await;
                let writers = queued.map(queue);
                while waiting.load(Ordering::SeqCst) < 3 {
                    tokio::task::yield_now().await;
                }
                release.send(()).unwrap();
                first.await.unwrap().unwrap();
                let mut heard = Vec::new();
                for writer in writers {
                    heard.push(writer.await.unwrap());
                }
                heard
            });

            let said: Vec<String> = heard
                .into_iter()
                .map(|one| one.map_or_else(|error| error.to_string(), |()| "committed".to_owned()))
                .collect();
            let rows: Vec<String> = database
                .read(|read| {
                    read.reading("list", "SELECT roots FROM worktrees ORDER BY roots")?
                        .query_map([], |row| row.get(0))
                        .and_then(Iterator::collect)
                        .map_err(read.fail("list"))
                })
                .unwrap();
            assert_eq!(rows, ["/w"], "the writers heard {said:#?}");
            assert!(went_on.recv().unwrap().is_err(), "a row was let through");
            let ended = "a write grouped with it, or this one, ended the transaction";
            for (n, said) in said.iter().enumerate() {
                let own = n == 1 && says_so;
                assert!(
                    said.contains(if own {
                        "UNIQUE constraint failed"
                    } else {
                        ended
                    }),
                    "writer {n} heard: {said}"
                );
            }
            // the committer goes on with the next group.
            database.write(move |write| plain(write, "/next")).unwrap();
        }
    }

    // the last handle can go on a runtime's worker, after Ctrl-C with writes still queued, and
    // the committer drains them before it ends, each commit waiting for the disk. the drop
    // mustn't hold that worker for the drain, and the drain still has to finish before the
    // runtime does. here the write in the queue is held until the drop has returned, so a drop
    // that waited for the drain would never return, and this thread waits for it no longer than
    // a guard far past any load.
    #[test]
    fn dropping_the_last_handle_on_a_runtime_neither_waits_for_the_drain_nor_loses_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.sqlite");
        let database = Database::open(&path).unwrap();
        let row = shikumi_derivation::StorePath::from_base_name(COUNTER).unwrap();
        let (entered, running) = std::sync::mpsc::channel();
        let (release, go) = std::sync::mpsc::channel::<()>();
        let (dropped, dropping) = std::sync::mpsc::channel::<()>();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let worker = std::thread::spawn(move || {
            runtime.block_on(async move {
                let queued = tokio::spawn({
                    let database = database.clone();
                    async move {
                        database
                            .write_blocking(move |write| {
                                entered.send(()).unwrap();
                                go.recv().unwrap();
                                write.touch_warm(&[row], 1)
                            })
                            .await
                    }
                });
                shikumi_parallel::blocking(move || running.recv().unwrap()).await;
                // the caller gives up on its answer, which leaves the write queued and the handle
                // below the last one.
                queued.abort();
                let _ = queued.await;
                drop(database);
                dropped.send(()).unwrap();
            });
            runtime
        });
        let returned = dropping.recv_timeout(Duration::from_secs(30));
        // the held write goes on only now, so a drop that waited for it can end and be named.
        let _ = release.send(());
        drop(worker.join().unwrap());
        assert!(
            returned.is_ok(),
            "dropping the last handle held the runtime's thread until the queue drained"
        );
        // the drain runs on after the drop, on the committer's own thread.
        let reopened = Database::open(&path).unwrap();
        let drained = (0..500).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            reopened.read(|read| read.warm()).unwrap().len() == 1
        });
        assert!(
            drained,
            "the queued write was lost when its database was dropped"
        );
    }

    // what every write promises its callers, such as a refused provenance batch. a failure
    // anywhere in it commits nothing it did before failing.
    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let path = shikumi_derivation::StorePath::from_base_name(COUNTER).unwrap();
        let failed = database.write(move |write| {
            write.touch_warm(std::slice::from_ref(&path), 5)?;
            Err::<(), _>(StateError::Cancelled)
        });
        assert!(matches!(failed, Err(StateError::Cancelled)));
        assert!(database.read(|read| read.warm()).unwrap().is_empty());
    }
}
