//! the paths a build returned before their adds landed, per worktree, keyed by the worktree's root
//! generations' directory: per path, what its add reads, the NAR hash and size it was addressed by
//! and its references. two worktrees can have one path pending, each with its own copy. a
//! pending path isn't present: nothing reuses, roots or reports it as a store path until its add
//! lands and its record goes. how late adds work is in docs/explanation/architecture.md, under
//! Execution.

use std::path::PathBuf;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_derivation::{Sha256, StorePath};

use crate::StateError;
use crate::database::{Read, Write};
use crate::snapshots::{Shareable, Snapshot};

/// a path staged and waiting for its add.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub path: StorePath,
    pub nar_hash: Sha256,
    pub nar_size: u64,
    pub references: Vec<StorePath>,
    pub staged: Staged,
    /// whether the build that recorded it held it, or knew the store lacked it, before it handed
    /// it over. one it didn't may be a path the store had before the build, which whoever finds
    /// it in the store names nowhere.
    pub held: bool,
}

/// what a pending path's add reads, which nothing writes again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Staged {
    /// a unit's output, the tree its program left, moved out of its run directory to a place of
    /// its own, which goes once the add lands.
    Output(PathBuf),
    /// a source a pending output refers to, the tree the backend keeps it as, which stays while
    /// the shared lock on the file `lock` is held, and isn't the owner's to remove.
    Source { tree: PathBuf, lock: PathBuf },
    /// a warm session's snapshot, a NAR in the file `nar`, which goes once the add lands; its
    /// record is written only then, so a recorded snapshot is always whole in the store.
    Snapshot {
        nar: PathBuf,
        key: Sha256,
        reads: String,
        shareable: Shareable,
    },
}

impl Staged {
    /// the file or tree the add reads.
    pub fn at(&self) -> &std::path::Path {
        match self {
            Self::Output(dir) => dir,
            Self::Source { tree, .. } => tree,
            Self::Snapshot { nar, .. } => nar,
        }
    }

    /// the record that follows the add of `path`, for a snapshot.
    pub fn snapshot(&self, path: &StorePath) -> Option<Snapshot> {
        match self {
            Self::Snapshot {
                key,
                reads,
                shareable,
                ..
            } => Some(Snapshot {
                key: *key,
                path: path.clone(),
                reads: reads.clone(),
                shareable: *shareable,
            }),
            Self::Output(_) | Self::Source { .. } => None,
        }
    }
}

/// [`Staged`]'s kind, as the `kind` column holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Output,
    Source,
    Snapshot,
}

// the column's encoding, which the schema's migration fixed.
impl ToSql for Kind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self {
            Self::Output => 0,
            Self::Source => 1,
            Self::Snapshot => 2,
        }))
    }
}

impl FromSql for Kind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(Self::Output),
            1 => Ok(Self::Source),
            2 => Ok(Self::Snapshot),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

/// one row as the table holds it.
struct Row {
    path: String,
    nar_hash: Vec<u8>,
    nar_size: i64,
    refs: String,
    kind: Kind,
    staged: String,
    tree_lock: Option<String>,
    snapshot_key: Option<Vec<u8>>,
    snapshot_reads: Option<String>,
    snapshot_shareable: Option<Shareable>,
    held: bool,
}

