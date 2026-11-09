//! the database file and the transactions every access goes through.
//!
//! many commands on one machine write the database at once: two builds in two worktrees, a build
//! beside a format. SQLite in WAL mode lets readers run beside one writer, and every write here
//! starts with `BEGIN IMMEDIATE`, which takes the write lock before the transaction reads
//! anything. a deferred transaction would read first and ask for the lock at its first write, so
//! two of them could each read the same value and one would either lose the other's update or
//! fail when its snapshot turned out stale. a write that finds the lock taken waits in the busy
//! handler below, so contention costs time, never a write.

use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rusqlite::{Connection, ErrorCode, TransactionBehavior};

use crate::StateError;
use crate::schema;

/// how long a transaction waits for another command's write before it gives up. every write is
/// a short batch, so a wait this long means a command is stuck, not busy.
const WAIT: Duration = Duration::from_secs(60);
/// connections kept open between transactions. more than this run at once only when that many
/// blocking threads use the database together, and those extra ones are closed when they finish.
const IDLE: usize = 8;

/// called when a transaction finds another command holding the write lock and starts to wait,
/// once per wait, so a command can say why it's paused.
pub type Contention = Arc<dyn Fn() + Send + Sync>;

/// the per-user state database. cloning it shares the same connections.
#[derive(Clone)]
pub struct Database {
    inner: Arc<Inner>,
}

struct Inner {
    path: PathBuf,
    idle: Mutex<Vec<Connection>>,
    on_contention: Option<Contention>,
    wait: Duration,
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
/// together or not at all. it reads what it's about to change through [`Read`].
#[derive(Debug)]
pub struct Write<'a> {
    read: Read<'a>,
}

impl<'a> Deref for Write<'a> {
    type Target = Read<'a>;

    fn deref(&self) -> &Read<'a> {
        &self.read
    }
}

impl<'a> Read<'a> {
    /// the error for a failed statement, naming the database and what it was doing.
    pub(crate) fn fail(
        &self,
        operation: &'static str,
    ) -> impl FnOnce(rusqlite::Error) -> StateError + 'a {
        failure(self.path, operation)
    }
}

impl Database {
    /// opens the database at `path`, creating it and its directory if they're missing, and brings
    /// its schema up to this version's.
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
        let inner = Inner {
            path: path.to_owned(),
            idle: Mutex::default(),
            on_contention,
            wait: WAIT,
        };
        let mut connection = inner.connect()?;
        schema::migrate(&mut connection, &inner.path)?;
        inner.put_back(connection);
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub fn path(&self) -> &Path {
        &self.inner.path
    }

    /// runs `run` in a write transaction and commits what it did, or rolls all of it back when it
    /// fails. this blocks, so async code calls [`Database::write_blocking`] instead.
    pub fn write<T>(
        &self,
        run: impl FnOnce(&Write<'_>) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        let path = &self.inner.path;
        self.inner.with_connection(|connection| {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(failure(path, "start a write"))?;
            let value = run(&Write {
                read: Read {
                    connection: &transaction,
                    path,
                },
            })?;
            transaction
                .commit()
                .map_err(failure(path, "commit a write"))?;
            Ok(value)
        })
    }

    /// runs `run` in a read transaction, which sees one snapshot and never waits for a writer.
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

    /// [`Database::write`] on Tokio's blocking pool, so a transaction waiting for the lock or for
    /// the disk never holds one of the runtime's worker threads.
    pub async fn write_blocking<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Write<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        let database = self.clone();
        joined(tokio::task::spawn_blocking(move || database.write(run)).await)
    }

    /// [`Database::read`] on Tokio's blocking pool.
    pub async fn read_blocking<T: Send + 'static>(
        &self,
        run: impl FnOnce(&Read<'_>) -> Result<T, StateError> + Send + 'static,
    ) -> Result<T, StateError> {
        let database = self.clone();
        joined(tokio::task::spawn_blocking(move || database.read(run)).await)
    }
}

/// a blocking transaction's result. a panic inside it carries on in the caller, as it would have
/// if the transaction had run there.
fn joined<T>(
    result: Result<Result<T, StateError>, tokio::task::JoinError>,
) -> Result<T, StateError> {
    match result {
        Ok(value) => value,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Err(StateError::Cancelled),
    }
}

