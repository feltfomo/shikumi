//! provenance records: for every output Shikumi produces or reuses, whether a sandboxed
//! derivation built it from its declared inputs or Shikumi asserted it some other way, the NAR
//! hash it had when it was recorded, and whether it may be redistributed. the push path reads
//! these before anything reaches a shared cache, so an output is recorded before it's registered
//! in the store; one that's valid but unrecorded is one the push path can't vouch for.
//!
//! a record only ever moves towards built and towards not redistributable. asserted becomes built
//! when a sandboxed build produces the same bytes, which is confirmation; nothing makes a built
//! output asserted again, and a mark once set stays.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_derivation::{Sha256, StorePath};

use crate::StateError;
use crate::database::{Read, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    /// a sandboxed derivation produced it from its declared inputs.
    Built,
    /// Shikumi produced or reused it some other way: warm state, a reused fingerprint, or the
    /// compiler run in Shikumi's own sandbox. it stays local until a sandboxed build confirms it.
    Asserted,
}

/// whether an output may go to a public binary cache, such as a third-party jar whose licence
/// forbids redistribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redistribution {
    Allowed,
    Forbidden,
}

// the columns' encodings, which the schema's migrations fixed: `provenance` is 0 for built,
// `redistributable` is 1 for allowed.

impl ToSql for Provenance {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self {
            Self::Built => 0,
            Self::Asserted => 1,
        }))
    }
}

impl FromSql for Provenance {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(Self::Built),
            1 => Ok(Self::Asserted),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

impl ToSql for Redistribution {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self {
            Self::Allowed => 1,
            Self::Forbidden => 0,
        }))
    }
}

impl FromSql for Redistribution {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            1 => Ok(Self::Allowed),
            0 => Ok(Self::Forbidden),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRecord {
    pub path: StorePath,
    pub provenance: Provenance,
    pub nar_hash: Sha256,
    pub redistribution: Redistribution,
}

impl OutputRecord {
    fn facts(&self) -> Facts {
        Facts {
            provenance: self.provenance,
            nar_hash: self.nar_hash,
            redistribution: self.redistribution,
        }
    }
}

/// a record without its path, which the transactions here carry around keyed by a borrowed one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Facts {
    provenance: Provenance,
    nar_hash: Sha256,
    redistribution: Redistribution,
}

impl Facts {
    fn record(self, path: &StorePath) -> OutputRecord {
        OutputRecord {
            path: path.clone(),
            provenance: self.provenance,
            nar_hash: self.nar_hash,
            redistribution: self.redistribution,
        }
    }
}

/// what confirming an output found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    /// it was asserted, and the sandboxed build's bytes are the ones recorded, so it's built now.
    Confirmed,
    /// it was built already.
    AlreadyBuilt,
    /// the sandboxed build gave other bytes than the ones recorded, so the asserted output was
    /// wrong. the record stays asserted.
    Mismatch { recorded: Sha256 },
    /// nothing is recorded for the path.
    Unrecorded,
}

impl Read<'_> {
    /// the records of whichever of `paths` have one. one indexed lookup per path, so the cost is
    /// linear in the batch and logarithmic in the table.
    pub fn outputs<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, OutputRecord>, StateError> {
        Ok(self
            .facts(paths)?
            .into_iter()
            .map(|(path, facts)| (path.clone(), facts.record(path)))
            .collect())
    }

    /// what's recorded for whichever of `paths` have a record, keyed by the caller's paths.
    fn facts<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<&'p StorePath, Facts>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT provenance, nar_hash, redistributable FROM outputs WHERE path = ?1",
            )
            .map_err(self.fail("prepare a provenance lookup"))?;
        let mut found = HashMap::new();
        for path in paths {
            let row = statement
                .query_row([path.base_name()], |row| {
                    Ok((
                        row.get::<_, Provenance>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Redistribution>(2)?,
                    ))
                })
                .optional()
                .map_err(|error| match error {
                    rusqlite::Error::FromSqlConversionFailure(column, _, source) => self.row(
                        path,
                        format!("has an unknown value in column {column}: {source}"),
                    ),
                    error => self.fail("look up provenance")(error),
                })?;
            if let Some((provenance, nar_hash, redistribution)) = row {
                let nar_hash =
                    Sha256::from_bytes(nar_hash.as_slice().try_into().map_err(|_| {
                        self.row(path, format!("has a {}-byte NAR hash", nar_hash.len()))
                    })?);
                found.insert(
                    path,
                    Facts {
                        provenance,
                        nar_hash,
                        redistribution,
                    },
                );
            }
        }
        Ok(found)
    }

    fn row(&self, path: &StorePath, detail: String) -> StateError {
        StateError::Row {
            path: self.path.to_owned(),
            detail: format!("'{}' {detail}", path.base_name()),
        }
    }
}