impl Read<'_> {
    /// every path pending for `worktree`, by path.
    pub fn pending(&self, worktree: &std::path::Path) -> Result<Vec<Pending>, StateError> {
        let worktree_text = worktree.to_string_lossy();
        let rows: Vec<Row> = self
            .connection
            .prepare_cached(
                "SELECT path, nar_hash, nar_size, refs, kind, staged, tree_lock, snapshot_key,
                     snapshot_reads, snapshot_shareable, held
                 FROM pending WHERE worktree = ?1 ORDER BY path",
            )
            .map_err(self.fail("prepare a pending lookup"))?
            .query_map([worktree_text.as_ref()], |row| {
                Ok(Row {
                    path: row.get(0)?,
                    nar_hash: row.get(1)?,
                    nar_size: row.get(2)?,
                    refs: row.get(3)?,
                    kind: row.get(4)?,
                    staged: row.get(5)?,
                    tree_lock: row.get(6)?,
                    snapshot_key: row.get(7)?,
                    snapshot_reads: row.get(8)?,
                    snapshot_shareable: row.get(9)?,
                    held: row.get(10)?,
                })
            })
            .map_err(self.fail("look up pending paths"))?
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a pending path"))?;
        let broken = |detail: String| StateError::Row {
            path: self.path.to_owned(),
            detail,
        };
        let hash = |bytes: Vec<u8>, what: &str| {
            bytes
                .try_into()
                .map(Sha256::from_bytes)
                .map_err(|_| broken(format!("a pending {what} isn't 32 bytes")))
        };
        rows.into_iter()
            .map(|row| {
                let parse = |name: &str| {
                    StorePath::from_base_name(name)
                        .map_err(|error| broken(format!("a pending path names '{name}': {error}")))
                };
                // the table's checks keep each kind's columns set exactly when it's that kind.
                let missing = || broken(format!("{}'s pending row lacks a column", row.path));
                let staged = PathBuf::from(&row.staged);
                let staged = match row.kind {
                    Kind::Output => Staged::Output(staged),
                    Kind::Source => Staged::Source {
                        tree: staged,
                        lock: PathBuf::from(row.tree_lock.clone().ok_or_else(missing)?),
                    },
                    Kind::Snapshot => Staged::Snapshot {
                        nar: staged,
                        key: hash(row.snapshot_key.clone().ok_or_else(missing)?, "key")?,
                        reads: row.snapshot_reads.clone().ok_or_else(missing)?,
                        shareable: row.snapshot_shareable.ok_or_else(missing)?,
                    },
                };
                Ok(Pending {
                    path: parse(&row.path)?,
                    nar_hash: hash(row.nar_hash, "NAR hash")?,
                    nar_size: u64::try_from(row.nar_size)
                        .map_err(|_| broken(format!("a pending NAR size is {}", row.nar_size)))?,
                    references: row.refs.lines().map(parse).collect::<Result<_, _>>()?,
                    staged,
                    held: row.held,
                })
            })
            .collect()
    }
}

impl Read<'_> {
    /// every worktree with a path pending, by its root generations' directory.
    pub fn pending_worktrees(&self) -> Result<Vec<PathBuf>, StateError> {
        self.connection
            .prepare_cached("SELECT DISTINCT worktree FROM pending ORDER BY worktree")
            .map_err(self.fail("prepare a pending worktree lookup"))?
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(self.fail("look up pending worktrees"))?
            .map(|row| row.map(PathBuf::from))
            .collect::<Result<_, _>>()
            .map_err(self.fail("read a pending worktree"))
    }
}

