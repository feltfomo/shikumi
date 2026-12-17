//! the database's schema and the migrations between its versions. the version is SQLite's
//! `user_version`, which lives in the file's header and changes inside a transaction like any
//! other write.
//!
//! a migration, once released, never changes, since a database somewhere was made by it. a newer
//! schema is a new migration appended to [`MIGRATIONS`], and the fixture under `tests/` holds a
//! database at an older version so the path from it is tested.

use std::path::Path;

use rusqlite::{Connection, TransactionBehavior};

use crate::StateError;
use crate::database::failure;

/// each entry takes the schema from the version before it to its own, which is its index plus one.
const MIGRATIONS: &[&str] = &[
    // provenance, one row per output Shikumi produced or reused, with the NAR hash it had then.
    "CREATE TABLE outputs (
        path TEXT PRIMARY KEY NOT NULL,
        provenance INTEGER NOT NULL CHECK (provenance IN (0, 1)),
        nar_hash BLOB NOT NULL CHECK (length(nar_hash) = 32)
    ) STRICT, WITHOUT ROWID;",
    // the non-redistributable mark beside provenance, and the warm manifest's last-used times.
    // nothing could be marked before, so every older row is redistributable.
    "ALTER TABLE outputs ADD COLUMN redistributable INTEGER NOT NULL DEFAULT 1
        CHECK (redistributable IN (0, 1));
    CREATE TABLE warm (
        path TEXT PRIMARY KEY NOT NULL,
        last_used_ms INTEGER NOT NULL
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX warm_by_last_use ON warm (last_used_ms);",
    // the output family an output was produced in, which confirmation has to match, and the
    // action index of which output each unit's derivation gave. older rows have no family.
    "ALTER TABLE outputs ADD COLUMN family TEXT CHECK (family IS NULL OR length(family) > 0);
    CREATE TABLE actions (
        derivation TEXT PRIMARY KEY NOT NULL,
        output TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;",
    // the store snapshots of incremental sessions. per key it holds the one recorded last, the
    // environment it read, and whether it was made from an empty start, which alone lets it be
    // shared.
    "CREATE TABLE snapshots (
        key BLOB PRIMARY KEY NOT NULL CHECK (length(key) = 32),
        path TEXT NOT NULL,
        reads TEXT NOT NULL,
        shareable INTEGER NOT NULL CHECK (shareable IN (0, 1))
    ) STRICT, WITHOUT ROWID;",
    // the source-reads index. per key it holds what each run of it read, with what it gave and
    // when it was recorded or last reused, which bounds how long a set is kept.
    "CREATE TABLE source_reads (
        key BLOB NOT NULL CHECK (length(key) = 32),
        digest BLOB NOT NULL CHECK (length(digest) = 32),
        reads TEXT NOT NULL,
        output TEXT NOT NULL,
        recorded_ms INTEGER NOT NULL,
        PRIMARY KEY (key, digest)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX source_reads_by_age ON source_reads (recorded_ms);",
    // the paths a build returned before their adds landed, each with what its add reads and the
    // worktree whose ingest owner adds it. `kind` is 0 for an output's staged tree, 1 for a kept
    // source tree, with the lock that keeps it, and 2 for a snapshot's NAR, with the record its
    // add is followed by.
    "CREATE TABLE pending (
        path TEXT NOT NULL,
        nar_hash BLOB NOT NULL CHECK (length(nar_hash) = 32),
        nar_size INTEGER NOT NULL CHECK (nar_size >= 0),
        refs TEXT NOT NULL,
        kind INTEGER NOT NULL CHECK (kind IN (0, 1, 2)),
        staged TEXT NOT NULL,
        tree_lock TEXT CHECK ((kind = 1) = (tree_lock IS NOT NULL)),
        snapshot_key BLOB CHECK ((kind = 2) = (snapshot_key IS NOT NULL)),
        snapshot_reads TEXT CHECK ((kind = 2) = (snapshot_reads IS NOT NULL)),
        snapshot_shareable INTEGER CHECK ((kind = 2) = (snapshot_shareable IS NOT NULL)),
        worktree TEXT NOT NULL,
        PRIMARY KEY (worktree, path)
    ) STRICT, WITHOUT ROWID;",
    // whether the build that recorded a pending path held it, or knew the store lacked it, before
    // it handed it over. one it didn't may be a path the store had before the build, which no one
    // may name added. a row recorded before carries no such fact, so it's taken as unheld.
    "ALTER TABLE pending ADD COLUMN held INTEGER NOT NULL DEFAULT 0 CHECK (held IN (0, 1));",
    // an output's home, the store (0) or Shikumi's own cache (1). every row from before had its
    // bytes added to the store, so it reads as the store. `cached` is where the cache holds each
    // path it's home to, a unit's output tree (kind 0) or a session's snapshot NAR (kind 1), with
    // the stats its copy was recorded with and its copy in the front tier until it's landed.
    // only an output's copy is ever in the front tier, and the owner's landing finds those by
    // `cached_in_front`. `worktrees` names each worktree whose kept generations eviction leaves
    // alone. nothing is pending any more, since what a build made stays in the cache rather than
    // waiting for an add.
    "ALTER TABLE outputs ADD COLUMN home INTEGER NOT NULL DEFAULT 0 CHECK (home IN (0, 1));
    CREATE TABLE cached (
        path TEXT PRIMARY KEY NOT NULL,
        kind INTEGER NOT NULL CHECK (kind IN (0, 1)),
        nar_hash BLOB NOT NULL CHECK (length(nar_hash) = 32),
        bytes INTEGER NOT NULL CHECK (bytes >= 0),
        refs TEXT NOT NULL,
        stats TEXT NOT NULL,
        front TEXT CHECK (front IS NULL OR (kind = 0 AND length(front) > 0))
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX cached_in_front ON cached (front) WHERE front IS NOT NULL;
    CREATE TABLE worktrees (
        roots TEXT PRIMARY KEY NOT NULL
    ) STRICT, WITHOUT ROWID;
    DROP TABLE pending;",
    // what's known of each derivation's reproducibility: 0 the build-twice check found it
    // reproducible, 1 a rebuild met another output in the action index, 2 the check found other
    // bytes. nothing was recorded before, so no derivation has a row. `gave` is every output each
    // derivation gave, which the action index forgets once a rebuild replaces it, so the push
    // finds the derivation behind an older output a dependent was built on. outputs recorded
    // before have none, as they have no mark to find.
    "CREATE TABLE reproducibility (
        derivation TEXT PRIMARY KEY NOT NULL,
        state INTEGER NOT NULL CHECK (state IN (0, 1, 2))
    ) STRICT, WITHOUT ROWID;
    CREATE TABLE gave (
        output TEXT PRIMARY KEY NOT NULL,
        derivation TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;",
    // warm sessions rest in their worktrees' slots, each with the record its keep took, which
    // replaces the store snapshots. each slot, by its worktree's sessions directory and its key,
    // has the worktree's roots, when it was kept and last used, and the record. the snapshots'
    // rows go, and with them the cache's rows of their NARs, whose files the cache's sweep then
    // takes as copies no row names.
    "DROP TABLE snapshots;
    DELETE FROM cached WHERE kind = 1;
    CREATE TABLE sessions (
        sessions TEXT NOT NULL,
        key BLOB NOT NULL CHECK (length(key) = 32),
        worktree TEXT NOT NULL,
        kept_ms INTEGER NOT NULL,
        used_ms INTEGER NOT NULL,
        record BLOB NOT NULL,
        PRIMARY KEY (sessions, key)
    ) STRICT, WITHOUT ROWID;
    CREATE INDEX sessions_by_key ON sessions (key, kept_ms);",
    // which metadata output each codegen output's compile released, so a pair is reused only
    // whole, from one compile. a codegen output holds the files its metadata output was made of,
    // so a row is a fact about its codegen output and goes with that output's record. nothing was
    // recorded before, so a pair built before runs once more and records its row.
    "CREATE TABLE partners (
        codegen TEXT PRIMARY KEY NOT NULL,
        metadata TEXT NOT NULL
    ) STRICT, WITHOUT ROWID;",
];

