//! reproducibility records, which say of a derivation whether its builds give the same bytes. a
//! derivation is marked irreproducible once two of its sandboxed builds gave different outputs,
//! whether a later build met an earlier one in the action index or the build-twice check found
//! it. the push path never shares what a marked derivation gave or anything built on it. the mark
//! only ever goes one way. nothing clears it, a later build that matches included, since one
//! matching pair of builds says nothing about the next. a derivation the check found reproducible
//! is recorded too, so it isn't built a third time. a mark later found for it replaces that
//! record.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use shikumi_derivation::StorePath;

use crate::StateError;
use crate::database::{Read, Write};

/// what's known of a derivation's builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reproducibility {
    /// the build-twice check built it again and got the same bytes.
    Reproducible,
    /// two of its builds gave different bytes, found as `Evidence` says.
    Irreproducible(Evidence),
}

/// how a derivation was found to give different bytes from one build to the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// a build of it gave another output than the one the action index held from an earlier
    /// build.
    Rebuilt,
    /// the build-twice check built it again and the daemon found other bytes.
    Checked,
}

impl Evidence {
    /// what it says to a user, after "its output".
    pub fn says(self) -> &'static str {
        match self {
            Self::Rebuilt => "differed from an earlier build's",
            Self::Checked => "differed when the check built it twice",
        }
    }
}

/// the column a record is kept in: 0 reproducible, 1 marked by a rebuild, 2 marked by the check.
struct Column(Reproducibility);

impl ToSql for Column {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(match self.0 {
            Reproducibility::Reproducible => 0_i64,
            Reproducibility::Irreproducible(Evidence::Rebuilt) => 1,
            Reproducibility::Irreproducible(Evidence::Checked) => 2,
        }))
    }
}

impl FromSql for Column {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(Self(Reproducibility::Reproducible)),
            1 => Ok(Self(Reproducibility::Irreproducible(Evidence::Rebuilt))),
            2 => Ok(Self(Reproducibility::Irreproducible(Evidence::Checked))),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

impl Read<'_> {
    /// what's recorded for each of `derivations`, for those with a record.
    pub fn reproducibility<'p>(
        &self,
        derivations: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, Reproducibility>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT state FROM reproducibility WHERE derivation = ?1")
            .map_err(self.fail("prepare a reproducibility lookup"))?;
        let mut found = HashMap::new();
        for derivation in derivations {
            let state: Option<Column> = statement
                .query_row([derivation.base_name()], |row| row.get(0))
                .optional()
                .map_err(self.fail("look up a derivation's reproducibility"))?;
            if let Some(Column(state)) = state {
                found.insert(derivation.clone(), state);
            }
        }
        Ok(found)
    }
}

impl Write<'_> {
    /// marks `derivation` irreproducible. a derivation already marked keeps its first evidence.
    pub fn mark_irreproducible(
        &self,
        derivation: &StorePath,
        evidence: Evidence,
    ) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Reproducibility, || {
            self.connection
                .prepare_cached(
                    "INSERT INTO reproducibility (derivation, state) VALUES (?1, ?2)
                     ON CONFLICT (derivation) DO UPDATE SET state = excluded.state
                     WHERE reproducibility.state = 0",
                )
                .map_err(self.fail("prepare a reproducibility mark"))?
                .execute(rusqlite::params![
                    derivation.base_name(),
                    Column(Reproducibility::Irreproducible(evidence))
                ])
                .map_err(self.fail("mark a derivation irreproducible"))?;
            Ok(())
        })
    }

    /// records that the check found `derivation` reproducible, unless it's marked.
    pub fn record_reproducible(&self, derivation: &StorePath) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Reproducibility, || {
            self.connection
                .prepare_cached(
                    "INSERT INTO reproducibility (derivation, state) VALUES (?1, ?2)
                     ON CONFLICT (derivation) DO NOTHING",
                )
                .map_err(self.fail("prepare a reproducibility record"))?
                .execute(rusqlite::params![
                    derivation.base_name(),
                    Column(Reproducibility::Reproducible)
                ])
                .map_err(self.fail("record a derivation reproducible"))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    // the mark goes one way. a derivation the check later finds reproducible stays marked, a second
    // mark keeps the first evidence, and a mark replaces a reproducible record.
    #[test]
    fn a_mark_is_never_cleared_and_replaces_a_reproducible_record() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (marked, checked) = (path("marked.drv"), path("checked.drv"));
        let (m, c) = (marked.clone(), checked.clone());
        database
            .write(move |write| {
                write.mark_irreproducible(&m, Evidence::Rebuilt)?;
                write.record_reproducible(&m)?;
                write.mark_irreproducible(&m, Evidence::Checked)?;
                write.record_reproducible(&c)?;
                write.mark_irreproducible(&c, Evidence::Checked)
            })
            .unwrap();
        let (m, c) = (marked.clone(), checked.clone());
        let found = database
            .read(move |read| read.reproducibility([&m, &c, &path("unknown.drv")]))
            .unwrap();
        assert_eq!(
            found,
            HashMap::from([
                (marked, Reproducibility::Irreproducible(Evidence::Rebuilt)),
                (checked, Reproducibility::Irreproducible(Evidence::Checked)),
            ])
        );
    }
}