impl Write<'_> {
    /// records each output, merging with what's already recorded for it: built wins over
    /// asserted, and a forbidden mark stays. a second NAR hash for one path is refused, and with
    /// it the whole batch, since a store path's bytes never change once it's valid.
    pub fn record_outputs(&self, records: &[OutputRecord]) -> Result<(), StateError> {
        self.merge_in(records.iter().map(|record| (&record.path, record.facts())))
    }

    /// records each `to` with the provenance, NAR hash and mark of its `from`, as re-addressing
    /// does: a content-addressed path made from an asserted output's bytes is as asserted as they
    /// are. the batch is refused when a `from` has no record, naming every one that hasn't.
    pub fn carry(&self, pairs: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        let recorded = self.facts(pairs.iter().map(|(from, _)| from))?;
        let missing: Vec<String> = pairs
            .iter()
            .filter(|(from, _)| !recorded.contains_key(from))
            .map(|(from, to)| {
                format!(
                    "'{}' has no provenance to carry to '{}'",
                    from.base_name(),
                    to.base_name()
                )
            })
            .collect();
        if !missing.is_empty() {
            return Err(StateError::Conflict {
                path: self.path.to_owned(),
                detail: missing.join(", "),
            });
        }
        self.merge_in(pairs.iter().map(|(from, to)| (to, recorded[from])))
    }

    /// confirms each asserted output against the NAR hash a sandboxed build of it gave, in input
    /// order. a match makes it built; a mismatch leaves it asserted for the caller to act on.
    pub fn confirm(&self, built: &[(StorePath, Sha256)]) -> Result<Vec<Confirmation>, StateError> {
        let recorded = self.facts(built.iter().map(|(path, _)| path))?;
        let mut answers = Vec::with_capacity(built.len());
        for (path, nar_hash) in built {
            answers.push(match recorded.get(path) {
                None => Confirmation::Unrecorded,
                Some(facts) if facts.nar_hash != *nar_hash => Confirmation::Mismatch {
                    recorded: facts.nar_hash,
                },
                Some(facts) if facts.provenance == Provenance::Built => Confirmation::AlreadyBuilt,
                Some(facts) => {
                    // the same bytes, so the merge would come to this too.
                    self.upsert(
                        path,
                        Facts {
                            provenance: Provenance::Built,
                            ..*facts
                        },
                    )?;
                    Confirmation::Confirmed
                }
            });
        }
        Ok(answers)
    }

    /// writes each record merged with what's recorded for its path, including earlier entries
    /// of the batch, since a batch can name one path twice.
    fn merge_in<'p>(
        &self,
        records: impl IntoIterator<Item = (&'p StorePath, Facts)>,
    ) -> Result<(), StateError> {
        let records: Vec<(&StorePath, Facts)> = records.into_iter().collect();
        let mut recorded = self.facts(records.iter().map(|(path, _)| *path))?;
        for (path, new) in records {
            let merged = match recorded.get(path) {
                Some(old) => self.merge(path, *old, new)?,
                None => new,
            };
            self.upsert(path, merged)?;
            recorded.insert(path, merged);
        }
        Ok(())
    }

    fn upsert(&self, path: &StorePath, facts: Facts) -> Result<(), StateError> {
        self.connection
            .prepare_cached(
                "INSERT INTO outputs (path, provenance, nar_hash, redistributable)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (path) DO UPDATE SET
                     provenance = excluded.provenance,
                     redistributable = excluded.redistributable",
            )
            .and_then(|mut statement| {
                statement.execute(rusqlite::params![
                    path.base_name(),
                    facts.provenance,
                    facts.nar_hash.as_bytes().as_slice(),
                    facts.redistribution,
                ])
            })
            .map_err(self.fail("record provenance"))?;
        Ok(())
    }

    fn merge(&self, path: &StorePath, old: Facts, new: Facts) -> Result<Facts, StateError> {
        if old.nar_hash != new.nar_hash {
            return Err(StateError::Conflict {
                path: self.path.to_owned(),
                detail: format!(
                    "'{}' is recorded with NAR hash {} and can't be recorded again with {}",
                    path.base_name(),
                    old.nar_hash.to_hex(),
                    new.nar_hash.to_hex()
                ),
            });
        }
        Ok(Facts {
            provenance: either(old.provenance, new.provenance, Provenance::Built),
            nar_hash: old.nar_hash,
            redistribution: either(
                old.redistribution,
                new.redistribution,
                Redistribution::Forbidden,
            ),
        })
    }
}