/// the schema version this build of Shikumi writes.
pub(crate) const VERSION: i64 = MIGRATIONS.len() as i64;

/// brings the database up to [`VERSION`]. the version is read first without a lock, so opening a
/// current database costs no write. an older one is migrated under the write lock and its version
/// read again there, so two commands opening it at once migrate it once.
pub(crate) fn migrate(connection: &mut Connection, path: &Path) -> Result<(), StateError> {
    if version(connection, path)? == VERSION {
        return Ok(());
    }
    migrate_to(connection, path, VERSION)
}

pub(crate) fn migrate_to(
    connection: &mut Connection,
    path: &Path,
    target: i64,
) -> Result<(), StateError> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failure(path, "start a migration"))?;
    let found = version(&transaction, path)?;
    if found > VERSION {
        return Err(StateError::Newer {
            path: path.to_owned(),
            version: found,
            known: VERSION,
        });
    }
    if found >= target {
        return Ok(());
    }
    let from = usize::try_from(found).map_err(|_| StateError::Row {
        path: path.to_owned(),
        detail: format!("its schema version is {found}"),
    })?;
    let to = usize::try_from(target).expect("a target is a known version");
    for migration in &MIGRATIONS[from..to] {
        transaction
            .execute_batch(migration)
            .map_err(failure(path, "migrate its schema"))?;
    }
    transaction
        .pragma_update(None, "user_version", target)
        .map_err(failure(path, "record its schema version"))?;
    transaction
        .commit()
        .map_err(failure(path, "commit a migration"))
}

