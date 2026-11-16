//! the store snapshots of warm state: per key, the content-addressed store path of the snapshot
//! recorded last, what its run read from its environment, and whether it may be shared. how
//! snapshots are published and found is in docs/explanation/architecture.md, under Rust below the
//! crate.

use rusqlite::OptionalExtension;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_derivation::{Sha256, StorePath};

use crate::StateError;
use crate::database::{Read, Write};

/// a recorded snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// everything that makes one session unusable for another, digested by the backend.
    pub key: Sha256,
    pub path: StorePath,
    /// what the session read from its environment, in the backend's words, which a build checks
    /// against its own before seeding.
    pub reads: String,
    pub shareable: Shareable,
}

/// whether a snapshot may leave this machine: only one a sandboxed build made from an empty start
/// may, since a session a seeded build wrote rests on whatever seeded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shareable {
    /// made from an empty start.
    Yes,
    /// made by a seeded build, so local.
    Local,
}

// the column's encoding, which the schema's migration fixed: `shareable` is 1 for yes.

impl ToSql for Shareable {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self {
            Self::Yes => 1,
            Self::Local => 0,
        }))
    }
}

impl FromSql for Shareable {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            1 => Ok(Self::Yes),
            0 => Ok(Self::Local),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

impl Read<'_> {
    /// the snapshot recorded for `key`, if any.
    pub fn snapshot(&self, key: &Sha256) -> Result<Option<Snapshot>, StateError> {
        let row: Option<(String, String, Shareable)> = self
            .connection
            .prepare_cached("SELECT path, reads, shareable FROM snapshots WHERE key = ?1")
            .map_err(self.fail("prepare a snapshot lookup"))?
            .query_row([key.as_bytes().as_slice()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .optional()
            .map_err(self.fail("look up a snapshot"))?;
        row.map(|(path, reads, shareable)| {
            let path = StorePath::from_base_name(&path).map_err(|error| StateError::Row {
                path: self.path.to_owned(),
                detail: format!("a snapshot names '{path}': {error}"),
            })?;
            Ok(Snapshot {
                key: *key,
                path,
                reads,
                shareable,
            })
        })
        .transpose()
    }
}

impl Write<'_> {
    /// records `snapshot` as its key's, replacing whatever was recorded before.
    pub fn record_snapshot(&self, snapshot: &Snapshot) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Snapshot, || {
            self.connection
                .prepare_cached(
                    "INSERT INTO snapshots (key, path, reads, shareable) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (key) DO UPDATE SET path = excluded.path, reads = excluded.reads,
                         shareable = excluded.shareable",
                )
                .map_err(self.fail("prepare a snapshot record"))?
                .execute(rusqlite::params![
                    snapshot.key.as_bytes().as_slice(),
                    snapshot.path.base_name(),
                    snapshot.reads,
                    snapshot.shareable,
                ])
                .map_err(self.fail("record a snapshot"))?;
            Ok(())
        })
    }

    /// forgets `key`'s snapshot if it's still `path`, which a build found gone or broken. one
    /// recorded since is newer than what found this one wanting, and stays.
    pub fn forget_snapshot(&self, key: &Sha256, path: &StorePath) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::ForgetSnapshot, || {
            self.connection
                .prepare_cached("DELETE FROM snapshots WHERE key = ?1 AND path = ?2")
                .map_err(self.fail("prepare a snapshot removal"))?
                .execute(rusqlite::params![
                    key.as_bytes().as_slice(),
                    path.base_name()
                ])
                .map_err(self.fail("forget a snapshot"))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    use super::*;

    fn snapshot(key: u8, name: &str) -> Snapshot {
        Snapshot {
            key: Sha256::from_bytes([key; 32]),
            path: StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}"))
                .unwrap(),
            reads: "HOME\n".to_owned(),
            shareable: Shareable::Local,
        }
    }

    // a key finds the snapshot recorded last for it, and forgetting a snapshot that has since been
    // replaced leaves the newer one.
    #[test]
    fn a_key_finds_the_snapshot_recorded_last() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (first, second, other) = (snapshot(1, "a"), snapshot(1, "b"), snapshot(2, "c"));
        for recorded in [first.clone(), second.clone(), other.clone()] {
            database
                .write(move |write| write.record_snapshot(&recorded))
                .unwrap();
        }
        let found = database.read(|read| read.snapshot(&first.key)).unwrap();
        assert_eq!(found, Some(second.clone()));
        let stale = first.clone();
        database
            .write(move |write| write.forget_snapshot(&stale.key, &stale.path))
            .unwrap();
        assert_eq!(
            database.read(|read| read.snapshot(&first.key)).unwrap(),
            Some(second.clone())
        );
        database
            .write(move |write| write.forget_snapshot(&second.key, &second.path))
            .unwrap();
        assert_eq!(
            database.read(|read| read.snapshot(&first.key)).unwrap(),
            None
        );
        assert_eq!(
            database.read(|read| read.snapshot(&other.key)).unwrap(),
            Some(other)
        );
    }
}
