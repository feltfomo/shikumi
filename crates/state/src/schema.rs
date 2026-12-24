//! the schema of this generation's database and the additive changes to it. the version is SQLite's
//! `user_version` and the compatibility number its `application_id`. both live in the file's header
//! and change inside a transaction like any other write.
//!
//! a change, once released, never changes, since a database somewhere was made by it. a new one is
//! appended to [`CHANGES`], and a binary that doesn't know it still opens the database. so a change
//! only adds: a table, an index, or a column with a default.

use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};

use crate::StateError;
use crate::database::failure;
use crate::generation::COMPATIBILITY;

/// each entry takes the schema from the version before it to its own, which is its index plus one.
const CHANGES: &[&str] = &[
    // the generation's base.
    //
    // - `outputs` has a row per output Shikumi produced or reused: whether it's built (0) or
    //   asserted (1), the NAR hash it had then, whether it may be redistributed, the family it was
    //   made in, which confirmation has to match, and its home, the store (0) or Shikumi's cache
    //   (1).
    // - `store_refs` has what each output whose home is the store refers to.
    // - `warm` has each output's last use.
    // - `actions` has each binding: the output a unit's derivation gave, and its `Origin`.
    // - `gave` names a derivation behind each output, one whose binding is worth the most, and an
    //   older one's too, which `actions` forgets once a rebuild replaces it. the push reads it, and
    //   so does what an input is worth to what's built from it.
    // - `source_reads` has, per key, what each run of it read, with what it gave and when it was
    //   recorded or last reused, which bounds how long a set is kept.
    // - `cached` is where the cache holds each path it's home to, with the stats its copy was
    //   recorded with and its copy in the front tier until it's landed. the owner's landing finds
    //   those by `cached_in_front`.
    // - `store_paths` names every path Shikumi put in the store, with who added it, before the add.
    // - `worktrees` names each worktree whose kept generations eviction leaves alone, by the
    //   directory its roots are in. a later generation may read this and `store_paths` to retire
    //   this one, so neither's columns ever change their meaning.
    // - `reproducibility` says of a derivation that the build-twice check found it reproducible
    //   (0), that a rebuild met another output in the action index (1), or that the check found
    //   other bytes (2).
    // - `sessions` has each worktree's slot of a warm session, by its sessions directory and its
    //   key, with the worktree's roots, when it was kept and last used, and the record its keep
    //   took.
    // - `partners` names which metadata output each codegen output's compile released, so a pair is
    //   reused only whole, from one compile.
    "CREATE TABLE outputs (
        path TEXT PRIMARY KEY NOT NULL,
        provenance INTEGER NOT NULL CHECK (provenance IN (0, 1)),
        nar_hash BLOB NOT NULL CHECK (length(nar_hash) = 32),
        redistributable INTEGER NOT NULL DEFAULT 1 CHECK (redistributable IN (0, 1)),
        family TEXT CHECK (family IS NULL OR length(family) > 0),
        home INTEGER NOT NULL DEFAULT 0 CHECK (home IN (0, 1))
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE store_refs (
        path TEXT PRIMARY KEY NOT NULL,
        refs TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE warm (
        path TEXT PRIMARY KEY NOT NULL,
        last_used_ms INTEGER NOT NULL
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX warm_by_last_use ON warm (last_used_ms);
    CREATE TABLE actions (
        derivation TEXT PRIMARY KEY NOT NULL,
        output TEXT NOT NULL,
        origin INTEGER NOT NULL CHECK (origin IN (0, 1, 2, 3))
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE gave (
        output TEXT PRIMARY KEY NOT NULL,
        derivation TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE source_reads (
        key BLOB NOT NULL CHECK (length(key) = 32),
        digest BLOB NOT NULL CHECK (length(digest) = 32),
        reads TEXT NOT NULL,
        output TEXT NOT NULL,
        recorded_ms INTEGER NOT NULL,
        PRIMARY KEY (key, digest)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX source_reads_by_age ON source_reads (recorded_ms);
    CREATE TABLE cached (
        path TEXT PRIMARY KEY NOT NULL,
        nar_hash BLOB NOT NULL CHECK (length(nar_hash) = 32),
        bytes INTEGER NOT NULL CHECK (bytes >= 0),
        refs TEXT NOT NULL,
        stats TEXT NOT NULL,
        front TEXT CHECK (front IS NULL OR length(front) > 0)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX cached_in_front ON cached (front) WHERE front IS NOT NULL;
    CREATE TABLE store_paths (
        path TEXT PRIMARY KEY NOT NULL,
        adder INTEGER NOT NULL CHECK (adder IN (0, 1))
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE worktrees (
        roots TEXT PRIMARY KEY NOT NULL
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE reproducibility (
        derivation TEXT PRIMARY KEY NOT NULL,
        state INTEGER NOT NULL CHECK (state IN (0, 1, 2))
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE sessions (
        sessions TEXT NOT NULL,
        key BLOB NOT NULL CHECK (length(key) = 32),
        worktree TEXT NOT NULL,
        kept_ms INTEGER NOT NULL,
        used_ms INTEGER NOT NULL,
        record BLOB NOT NULL,
        PRIMARY KEY (sessions, key)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX sessions_by_key ON sessions (key, kept_ms);
    CREATE TABLE partners (
        codegen TEXT PRIMARY KEY NOT NULL,
        metadata TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;",
];

/// the schema version this build of Shikumi writes.
pub(crate) const VERSION: i64 = CHANGES.len() as i64;

/// brings the database up to [`VERSION`], or leaves one a later binary of the generation changed as
/// it is. the header is read first without a lock, so opening a current database costs no write. an
/// older one is changed under the write lock and its header read again there, so two commands
/// opening it at once change it once.
pub(crate) fn migrate(connection: &mut Connection, path: &Path) -> Result<(), StateError> {
    if known(connection, path)? >= VERSION {
        return Ok(());
    }
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failure(path, "start a schema change"))?;
    let found = known(&transaction, path)?;
    if found >= VERSION {
        return Ok(());
    }
    let from = usize::try_from(found).map_err(|_| StateError::Row {
        path: path.to_owned(),
        detail: format!("its schema version is {found}"),
    })?;
    for change in &CHANGES[from..] {
        transaction
            .execute_batch(change)
            .map_err(failure(path, "change its schema"))?;
    }
    for (pragma, value) in [
        ("application_id", i64::from(COMPATIBILITY)),
        ("user_version", VERSION),
    ] {
        transaction
            .pragma_update(None, pragma, value)
            .map_err(failure(path, "record its schema version"))?;
    }
    transaction
        .commit()
        .map_err(failure(path, "commit a schema change"))
}

/// the schema version of the database, none of it made being 0, once its compatibility number is
/// this binary's. a database nothing has made yet has neither.
fn known(connection: &Connection, path: &Path) -> Result<i64, StateError> {
    let version = header(connection, path, "user_version")?;
    let compatibility = header(connection, path, "application_id")?;
    if compatibility == i64::from(COMPATIBILITY) || (version == 0 && compatibility == 0) {
        return Ok(version);
    }
    Err(StateError::Incompatible {
        path: path.to_owned(),
        found: compatibility,
        known: i64::from(COMPATIBILITY),
    })
}

fn header(connection: &Connection, path: &Path, field: &str) -> Result<i64, StateError> {
    connection
        .pragma_query_value(None, field, |row| row.get(0))
        .map_err(failure(path, "read its schema version"))
}

#[cfg(test)]
mod tests {
    use shikumi_derivation::StorePath;

    use super::*;
    use crate::Database;

    /// what a later binary of the generation adds to a database: a table, an index and a column,
    /// with a version past any this binary knows. it's tracked, and stands for changes not made
    /// yet, so it only ever grows by another kind of additive change.
    const LATER: &str = include_str!("../tests/fixtures/later.sql");

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    // a later binary's additive change locks no older one out: this one opens the database, writes
    // beside the change and leaves the later version as it was.
    #[test]
    fn a_database_a_later_binary_added_to_is_opened_and_written() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        drop(Database::open(&file).unwrap());
        let later = Connection::open(&file).unwrap();
        later.execute_batch(LATER).unwrap();
        let version = header(&later, &file, "user_version").unwrap();
        assert!(version > VERSION, "the fixture isn't from a later binary");
        let database = Database::open(&file).unwrap();
        let (drv, output) = (path("unit.drv"), path("unit"));
        database
            .write({
                let (drv, output) = (drv.clone(), output.clone());
                move |write| {
                    write.touch_warm(std::slice::from_ref(&output), 10)?;
                    write.record_actions(&[crate::Binding {
                        derivation: drv,
                        output,
                        origin: crate::Origin::Asserted,
                    }])
                }
            })
            .unwrap();
        let (warm, actions) = database
            .read(|read| Ok((read.warm()?, read.actions(std::slice::from_ref(&drv))?)))
            .unwrap();
        assert_eq!(warm, [(output.clone(), 10)]);
        assert_eq!(actions[&drv], output);
        assert_eq!(header(&later, &file, "user_version").unwrap(), version);
    }

    // a database with another compatibility number is one this binary could misread, whatever its
    // version, and one from before generations has none.
    #[test]
    fn a_database_of_another_generation_is_refused_by_its_number() {
        for (compatibility, version) in [(COMPATIBILITY + 1, VERSION), (0, 11)] {
            let directory = tempfile::tempdir().unwrap();
            let file = directory.path().join("state.sqlite");
            drop(Database::open(&file).unwrap());
            let other = Connection::open(&file).unwrap();
            other
                .pragma_update(None, "application_id", compatibility)
                .unwrap();
            other.pragma_update(None, "user_version", version).unwrap();
            let error = Database::open(&file).unwrap_err().to_string();
            assert!(
                error.contains(&format!("compatibility number {compatibility}")),
                "{error}"
            );
        }
    }
}
