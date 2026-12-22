//! the records of warm sessions. each worktree's slot of a key has the record its keep took of the
//! session there, so a check of the slot and a seed of another worktree find it. what a record
//! holds, and the rule that trusts a slot by it, is shikumi-stat's. where slots are and how a
//! worktree seeds from another's is in docs/architecture/rust-incremental.md, under Lifecycle.

use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;
use shikumi_derivation::Sha256;

use crate::StateError;
use crate::database::{Read, Write};

/// a slot's kept session. the slot is its worktree's sessions directory joined with the key's
/// hex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptSession {
    /// everything that makes one session unusable for another, digested by the backend.
    pub key: Sha256,
    /// the sessions directory of the worktree the slot is in.
    pub sessions: PathBuf,
    /// that worktree's roots directory, which is gone once the worktree is.
    pub worktree: PathBuf,
    /// when the session was kept, in milliseconds since the epoch, which orders a key's slots
    /// newest first.
    pub kept_ms: i64,
    /// the record of the session's files, as shikumi-stat writes it.
    pub record: Vec<u8>,
}

type Row = (Vec<u8>, String, String, i64, Vec<u8>);

impl Read<'_> {
    /// the session kept in `key`'s slot in the worktree sessions directory `sessions`, if one is.
    pub fn kept_session(
        &self,
        sessions: &Path,
        key: &Sha256,
    ) -> Result<Option<KeptSession>, StateError> {
        let row: Option<Row> = self
            .connection
            .prepare_cached(
                "SELECT key, sessions, worktree, kept_ms, record FROM sessions
                 WHERE sessions = ?1 AND key = ?2",
            )
            .map_err(self.fail("prepare a kept session's lookup"))?
            .query_row(
                rusqlite::params![sessions.to_string_lossy(), key.as_bytes().as_slice()],
                row,
            )
            .optional()
            .map_err(self.fail("look up a kept session"))?;
        row.map(|row| self.kept_from(row)).transpose()
    }

    /// every slot's kept session of `key`, whichever worktree's, the newest kept first.
    pub fn kept_sessions_of(&self, key: &Sha256) -> Result<Vec<KeptSession>, StateError> {
        self.connection
            .prepare_cached(
                "SELECT key, sessions, worktree, kept_ms, record FROM sessions INDEXED BY
                 sessions_by_key WHERE key = ?1 ORDER BY kept_ms DESC",
            )
            .map_err(self.fail("prepare a key's kept sessions"))?
            .query_map([key.as_bytes().as_slice()], row)
            .map_err(self.fail("list a key's kept sessions"))?
            .map(|row| {
                row.map_err(self.fail("read a kept session"))
                    .and_then(|row| self.kept_from(row))
            })
            .collect()
    }

    /// each key with a kept session in the worktree sessions directory `sessions`, with when it
    /// was last used: kept, taken, copied or linked from.
    pub fn sessions_in(&self, sessions: &Path) -> Result<Vec<(Sha256, i64)>, StateError> {
        self.connection
            .prepare_cached("SELECT key, used_ms FROM sessions WHERE sessions = ?1")
            .map_err(self.fail("prepare a worktree's kept sessions"))?
            .query_map([sessions.to_string_lossy()], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(self.fail("list a worktree's kept sessions"))?
            .map(|row| {
                let (key, used) = row.map_err(self.fail("read a kept session"))?;
                Ok((self.kept_key(&key)?, used))
            })
            .collect()
    }

    /// every worktree sessions directory a session is kept in, with its worktree's roots.
    pub fn session_directories(&self) -> Result<Vec<(PathBuf, PathBuf)>, StateError> {
        self.connection
            .prepare_cached("SELECT DISTINCT sessions, worktree FROM sessions ORDER BY sessions")
            .map_err(self.fail("prepare the sessions directories' listing"))?
            .query_map([], |row| {
                Ok((
                    PathBuf::from(row.get::<_, String>(0)?),
                    PathBuf::from(row.get::<_, String>(1)?),
                ))
            })
            .map_err(self.fail("list the sessions directories"))?
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a sessions directory"))
    }

    fn kept_from(
        &self,
        (key, sessions, worktree, kept_ms, record): Row,
    ) -> Result<KeptSession, StateError> {
        Ok(KeptSession {
            key: self.kept_key(&key)?,
            sessions: PathBuf::from(sessions),
            worktree: PathBuf::from(worktree),
            kept_ms,
            record,
        })
    }

    fn kept_key(&self, key: &[u8]) -> Result<Sha256, StateError> {
        let bytes: [u8; 32] = key.try_into().map_err(|_| StateError::Row {
            path: self.path.to_owned(),
            detail: format!("a kept session's key is {} bytes", key.len()),
        })?;
        Ok(Sha256::from_bytes(bytes))
    }
}

fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

impl Write<'_> {
    /// records `kept` as its slot's session, replacing what was recorded there. a keep is a use.
    pub fn keep_session(&self, kept: &KeptSession) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Session, |statements| {
            statements
                .prepare(
                    "prepare a kept session's record",
                    "INSERT INTO sessions (sessions, key, worktree, kept_ms, used_ms, record)
                     VALUES (?1, ?2, ?3, ?4, ?4, ?5)
                     ON CONFLICT (sessions, key) DO UPDATE SET worktree = excluded.worktree,
                         kept_ms = excluded.kept_ms, used_ms = excluded.used_ms,
                         record = excluded.record",
                )?
                .execute(rusqlite::params![
                    kept.sessions.to_string_lossy(),
                    kept.key.as_bytes().as_slice(),
                    kept.worktree.to_string_lossy(),
                    kept.kept_ms,
                    kept.record,
                ])
                .map_err(self.fail("record a kept session"))?;
            Ok(())
        })
    }

    /// marks `key`'s slot in `sessions` used at `now_ms`, as a copy or a link of it is.
    pub fn use_session(
        &self,
        sessions: &Path,
        key: &Sha256,
        now_ms: i64,
    ) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Session, |statements| {
            statements
                .prepare(
                    "prepare a kept session's use",
                    "UPDATE sessions SET used_ms = ?3 WHERE sessions = ?1 AND key = ?2",
                )?
                .execute(rusqlite::params![
                    sessions.to_string_lossy(),
                    key.as_bytes().as_slice(),
                    now_ms,
                ])
                .map_err(self.fail("mark a kept session used"))?;
            Ok(())
        })
    }

    /// forgets the session kept in `key`'s slot in `sessions`, which is gone or no longer holds.
    pub fn forget_session(&self, sessions: &Path, key: &Sha256) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::ForgetSession, |statements| {
            statements
                .prepare(
                    "prepare a kept session's removal",
                    "DELETE FROM sessions WHERE sessions = ?1 AND key = ?2",
                )?
                .execute(rusqlite::params![
                    sessions.to_string_lossy(),
                    key.as_bytes().as_slice()
                ])
                .map_err(self.fail("forget a kept session"))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    use super::*;

    fn kept(key: u8, sessions: &str, kept_ms: i64) -> KeptSession {
        KeptSession {
            key: Sha256::from_bytes([key; 32]),
            sessions: PathBuf::from(sessions),
            worktree: PathBuf::from(format!("{sessions}-roots")),
            kept_ms,
            record: format!("{sessions} {kept_ms}").into_bytes(),
        }
    }

    // a key's slots are found newest kept first, whichever worktree holds them. a slot's record
    // is replaced by its next keep and gone once forgotten, and a use moves only its use.
    #[test]
    fn a_key_finds_its_slots_newest_first_in_every_worktree() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let rows = [
            kept(1, "/a", 1),
            kept(1, "/b", 3),
            kept(1, "/a", 2),
            kept(2, "/a", 9),
        ];
        for one in rows.clone() {
            database
                .write(move |write| write.keep_session(&one))
                .unwrap();
        }
        let key = Sha256::from_bytes([1; 32]);
        let found = database.read(|read| read.kept_sessions_of(&key)).unwrap();
        assert_eq!(found, vec![rows[1].clone(), rows[2].clone()]);
        database
            .write(move |write| write.use_session(Path::new("/a"), &key, 7))
            .unwrap();
        let used = database
            .read(|read| read.sessions_in(Path::new("/a")))
            .unwrap();
        assert!(used.contains(&(key, 7)), "{used:?}");
        assert_eq!(
            database
                .read(|read| read.kept_session(Path::new("/a"), &key))
                .unwrap(),
            Some(rows[2].clone()),
            "a use changed the record"
        );
        database
            .write(move |write| write.forget_session(Path::new("/b"), &key))
            .unwrap();
        let found = database.read(|read| read.kept_sessions_of(&key)).unwrap();
        assert_eq!(found, vec![rows[2].clone()]);
        let directories = database.read(|read| read.session_directories()).unwrap();
        assert_eq!(
            directories,
            vec![(PathBuf::from("/a"), PathBuf::from("/a-roots"))]
        );
    }
}
