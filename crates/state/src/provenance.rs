//! provenance records. for every output Shikumi produces or reuses, a record says whether a
//! sandboxed derivation built it from its declared inputs or Shikumi asserted it some other way,
//! the NAR hash it had when it was recorded, and whether it may be redistributed. the push path
//! reads these before anything reaches a shared cache, so an output is recorded before it's
//! registered in the store. one that's valid but unrecorded is one the push path can't vouch for.
//!
//! a record also names the output's one home, the store or Shikumi's own cache, which holds what
//! the owned sandbox made without the daemon.

use std::collections::{BTreeSet, HashMap};

use rusqlite::OptionalExtension;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_contract::{Family, Provenance};
use shikumi_derivation::{Sha256, StorePath};

use crate::StateError;
use crate::database::{Read, Write};

/// whether an output may go to a public binary cache, such as a third-party jar whose licence
/// forbids redistribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redistribution {
    Allowed,
    Forbidden,
}

// the columns' encodings, which the schema's checks hold. `provenance` is 0 for built, and
// `redistributable` is 1 for allowed.

/// [`Provenance`] as its column holds it. the enum is the contract crate's, so its encoding lives
/// here, beside the schema that fixed it.
pub(crate) struct Column(pub(crate) Provenance);

impl ToSql for Column {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self.0 {
            Provenance::Built => 0,
            Provenance::Asserted => 1,
        }))
    }
}

impl FromSql for Column {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(Self(Provenance::Built)),
            1 => Ok(Self(Provenance::Asserted)),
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

/// where an output's bytes are kept, which decides what a build that finds it checks, a hold for
/// the store and a stat for the cache. a record's home is its last writer's, since an owned run
/// makes an output only when its old home couldn't give it, and a derivation's build or an
/// eviction puts it in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Home {
    /// the Nix store, which a derivation built it in, a substitution fetched it to, or an eviction
    /// put it in.
    Store,
    /// Shikumi's own cache, where the owned sandbox's outputs stay until something asks the store
    /// for them.
    Cache,
}

// the column's encoding, which the schema's check holds. `home` is 0 for the store.

impl ToSql for Home {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self {
            Self::Store => 0,
            Self::Cache => 1,
        }))
    }
}

impl FromSql for Home {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(Self::Store),
            1 => Ok(Self::Cache),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

/// an output's record, its path and what's recorded about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputRecord {
    pub path: StorePath,
    pub facts: Facts,
}

/// what's recorded about an output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub provenance: Provenance,
    pub nar_hash: Sha256,
    pub redistribution: Redistribution,
    /// the output family the output was produced in, as the action that produced it names it.
    /// none for a path no action produced, such as a source or a manifest.
    pub family: Option<Family>,
    pub home: Home,
}

impl Facts {
    /// whether bytes built in `family` can vouch for this output. built bytes confirm an asserted
    /// output only within its family. another family's flags could give the same bytes by chance
    /// and different ones the next time. this is the one place that rule is decided, for
    /// confirmation and for the merge of a built record into an asserted one.
    pub fn confirmable_by(&self, family: Option<&Family>) -> bool {
        self.family.as_ref() == family
    }
}

/// what confirming an output found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Confirmation {
    /// it was asserted, and the sandboxed build's bytes are the ones recorded, so it's built now.
    Confirmed,
    /// it was built already.
    AlreadyBuilt,
    /// the sandboxed build gave other bytes than the ones recorded, so the asserted output was
    /// wrong. the record stays asserted.
    Mismatch { recorded: Sha256 },
    /// the output was asserted in another output family, or in none, so a build in this one
    /// can't vouch for it whatever bytes it gave. the record stays asserted.
    OtherFamily { recorded: Option<Family> },
    /// nothing is recorded for the path.
    Unrecorded,
}