fn version(connection: &Connection, path: &Path) -> Result<i64, StateError> {
    connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(failure(path, "read its schema version"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use shikumi_derivation::{Sha256, StorePath};

    use super::*;
    use crate::{Database, Facts, Family, OutputRecord, Provenance, Redistribution};

    /// a database at schema version 1, as the first release of the schema wrote it, holding one
    /// asserted and one built output. it's tracked, never regenerated. a test that rebuilt it
    /// from today's code couldn't catch a change to the old migration.
    const V1: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v1.sqlite");

    fn path(base: &str) -> StorePath {
        StorePath::from_base_name(base).unwrap()
    }

    fn schema_of(connection: &Connection) -> Vec<String> {
        let mut statement = connection
            .prepare("SELECT sql FROM sqlite_master ORDER BY name")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn a_version_one_database_opens_migrated_with_its_rows() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("state.sqlite");
        std::fs::copy(V1, &copy).unwrap();
        // a copy keeps the fixture's mode, which a source tree in the store has made read-only.
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
        let database = Database::open(&copy).unwrap();

        let asserted = path("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-asserted");
        let built = path("1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-built");
        let found = database
            .read(|read| read.outputs(&[asserted.clone(), built.clone()]))
            .unwrap();
        assert_eq!(
            found[&asserted],
            OutputRecord {
                path: asserted.clone(),
                facts: Facts {
                    provenance: Provenance::Asserted,
                    nar_hash: Sha256::from_bytes([1; 32]),
                    redistribution: Redistribution::Allowed,
                    family: None,
                    home: crate::Home::Store,
                },
            }
        );
        assert_eq!(found[&built].facts.provenance, Provenance::Built);
        assert_eq!(found[&built].facts.redistribution, Redistribution::Allowed);

        // what version 2 added works on the migrated file: the mark and the warm table.
        database
            .write({
                let mut marked = found[&built].clone();
                marked.facts.redistribution = Redistribution::Forbidden;
                let built = built.clone();
                move |write| {
                    write.record_outputs(&[marked])?;
                    write.touch_warm(std::slice::from_ref(&built), 10)
                }
            })
            .unwrap();
        let (marked, warm) = database
            .read(|read| Ok((read.outputs(std::slice::from_ref(&built))?, read.warm()?)))
            .unwrap();
        assert_eq!(
            marked[&built].facts.redistribution,
            Redistribution::Forbidden
        );
        assert_eq!(warm, vec![(built.clone(), 10)]);

        // and what version 3 added: a family on an older row, and the action index.
        let drv = path("2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-unit.drv");
        database
            .write({
                let (drv, asserted) = (drv.clone(), asserted.clone());
                move |write| {
                    write.record_actions(&[(drv, asserted.clone())])?;
                    write.confirm(
                        &Family::new("opt0").unwrap(),
                        &[(asserted, Sha256::from_bytes([1; 32]))],
                    )
                }
            })
            .unwrap();
        let actions = database
            .read(|read| read.actions(std::slice::from_ref(&drv)))
            .unwrap();
        assert_eq!(actions[&drv], asserted);
        let connection = Connection::open(&copy).unwrap();
        assert_eq!(version(&connection, &copy).unwrap(), VERSION);
    }

    /// a database at schema version 3, as migrations 1 to 3 wrote it, with an asserted output in
    /// a family, a built one without, an action and a warm row. tracked, never regenerated.
    const V3: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v3.sqlite");

    #[test]
    fn a_version_three_database_opens_migrated_with_its_rows_and_takes_kept_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("state.sqlite");
        std::fs::copy(V3, &copy).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
        let database = Database::open(&copy).unwrap();
        let asserted = path("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-asserted");
        let drv = path("2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-unit.drv");
        let (outputs, actions) = database
            .read(|read| {
                Ok((
                    read.outputs(std::slice::from_ref(&asserted))?,
                    read.actions(std::slice::from_ref(&drv))?,
                ))
            })
            .unwrap();
        assert_eq!(
            outputs[&asserted].facts.family,
            Some(Family::new("rust-dev").unwrap())
        );
        assert_eq!(actions[&drv], asserted);
        let kept = crate::KeptSession {
            key: Sha256::from_bytes([3; 32]),
            sessions: std::path::PathBuf::from("/sessions"),
            worktree: std::path::PathBuf::from("/roots"),
            kept_ms: 1,
            record: b"record".to_vec(),
        };
        database
            .write({
                let kept = kept.clone();
                move |write| write.keep_session(&kept)
            })
            .unwrap();
        assert_eq!(
            database
                .read(|read| read.kept_sessions_of(&kept.key))
                .unwrap(),
            vec![kept]
        );
        let connection = Connection::open(&copy).unwrap();
        assert_eq!(version(&connection, &copy).unwrap(), VERSION);
    }

    /// a database at schema version 4, as migrations 1 to 4 wrote it, with a row in each of their
    /// tables. tracked, never regenerated.
    const V4: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v4.sqlite");

    #[test]
    fn a_version_four_database_opens_migrated_with_its_rows_and_takes_source_reads() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("state.sqlite");
        std::fs::copy(V4, &copy).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
        let database = Database::open(&copy).unwrap();
        let asserted = path("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-asserted");
        let drv = path("2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-unit.drv");
        let key = Sha256::from_bytes([3; 32]);
        let (outputs, actions) = database
            .read(|read| {
                Ok((
                    read.outputs(std::slice::from_ref(&asserted))?,
                    read.actions(std::slice::from_ref(&drv))?,
                ))
            })
            .unwrap();
        assert_eq!(outputs[&asserted].facts.provenance, Provenance::Asserted);
        assert_eq!(actions[&drv], asserted);
        // the fixture's snapshot goes with its table, which the kept sessions replace.
        let tables: Vec<String> = Connection::open(&copy)
            .unwrap()
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            !tables.iter().any(|table| table == "snapshots"),
            "{tables:?}"
        );
        assert!(tables.iter().any(|table| table == "sessions"), "{tables:?}");
        let record = crate::SourceReads {
            reads: "file\ta.rs\n".to_owned(),
            output: asserted.clone(),
        };
        database
            .write({
                let record = record.clone();
                move |write| write.record_source_reads(&[(key, record)], 1)
            })
            .unwrap();
        let found = database.read(|read| read.source_reads(&[key])).unwrap();
        assert_eq!(found[&key][0].reads, record);
        let connection = Connection::open(&copy).unwrap();
        assert_eq!(version(&connection, &copy).unwrap(), VERSION);
    }

    /// a database at schema version 6, as migrations 1 to 6 wrote it, with one path pending for a
    /// worktree. tracked, never regenerated.
    const V6: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v6.sqlite");

    // a record from before Shikumi's cache had its bytes added to the store, so it reads as
    // store-homed, and a build holds it in the store rather than looking for a copy no cache has.
    // what was pending then is dropped with its table. its record reads as the store too, and a
    // build that finds the store without it runs its unit again.
    #[test]
    fn a_record_from_before_the_cache_reads_as_store_homed() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("state.sqlite");
        std::fs::copy(V6, &copy).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut connection = Connection::open(&copy).unwrap();
        migrate_to(&mut connection, &copy, 7).unwrap();
        let before = path("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-before");
        connection
            .execute(
                "INSERT INTO outputs (path, provenance, nar_hash, redistributable, family)
                 VALUES (?1, 1, ?2, 1, 'dev')",
                rusqlite::params![before.base_name(), [5u8; 32].as_slice()],
            )
            .unwrap();
        drop(connection);
        let database = Database::open(&copy).unwrap();
        let found = database
            .read(|read| read.outputs(std::slice::from_ref(&before)))
            .unwrap();
        assert_eq!(
            found[&before].facts.home,
            crate::Home::Store,
            "a record from before the cache reads as the cache's"
        );
        let connection = Connection::open(&copy).unwrap();
        let tables: Vec<String> = connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!tables.iter().any(|table| table == "pending"), "{tables:?}");
        assert_eq!(version(&connection, &copy).unwrap(), VERSION);
    }

    // the cache's rows of the snapshots' NARs go with the snapshots, and an output's row stays.
    #[test]
    fn the_cache_s_snapshot_rows_go_with_the_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        let mut connection = Connection::open(&file).unwrap();
        migrate_to(&mut connection, &file, 9).unwrap();
        for (name, kind) in [("output", 0), ("snapshot", 1)] {
            connection
                .execute(
                    "INSERT INTO cached (path, kind, nar_hash, bytes, refs, stats, front)
                     VALUES (?1, ?2, ?3, 0, '', '{}', NULL)",
                    rusqlite::params![
                        path(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).base_name(),
                        kind,
                        [5u8; 32].as_slice()
                    ],
                )
                .unwrap();
        }
        migrate_to(&mut connection, &file, VERSION).unwrap();
        let kinds: Vec<i64> = connection
            .prepare("SELECT kind FROM cached")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kinds, vec![0]);
    }

    // a pair recorded before partners were, from the version 6 fixture taken to version 10. its
    // records and index entries stay, and it has no partner, so the engine runs it once more.
    #[test]
    fn a_pair_from_before_partners_keeps_its_entries_and_has_no_partner() {
        let directory = tempfile::tempdir().unwrap();
        let copy = directory.path().join("state.sqlite");
        std::fs::copy(V6, &copy).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut connection = Connection::open(&copy).unwrap();
        migrate_to(&mut connection, &copy, 10).unwrap();
        let name = |what: &str| path(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{what}"));
        let (meta, code) = (name("meta"), name("code"));
        for (derivation, output) in [(name("meta.drv"), &meta), (name("code.drv"), &code)] {
            connection
                .execute(
                    "INSERT INTO actions (derivation, output) VALUES (?1, ?2)",
                    [derivation.base_name(), output.base_name()],
                )
                .unwrap();
        }
        drop(connection);
        let database = Database::open(&copy).unwrap();
        let (actions, partners) = database
            .read(|read| {
                Ok((
                    read.actions([&name("meta.drv"), &name("code.drv")])?,
                    read.partners([&code])?,
                ))
            })
            .unwrap();
        assert_eq!(actions.len(), 2);
        assert!(partners.is_empty(), "{partners:?}");
        let pair = [(code.clone(), meta.clone())];
        database
            .write(move |write| write.record_partners(&pair))
            .unwrap();
        let partners = database.read(|read| read.partners([&code])).unwrap();
        assert_eq!(partners.get(&code), Some(&meta));
        let evicted = [code.clone()];
        database
            .write(move |write| write.forget_outputs(&evicted))
            .unwrap();
        let partners = database.read(|read| read.partners([&code])).unwrap();
        assert!(
            partners.is_empty(),
            "an evicted codegen output kept its partner"
        );
    }

    // migrations 5 and 6 are released, and the version 6 fixture is what they made.
    #[test]
    fn the_first_six_migrations_still_make_the_version_six_schema() {
        let directory = tempfile::tempdir().unwrap();
        let fresh = directory.path().join("fresh.sqlite");
        let mut connection = Connection::open(&fresh).unwrap();
        migrate_to(&mut connection, &fresh, 6).unwrap();
        let fixture =
            Connection::open_with_flags(V6, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(schema_of(&connection), schema_of(&fixture));
        assert_eq!(version(&fixture, Path::new(V6)).unwrap(), 6);
    }

    #[test]
    fn the_first_four_migrations_still_make_the_version_four_schema() {
        let directory = tempfile::tempdir().unwrap();
        let fresh = directory.path().join("fresh.sqlite");
        let mut connection = Connection::open(&fresh).unwrap();
        migrate_to(&mut connection, &fresh, 4).unwrap();
        let fixture =
            Connection::open_with_flags(V4, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(schema_of(&connection), schema_of(&fixture));
        assert_eq!(version(&fixture, Path::new(V4)).unwrap(), 4);
    }

    // like the first, migrations 2 and 3 are released, and the version 3 fixture is what they made.
    #[test]
    fn the_first_three_migrations_still_make_the_version_three_schema() {
        let directory = tempfile::tempdir().unwrap();
        let fresh = directory.path().join("fresh.sqlite");
        let mut connection = Connection::open(&fresh).unwrap();
        migrate_to(&mut connection, &fresh, 3).unwrap();
        let fixture =
            Connection::open_with_flags(V3, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(schema_of(&connection), schema_of(&fixture));
        assert_eq!(version(&fixture, Path::new(V3)).unwrap(), 3);
    }

    // a released migration never changes, because databases made by it exist. the fixture is
    // what migration 1 made, so this fails when someone edits it instead of appending one.
    #[test]
    fn the_first_migration_still_makes_the_fixtures_schema() {
        let directory = tempfile::tempdir().unwrap();
        let fresh = directory.path().join("fresh.sqlite");
        let mut connection = Connection::open(&fresh).unwrap();
        migrate_to(&mut connection, &fresh, 1).unwrap();
        let fixture =
            Connection::open_with_flags(V1, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(schema_of(&connection), schema_of(&fixture));
        assert_eq!(version(&fixture, Path::new(V1)).unwrap(), 1);
    }

    #[test]
    fn a_database_from_a_newer_shikumi_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        Database::open(&file).unwrap();
        Connection::open(&file)
            .unwrap()
            .pragma_update(None, "user_version", VERSION + 1)
            .unwrap();
        let error = Database::open(&file).unwrap_err();
        assert!(
            matches!(error, StateError::Newer { version, known, .. } if version == VERSION + 1 && known == VERSION),
            "{error}"
        );
    }
}