impl Inner {
    fn connect(&self) -> Result<Connection, StateError> {
        let path = &self.path;
        let mut connection = Connection::open(path).map_err(failure(path, "open"))?;
        // WAL is a property of the file and persists, so setting it again is a no-op once one
        // connection has. it's what lets a read run while another command writes.
        let mode: String = connection
            .pragma_update_and_check(None, "journal_mode", "wal", |row| row.get(0))
            .map_err(failure(path, "switch to WAL"))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(StateError::Row {
                path: path.clone(),
                detail: format!("its journal mode stays '{mode}' when set to WAL"),
            });
        }
        // in WAL mode NORMAL can lose the last commits on power loss. a provenance record lost
        // that way would leave an asserted output unrecorded, so every commit reaches the disk.
        connection
            .pragma_update(None, "synchronous", "FULL")
            .map_err(failure(path, "set synchronous"))?;
        let observer = self.on_contention.clone();
        let wait = self.wait;
        let mut started = Instant::now();
        connection
            .busy_handler(Some(move |count: i32| {
                // SQLite counts from 0 for each lock it waits on, so 0 starts a new wait.
                if count == 0 {
                    started = Instant::now();
                    if let Some(observer) = &observer {
                        observer();
                    }
                }
                if started.elapsed() >= wait {
                    return false;
                }
                // short sleeps first, since most writes finish in a millisecond or two, doubling
                // to no more than 32 ms so a long write isn't followed by a long idle wait.
                std::thread::sleep(Duration::from_millis(1 << count.clamp(0, 5)));
                true
            }))
            .map_err(failure(path, "set its busy handler"))?;
        Ok(connection)
    }

    fn with_connection<T>(
        &self,
        run: impl FnOnce(&mut Connection) -> Result<T, StateError>,
    ) -> Result<T, StateError> {
        let idle = self
            .idle
            .lock()
            .expect("the connection list's lock is never poisoned")
            .pop();
        let mut connection = match idle {
            Some(connection) => connection,
            None => self.connect()?,
        };
        let result = run(&mut connection);
        self.put_back(connection);
        result.map_err(|error| self.waited(error))
    }

    fn put_back(&self, connection: Connection) {
        let mut idle = self
            .idle
            .lock()
            .expect("the connection list's lock is never poisoned");
        if idle.len() < IDLE {
            idle.push(connection);
        }
    }

    /// a failure because the busy handler gave up, said as the wait it was.
    fn waited(&self, error: StateError) -> StateError {
        match error {
            StateError::Database { source, .. }
                if source.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) =>
            {
                StateError::Busy {
                    path: self.path.clone(),
                    waited: self.wait,
                }
            }
            error => error,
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

    fn counter(read: &Read<'_>) -> i64 {
        read.connection
            .query_row(
                "SELECT last_used_ms FROM warm WHERE path = ?1",
                [COUNTER],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// one command's read-modify-write of a counter, run in its own process by the test below:
    /// it reads the counter, says so, waits for a line on stdin, then writes the value plus one.
    /// it says when it has to wait for the lock, and when it's done.
    #[test]
    #[ignore = "a child process of two_processes_never_lose_a_write"]
    fn contender() {
        let Some(path) = std::env::var_os(DATABASE) else {
            return;
        };
        let say = |line: String| {
            let mut out = std::io::stdout().lock();
            writeln!(out, "{SAYS}{line}").unwrap();
            out.flush().unwrap();
        };
        let waiting: Contention = Arc::new(move || say("waiting".to_owned()));
        let database = Database::open_with(Path::new(&path), Some(waiting)).unwrap();
        database
            .write(|write| {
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

    // the interleaving that loses an update without the write lock: the first process has read
    // the counter and not yet written it when the second starts. holding the lock from the
    // start makes the second wait, which it says, and then read the first's value. a deferred
    // transaction would let the second read the same value, and one increment would be lost or
    // fail on a stale snapshot; this fails either way.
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

    // what every write promises its callers, such as a refused provenance batch: a failure
    // anywhere in it commits nothing it did before failing.
    #[test]
    fn a_failed_write_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let path = shikumi_derivation::StorePath::from_base_name(COUNTER).unwrap();
        let failed = database.write(|write| {
            write.touch_warm(std::slice::from_ref(&path), 5)?;
            Err::<(), _>(StateError::Cancelled)
        });
        assert!(matches!(failed, Err(StateError::Cancelled)));
        assert!(database.read(|read| read.warm()).unwrap().is_empty());
    }
}