/// `wins` if either side is it, else the old side, which is then the same as the new.
fn either<T: PartialEq>(old: T, new: T, wins: T) -> T {
    if old == wins || new == wins {
        wins
    } else {
        old
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    fn database() -> (tempfile::TempDir, Database) {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        (directory, database)
    }

    fn record(name: &str, provenance: Provenance, hash: u8) -> OutputRecord {
        OutputRecord {
            path: StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}"))
                .unwrap(),
            provenance,
            nar_hash: Sha256::from_bytes([hash; 32]),
            redistribution: Redistribution::Allowed,
        }
    }

    fn stored(database: &Database, record: &OutputRecord) -> Option<OutputRecord> {
        database
            .read(|read| read.outputs(std::slice::from_ref(&record.path)))
            .unwrap()
            .remove(&record.path)
    }

    #[test]
    fn a_record_moves_only_towards_built_and_forbidden() {
        let (_directory, database) = database();
        let asserted = record("a", Provenance::Asserted, 1);
        database
            .write(|write| write.record_outputs(std::slice::from_ref(&asserted)))
            .unwrap();
        let built = OutputRecord {
            provenance: Provenance::Built,
            ..asserted.clone()
        };
        database
            .write(|write| write.record_outputs(std::slice::from_ref(&built)))
            .unwrap();
        assert_eq!(stored(&database, &asserted), Some(built.clone()));

        // asserting a built output again, or recording it unmarked, changes nothing.
        let forbidden = OutputRecord {
            redistribution: Redistribution::Forbidden,
            ..asserted.clone()
        };
        database
            .write(|write| write.record_outputs(&[forbidden, asserted.clone()]))
            .unwrap();
        assert_eq!(
            stored(&database, &asserted),
            Some(OutputRecord {
                redistribution: Redistribution::Forbidden,
                ..built
            })
        );
    }

    // a conflict is an error, so the write it's in commits nothing: the database's own test owns
    // that rollback. this owns the refusal, and that the first record keeps its hash.
    #[test]
    fn a_second_nar_hash_is_refused() {
        let (_directory, database) = database();
        let first = record("a", Provenance::Asserted, 1);
        database
            .write(|write| write.record_outputs(std::slice::from_ref(&first)))
            .unwrap();
        let conflicting = record("a", Provenance::Built, 9);
        let error = database
            .write(|write| write.record_outputs(std::slice::from_ref(&conflicting)))
            .unwrap_err();
        assert!(matches!(error, StateError::Conflict { .. }), "{error}");
        assert_eq!(stored(&database, &first), Some(first));
    }

    #[test]
    fn confirming_turns_asserted_into_built_only_for_the_same_bytes() {
        let (_directory, database) = database();
        let matching = record("a", Provenance::Asserted, 1);
        let wrong = record("b", Provenance::Asserted, 2);
        let built = record("c", Provenance::Built, 3);
        let unrecorded = record("d", Provenance::Asserted, 4);
        database
            .write(|write| write.record_outputs(&[matching.clone(), wrong.clone(), built.clone()]))
            .unwrap();
        let answers = database
            .write(|write| {
                write.confirm(&[
                    (matching.path.clone(), matching.nar_hash),
                    (wrong.path.clone(), Sha256::from_bytes([7; 32])),
                    (built.path.clone(), built.nar_hash),
                    (unrecorded.path.clone(), unrecorded.nar_hash),
                ])
            })
            .unwrap();
        assert_eq!(
            answers,
            vec![
                Confirmation::Confirmed,
                Confirmation::Mismatch {
                    recorded: wrong.nar_hash
                },
                Confirmation::AlreadyBuilt,
                Confirmation::Unrecorded,
            ]
        );
        assert_eq!(
            stored(&database, &matching).unwrap().provenance,
            Provenance::Built
        );
        assert_eq!(stored(&database, &wrong), Some(wrong));
        assert_eq!(stored(&database, &unrecorded), None);
    }

    #[test]
    fn a_readdressed_path_carries_its_outputs_record() {
        let (_directory, database) = database();
        let output = OutputRecord {
            redistribution: Redistribution::Forbidden,
            ..record("out", Provenance::Asserted, 1)
        };
        let address = record("readdressed", Provenance::Built, 0).path;
        database
            .write(|write| {
                write.record_outputs(std::slice::from_ref(&output))?;
                write.carry(&[(output.path.clone(), address.clone())])
            })
            .unwrap();
        let carried = OutputRecord {
            path: address.clone(),
            ..output
        };
        assert_eq!(stored(&database, &carried), Some(carried.clone()));

        let missing = record("missing", Provenance::Built, 0).path;
        let error = database
            .write(|write| write.carry(&[(missing, address)]))
            .unwrap_err();
        assert!(matches!(error, StateError::Conflict { .. }), "{error}");
    }
}