impl Write<'_> {
    /// records `pending` as waiting for their adds in `worktree`, replacing what was recorded there
    /// for each path.
    pub fn record_pending(
        &self,
        worktree: &std::path::Path,
        pending: &[Pending],
    ) -> Result<(), StateError> {
        let worktree = worktree.to_string_lossy();
        self.writing(crate::durability::Kind::Pending, || {
            let mut statement = self
                .connection
                .prepare_cached(
                    "INSERT INTO pending (path, nar_hash, nar_size, refs, kind, staged, tree_lock,
                         snapshot_key, snapshot_reads, snapshot_shareable, worktree, held)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT (worktree, path) DO UPDATE SET nar_hash = excluded.nar_hash,
                         nar_size = excluded.nar_size, refs = excluded.refs, kind = excluded.kind,
                         staged = excluded.staged, tree_lock = excluded.tree_lock,
                         snapshot_key = excluded.snapshot_key,
                         snapshot_reads = excluded.snapshot_reads,
                         snapshot_shareable = excluded.snapshot_shareable,
                         held = excluded.held",
                )
                .map_err(self.fail("prepare a pending record"))?;
            for output in pending {
                let mut refs = String::new();
                for reference in &output.references {
                    refs.push_str(reference.base_name());
                    refs.push('\n');
                }
                let (kind, lock, key, reads, shareable) = match &output.staged {
                    Staged::Output(_) => (Kind::Output, None, None, None, None),
                    Staged::Source { lock, .. } => {
                        (Kind::Source, Some(lock.to_string_lossy()), None, None, None)
                    }
                    Staged::Snapshot {
                        key,
                        reads,
                        shareable,
                        ..
                    } => (
                        Kind::Snapshot,
                        None,
                        Some(key.as_bytes().as_slice()),
                        Some(reads.as_str()),
                        Some(*shareable),
                    ),
                };
                statement
                    .execute(rusqlite::params![
                        output.path.base_name(),
                        output.nar_hash.as_bytes().as_slice(),
                        i64::try_from(output.nar_size).unwrap_or(i64::MAX),
                        refs,
                        kind,
                        output.staged.at().to_string_lossy(),
                        lock,
                        key,
                        reads,
                        shareable,
                        worktree,
                        output.held,
                    ])
                    .map_err(self.fail("record a pending path"))?;
            }
            Ok(())
        })
    }

    /// forgets `worktree`'s pending records of `paths`, whose adds landed or whose staged copies
    /// didn't hold their hashes.
    pub fn forget_pending(
        &self,
        worktree: &std::path::Path,
        paths: &[StorePath],
    ) -> Result<(), StateError> {
        let worktree = worktree.to_string_lossy();
        self.writing(crate::durability::Kind::ForgetPending, || {
            let mut statement = self
                .connection
                .prepare_cached("DELETE FROM pending WHERE worktree = ?1 AND path = ?2")
                .map_err(self.fail("prepare a pending removal"))?;
            for path in paths {
                statement
                    .execute(rusqlite::params![worktree, path.base_name()])
                    .map_err(self.fail("forget a pending path"))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    fn pending(name: &str, staged: Staged) -> Pending {
        Pending {
            path: path(name),
            nar_hash: Sha256::from_bytes([3; 32]),
            nar_size: 7,
            references: vec![path("dep"), path("other")],
            staged,
            // both values, so a round trip that lost the column fails.
            held: name == "a",
        }
    }

    fn read(database: &Database, worktree: &str) -> Vec<Pending> {
        database
            .read(|read| read.pending(std::path::Path::new(worktree)))
            .unwrap()
    }

    fn record(database: &Database, worktree: &'static str, recorded: Vec<Pending>) {
        database
            .write(move |write| write.record_pending(std::path::Path::new(worktree), &recorded))
            .unwrap();
    }

    // what a build records pending for a worktree reads back whole, each kind with what its add
    // needs, for that worktree only, and a path forgotten once its add landed is pending no more.
    #[test]
    fn a_worktree_s_pending_paths_read_back_until_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let a = pending("a", Staged::Output(PathBuf::from("/state/pending/a")));
        let b = pending(
            "b",
            Staged::Source {
                tree: PathBuf::from("/w/trees/b"),
                lock: PathBuf::from("/w/trees.lock"),
            },
        );
        let c = pending(
            "c",
            Staged::Snapshot {
                nar: PathBuf::from("/state/pending/c.nar"),
                key: Sha256::from_bytes([9; 32]),
                reads: "env".to_owned(),
                shareable: Shareable::Local,
            },
        );
        let d = pending("d", Staged::Output(PathBuf::from("/state/pending/d")));
        record(&database, "/w", vec![a.clone(), b.clone(), c.clone()]);
        record(&database, "/v", vec![d.clone()]);
        assert_eq!(read(&database, "/w"), [a.clone(), b.clone(), c.clone()]);
        assert_eq!(read(&database, "/v"), [d]);
        let worktrees = database.read(|read| read.pending_worktrees()).unwrap();
        assert_eq!(worktrees, [PathBuf::from("/v"), PathBuf::from("/w")]);
        let landed = [a.path.clone()];
        database
            .write(move |write| write.forget_pending(std::path::Path::new("/w"), &landed))
            .unwrap();
        assert_eq!(read(&database, "/w"), [b, c]);
    }

    // two worktrees can hand over the same content-addressed path, each with a staged copy of its
    // own: each reads back its own row, and one forgetting its row leaves the other's.
    #[test]
    fn two_worktrees_pending_one_path_keep_a_row_each() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let copy = |worktree: &str| {
            pending(
                "shared",
                Staged::Output(PathBuf::from(format!("/state/pending{worktree}/shared"))),
            )
        };
        let (w, v) = (copy("/w"), copy("/v"));
        record(&database, "/w", vec![w.clone()]);
        record(&database, "/v", vec![v.clone()]);
        assert_eq!(read(&database, "/w"), std::slice::from_ref(&w));
        assert_eq!(read(&database, "/v"), std::slice::from_ref(&v));
        let landed = [w.path.clone()];
        database
            .write(move |write| write.forget_pending(std::path::Path::new("/w"), &landed))
            .unwrap();
        assert!(read(&database, "/w").is_empty());
        assert_eq!(read(&database, "/v"), [v]);
    }
}