impl Read<'_> {
    /// what each of `paths` that's recorded in the store refers to there.
    pub fn store_references(
        &self,
        paths: &[StorePath],
    ) -> Result<HashMap<StorePath, BTreeSet<StorePath>>, StateError> {
        let sql = "SELECT refs FROM store_refs WHERE path = ?1";
        self.each("read a store path's references", sql, paths, |row| {
            row.get::<_, String>(0)
        })?
        .into_iter()
        .map(|(path, refs)| {
            let references = refs.lines().map(|name| self.names(&path, name));
            let references = references.collect::<Result<_, _>>()?;
            Ok((path, references))
        })
        .collect()
    }

    /// the records of whichever of `paths` have one. one indexed lookup per path, so the cost is
    /// linear in the batch and logarithmic in the table.
    pub fn outputs<'p>(
        &self,
        paths: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, OutputRecord>, StateError> {
        Ok(self
            .facts(paths)?
            .into_iter()
            .map(|(path, facts)| {
                (
                    path.clone(),
                    OutputRecord {
                        path: path.clone(),
                        facts,
                    },
                )
            })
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
                "SELECT provenance, nar_hash, redistributable, family, home FROM outputs
                 WHERE path = ?1",
            )
            .map_err(self.fail("prepare a provenance lookup"))?;
        let mut found = HashMap::new();
        for path in paths {
            let row = statement
                .query_row([path.base_name()], |row| {
                    Ok((
                        row.get::<_, Column>(0)?.0,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Redistribution>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Home>(4)?,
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
            if let Some((provenance, nar_hash, redistribution, family, home)) = row {
                let nar_hash =
                    Sha256::from_bytes(nar_hash.as_slice().try_into().map_err(|_| {
                        self.row(path, format!("has a {}-byte NAR hash", nar_hash.len()))
                    })?);
                let family = family
                    .map(Family::new)
                    .transpose()
                    .map_err(|error| self.row(path, format!("has {error}")))?;
                found.insert(
                    path,
                    Facts {
                        provenance,
                        nar_hash,
                        redistribution,
                        family,
                        home,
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
    /// records each output, merging with what's already recorded for it. built wins over asserted,
    /// within one output family ([`Facts::confirmable_by`]), and nothing makes a built output
    /// asserted again. a forbidden mark stays. a second NAR hash for one path is refused, and with
    /// it the whole batch, since a store path's bytes never change once it's valid.
    pub fn record_outputs(&self, records: &[OutputRecord]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Outputs, |_| {
            self.merge_in(
                records
                    .iter()
                    .map(|record| (&record.path, record.facts.clone())),
            )
        })
    }

    /// records each `to` with the provenance, NAR hash and mark of its `from`, as re-addressing
    /// does. a content-addressed path made from an asserted output's bytes is as asserted as they
    /// are. a `to` is made in the store, so that's its home, wherever its `from`'s is. the batch is
    /// refused when a `from` has no record, naming every one that hasn't.
    pub fn carry(&self, pairs: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Carry, |_| {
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
            self.merge_in(pairs.iter().map(|(from, to)| {
                let facts = Facts {
                    home: Home::Store,
                    ..recorded[from].clone()
                };
                (to, facts)
            }))
        })
    }

    /// confirms each asserted output against the NAR hash a sandboxed build of it in `family`
    /// gave, in input order. a match in the output's own family makes it built. a mismatch, or a
    /// build in another family, leaves it asserted for the caller to act on.
    pub fn confirm(
        &self,
        family: &Family,
        built: &[(StorePath, Sha256)],
    ) -> Result<Vec<Confirmation>, StateError> {
        self.writing(crate::durability::Kind::Confirm, |_| {
            let recorded = self.facts(built.iter().map(|(path, _)| path))?;
            let mut answers = Vec::with_capacity(built.len());
            for (path, nar_hash) in built {
                answers.push(match recorded.get(path) {
                    None => Confirmation::Unrecorded,
                    Some(facts)
                        if facts.provenance == Provenance::Asserted
                            && !facts.confirmable_by(Some(family)) =>
                    {
                        Confirmation::OtherFamily {
                            recorded: facts.family.clone(),
                        }
                    }
                    Some(facts) if facts.nar_hash != *nar_hash => Confirmation::Mismatch {
                        recorded: facts.nar_hash,
                    },
                    Some(facts) if facts.provenance == Provenance::Built => {
                        Confirmation::AlreadyBuilt
                    }
                    Some(facts) => {
                        // the same bytes in the same family, so the merge would come to this too.
                        self.upsert(
                            path,
                            &Facts {
                                provenance: Provenance::Built,
                                ..facts.clone()
                            },
                        )?;
                        Confirmation::Confirmed
                    }
                });
            }
            Ok(answers)
        })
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
            let merged = match recorded.remove(path) {
                Some(old) => self.merge(path, old, new)?,
                None => new,
            };
            self.upsert(path, &merged)?;
            recorded.insert(path, merged);
        }
        Ok(())
    }

    fn upsert(&self, path: &StorePath, facts: &Facts) -> Result<(), StateError> {
        self.connection
            .prepare_cached(
                "INSERT INTO outputs (path, provenance, nar_hash, redistributable, family, home)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (path) DO UPDATE SET
                     provenance = excluded.provenance,
                     redistributable = excluded.redistributable,
                     family = excluded.family,
                     home = excluded.home",
            )
            .and_then(|mut statement| {
                statement.execute(rusqlite::params![
                    path.base_name(),
                    Column(facts.provenance),
                    facts.nar_hash.as_bytes().as_slice(),
                    facts.redistribution,
                    facts.family.as_ref().map(Family::as_str),
                    facts.home,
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
        // built bytes vouch for an asserted record only within its family, the rule confirmation
        // keeps. across families the asserted record stands as it is.
        let (provenance, family) = match (old.provenance, new.provenance) {
            (Provenance::Built, _) => (Provenance::Built, old.family),
            (Provenance::Asserted, Provenance::Built)
                if old.confirmable_by(new.family.as_ref()) =>
            {
                (Provenance::Built, old.family)
            }
            (Provenance::Asserted, _) => (Provenance::Asserted, old.family),
        };
        Ok(Facts {
            provenance,
            nar_hash: old.nar_hash,
            redistribution: either(
                old.redistribution,
                new.redistribution,
                Redistribution::Forbidden,
            ),
            family,
            home: new.home,
        })
    }

    /// makes each path that's recorded store-homed, with what it refers to, as eviction does once
    /// the store holds an output the cache let go of. a path with no record is left alone.
    pub fn home_in_store(&self, paths: &[(StorePath, Vec<StorePath>)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Outputs, |statements| {
            let mut statement = statements.prepare(
                "prepare a home's change",
                "UPDATE outputs SET home = ?2 WHERE path = ?1",
            )?;
            for (path, _) in paths {
                statement
                    .execute(rusqlite::params![path.base_name(), Home::Store])
                    .map_err(self.fail("change an output's home"))?;
            }
            Ok(())
        })?;
        self.record_store_references(paths)
    }

    /// records what each path whose home is the store refers to, so a build that finds one there
    /// needs no daemon to say it. what a path in the cache refers to is its row's to say.
    pub fn record_store_references(
        &self,
        paths: &[(StorePath, Vec<StorePath>)],
    ) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Outputs, |statements| {
            let mut statement = statements.prepare(
                "prepare a store path's references",
                "INSERT INTO store_refs (path, refs) VALUES (?1, ?2)
                     ON CONFLICT (path) DO UPDATE SET refs = excluded.refs",
            )?;
            for (path, references) in paths {
                let names: Vec<&str> = references.iter().map(StorePath::base_name).collect();
                statement
                    .execute(rusqlite::params![path.base_name(), names.join("\n")])
                    .map_err(self.fail("record a store path's references"))?;
            }
            Ok(())
        })
    }

    /// records `record` in place of the one its path has, whose bytes the store collected before
    /// the derivation that gives the path built it again with other bytes. only that derivation's
    /// build may. nothing holds the old bytes any more, so its record vouches for nothing. a mark
    /// not to redistribute stays.
    pub fn record_rebuilt(&self, record: &OutputRecord) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Outputs, |statements| {
            let facts = &record.facts;
            statements
                .prepare(
                    "prepare a rebuilt output's record",
                    "UPDATE outputs SET provenance = ?2, nar_hash = ?3, family = ?4, home = ?5,
                         redistributable = min(redistributable, ?6)
                     WHERE path = ?1",
                )?
                .execute(rusqlite::params![
                    record.path.base_name(),
                    Column(facts.provenance),
                    facts.nar_hash.as_bytes().as_slice(),
                    facts.family.as_ref().map(Family::as_str),
                    facts.home,
                    facts.redistribution,
                ])
                .map_err(self.fail("record a rebuilt output"))?;
            Ok(())
        })
    }

    /// forgets the records of `paths`, every action row naming one, which derivation gave it and
    /// the partner row naming it as a codegen output. eviction does this with an output the cache
    /// let go of that the store doesn't hold, since nothing has its bytes any more.
    pub fn forget_outputs(&self, paths: &[StorePath]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Evict, |statements| {
            let mut records = statements.prepare(
                "prepare a record's removal",
                "DELETE FROM outputs WHERE path = ?1",
            )?;
            let mut actions = statements.prepare(
                "prepare an action's removal",
                "DELETE FROM actions WHERE output = ?1",
            )?;
            let mut gave = statements.prepare(
                "prepare an output's derivation's removal",
                "DELETE FROM gave WHERE output = ?1",
            )?;
            let mut references = statements.prepare(
                "prepare a store path's references' removal",
                "DELETE FROM store_refs WHERE path = ?1",
            )?;
            let mut partners = statements.prepare(
                "prepare a codegen output's partner's removal",
                "DELETE FROM partners WHERE codegen = ?1",
            )?;
            for path in paths {
                partners
                    .execute([path.base_name()])
                    .map_err(self.fail("forget a codegen output's partner"))?;
                records
                    .execute([path.base_name()])
                    .map_err(self.fail("forget an output's record"))?;
                actions
                    .execute([path.base_name()])
                    .map_err(self.fail("forget an output's actions"))?;
                gave.execute([path.base_name()])
                    .map_err(self.fail("forget an output's derivation"))?;
                references
                    .execute([path.base_name()])
                    .map_err(self.fail("forget a store path's references"))?;
            }
            Ok(())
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
            facts: Facts {
                provenance,
                nar_hash: Sha256::from_bytes([hash; 32]),
                redistribution: Redistribution::Allowed,
                family: None,
                home: Home::Store,
            },
        }
    }

    fn record_all(database: &Database, records: Vec<OutputRecord>) -> Result<(), StateError> {
        database.write(move |write| write.record_outputs(&records))
    }

    fn confirm_all(
        database: &Database,
        family: Family,
        compared: Vec<(StorePath, Sha256)>,
    ) -> Vec<Confirmation> {
        database
            .write(move |write| write.confirm(&family, &compared))
            .unwrap()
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
        record_all(&database, vec![asserted.clone()]).unwrap();
        let built = with(&asserted, |facts| facts.provenance = Provenance::Built);
        record_all(&database, vec![built.clone()]).unwrap();
        assert_eq!(stored(&database, &asserted), Some(built.clone()));

        // asserting a built output again, or recording it unmarked, changes nothing.
        let forbidden = with(&asserted, |facts| {
            facts.redistribution = Redistribution::Forbidden;
        });
        record_all(&database, vec![forbidden, asserted.clone()]).unwrap();
        assert_eq!(
            stored(&database, &asserted),
            Some(with(&built, |facts| {
                facts.redistribution = Redistribution::Forbidden;
            }))
        );
    }

    // a conflict is an error, so the write it's in commits nothing. the database's own test owns
    // that rollback. this owns the refusal, and that the first record keeps its hash.
    #[test]
    fn a_second_nar_hash_is_refused() {
        let (_directory, database) = database();
        let first = record("a", Provenance::Asserted, 1);
        record_all(&database, vec![first.clone()]).unwrap();
        let conflicting = record("a", Provenance::Built, 9);
        let error = record_all(&database, vec![conflicting]).unwrap_err();
        assert!(matches!(error, StateError::Conflict { .. }), "{error}");
        assert_eq!(stored(&database, &first), Some(first));
    }

    fn in_family(record: OutputRecord, name: &str) -> OutputRecord {
        with(&record, |facts| facts.family = Some(family(name)))
    }

    fn family(name: &str) -> Family {
        Family::new(name).unwrap()
    }

    /// `record` with its facts changed by `change`.
    fn with(record: &OutputRecord, change: impl FnOnce(&mut Facts)) -> OutputRecord {
        let mut changed = record.clone();
        change(&mut changed.facts);
        changed
    }

    #[test]
    fn confirming_turns_asserted_into_built_only_for_the_same_bytes() {
        let (_directory, database) = database();
        let matching = in_family(record("a", Provenance::Asserted, 1), "opt0");
        let wrong = in_family(record("b", Provenance::Asserted, 2), "opt0");
        let built = in_family(record("c", Provenance::Built, 3), "opt0");
        let unrecorded = record("d", Provenance::Asserted, 4);
        record_all(
            &database,
            vec![matching.clone(), wrong.clone(), built.clone()],
        )
        .unwrap();
        let answers = confirm_all(
            &database,
            family("opt0"),
            vec![
                (matching.path.clone(), matching.facts.nar_hash),
                (wrong.path.clone(), Sha256::from_bytes([7; 32])),
                (built.path.clone(), built.facts.nar_hash),
                (unrecorded.path.clone(), unrecorded.facts.nar_hash),
            ],
        );
        assert_eq!(
            answers,
            vec![
                Confirmation::Confirmed,
                Confirmation::Mismatch {
                    recorded: wrong.facts.nar_hash
                },
                Confirmation::AlreadyBuilt,
                Confirmation::Unrecorded,
            ]
        );
        assert_eq!(
            stored(&database, &matching).unwrap().facts.provenance,
            Provenance::Built
        );
        assert_eq!(stored(&database, &wrong), Some(wrong));
        assert_eq!(stored(&database, &unrecorded), None);
    }

    // a build in another output family never vouches for an asserted output, even with the
    // bytes it recorded. it doesn't by confirming it, nor by a record of the same path merging in.
    #[test]
    fn a_build_in_another_family_never_confirms() {
        let (_directory, database) = database();
        let asserted = in_family(record("a", Provenance::Asserted, 1), "opt0-incremental");
        record_all(&database, vec![asserted.clone()]).unwrap();
        let answers = confirm_all(
            &database,
            family("opt0"),
            vec![(asserted.path.clone(), asserted.facts.nar_hash)],
        );
        assert_eq!(
            answers,
            vec![Confirmation::OtherFamily {
                recorded: Some(family("opt0-incremental"))
            }]
        );
        let built_elsewhere = in_family(
            with(&asserted, |facts| facts.provenance = Provenance::Built),
            "opt0",
        );
        record_all(&database, vec![built_elsewhere]).unwrap();
        assert_eq!(stored(&database, &asserted), Some(asserted.clone()));

        let answers = confirm_all(
            &database,
            family("opt0-incremental"),
            vec![(asserted.path.clone(), asserted.facts.nar_hash)],
        );
        assert_eq!(answers, vec![Confirmation::Confirmed]);
    }

    #[test]
    fn a_readdressed_path_carries_its_outputs_record() {
        let (_directory, database) = database();
        let output = with(&record("out", Provenance::Asserted, 1), |facts| {
            facts.redistribution = Redistribution::Forbidden;
        });
        let address = record("readdressed", Provenance::Built, 0).path;
        database
            .write({
                let (output, address) = (output.clone(), address.clone());
                move |write| {
                    write.record_outputs(std::slice::from_ref(&output))?;
                    write.carry(&[(output.path.clone(), address)])
                }
            })
            .unwrap();
        let carried = OutputRecord {
            path: address.clone(),
            ..output
        };
        assert_eq!(stored(&database, &carried), Some(carried.clone()));

        let missing = record("missing", Provenance::Built, 0).path;
        let error = database
            .write(move |write| write.carry(&[(missing, address)]))
            .unwrap_err();
        assert!(matches!(error, StateError::Conflict { .. }), "{error}");
    }
}
