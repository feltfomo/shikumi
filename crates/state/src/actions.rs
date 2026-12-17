//! the action index: which content-addressed output each unit's derivation gave, whichever
//! executor ran it, and for a pair, which metadata output each codegen output's compile released.
//! how a build uses it is docs/architecture/roots-and-state.md, "Action index", and
//! docs/architecture/cutoff.md, "Pairs are reused whole". what lookups and the refresh cost is in
//! docs/architecture/scale.md.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use shikumi_derivation::StorePath;

use shikumi_contract::Provenance;

use crate::StateError;
use crate::database::{Read, Write};
use crate::provenance::Column;

impl Read<'_> {
    /// the output each of `derivations` gave, for those the index has.
    pub fn actions<'p>(
        &self,
        derivations: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, StorePath>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT output FROM actions WHERE derivation = ?1")
            .map_err(self.fail("prepare an action lookup"))?;
        let mut found = HashMap::new();
        for derivation in derivations {
            let output: Option<String> = statement
                .query_row([derivation.base_name()], |row| row.get(0))
                .optional()
                .map_err(self.fail("look up an action"))?;
            if let Some(output) = output {
                let output =
                    StorePath::from_base_name(&output).map_err(|error| StateError::Row {
                        path: self.path.to_owned(),
                        detail: format!(
                            "the action '{}' names '{output}': {error}",
                            derivation.base_name()
                        ),
                    })?;
                found.insert(derivation.clone(), output);
            }
        }
        Ok(found)
    }

    /// the derivation that gave each of `outputs`, for those recorded, whether or not the index
    /// still names the output.
    pub fn derivations_of<'p>(
        &self,
        outputs: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<Vec<(StorePath, StorePath)>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT derivation FROM gave WHERE output = ?1")
            .map_err(self.fail("prepare a derivation lookup"))?;
        let mut found = Vec::new();
        for output in outputs {
            let rows = statement
                .query_map([output.base_name()], |row| row.get::<_, String>(0))
                .map_err(self.fail("look up an output's derivations"))?;
            for row in rows {
                let name = row.map_err(self.fail("read an output's derivation"))?;
                let derivation =
                    StorePath::from_base_name(&name).map_err(|error| StateError::Row {
                        path: self.path.to_owned(),
                        detail: format!(
                            "the action '{name}' for '{}': {error}",
                            output.base_name()
                        ),
                    })?;
                found.push((output.clone(), derivation));
            }
        }
        Ok(found)
    }

    /// the metadata output each of `codegens`' compile released, for those recorded. it costs one
    /// indexed read per codegen output.
    pub fn partners<'p>(
        &self,
        codegens: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, StorePath>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT metadata FROM partners WHERE codegen = ?1")
            .map_err(self.fail("prepare a partner lookup"))?;
        let mut found = HashMap::new();
        for codegen in codegens {
            let metadata: Option<String> = statement
                .query_row([codegen.base_name()], |row| row.get(0))
                .optional()
                .map_err(self.fail("look up a partner"))?;
            if let Some(metadata) = metadata {
                let metadata =
                    StorePath::from_base_name(&metadata).map_err(|error| StateError::Row {
                        path: self.path.to_owned(),
                        detail: format!(
                            "the codegen output '{}' names '{metadata}': {error}",
                            codegen.base_name()
                        ),
                    })?;
                found.insert(codegen.clone(), metadata);
            }
        }
        Ok(found)
    }

    /// every derivation in the index with the output it gave, in derivation order.
    pub fn action_entries(&self) -> Result<Vec<(StorePath, StorePath)>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT derivation, output FROM actions ORDER BY derivation")
            .map_err(self.fail("prepare an action listing"))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(self.fail("list actions"))?;
        rows.map(|row| {
            let (derivation, output) = row.map_err(self.fail("read an action"))?;
            let parse = |name: &str| {
                StorePath::from_base_name(name).map_err(|error| StateError::Row {
                    path: self.path.to_owned(),
                    detail: format!("the action '{derivation}' names '{name}': {error}"),
                })
            };
            Ok((parse(&derivation)?, parse(&output)?))
        })
        .collect()
    }
}

impl Write<'_> {
    /// records the output each derivation gave, replacing what an earlier build recorded. so a
    /// unit whose output wasn't reproducible has the address its latest build gave. the one
    /// exception keeps the index on bytes a sandbox built. an output recorded as asserted, such as
    /// a seeded run's, never replaces one recorded as built. an output with no record yet replaces
    /// as any other does, since a derivation records its own address in the same transaction
    /// after this.
    ///
    /// a derivation whose built output meets another output that isn't asserted is marked
    /// irreproducible, since two of its builds gave different bytes. an asserted output differing
    /// from a built one says nothing of the derivation, since a seeded run differs from a cold
    /// build by design.
    pub fn record_actions(&self, entries: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Actions, || {
            let mut rebuilt = self
                .connection
                .prepare_cached(
                    "SELECT 1 FROM actions JOIN outputs ON outputs.path = actions.output
                     WHERE actions.derivation = ?1 AND actions.output != ?2
                         AND outputs.provenance = ?3
                         AND NOT EXISTS (SELECT 1 FROM outputs
                             WHERE outputs.path = ?2 AND outputs.provenance = ?4)",
                )
                .map_err(self.fail("prepare a rebuilt action lookup"))?;
            let mut gave = self
                .connection
                .prepare_cached(
                    "INSERT INTO gave (output, derivation) VALUES (?2, ?1)
                     ON CONFLICT (output) DO NOTHING",
                )
                .map_err(self.fail("prepare an output's derivation"))?;
            let mut statement = self
                .connection
                .prepare_cached(
                    "INSERT INTO actions (derivation, output) VALUES (?1, ?2)
                     ON CONFLICT (derivation) DO UPDATE SET output = excluded.output
                     WHERE NOT (
                         EXISTS (SELECT 1 FROM outputs
                             WHERE outputs.path = actions.output AND outputs.provenance = ?3)
                         AND EXISTS (SELECT 1 FROM outputs
                             WHERE outputs.path = excluded.output AND outputs.provenance = ?4)
                     )",
                )
                .map_err(self.fail("prepare an action entry"))?;
            let (built, asserted) = (Column(Provenance::Built), Column(Provenance::Asserted));
            for (derivation, output) in entries {
                let params =
                    rusqlite::params![derivation.base_name(), output.base_name(), built, asserted];
                if rebuilt
                    .exists(params)
                    .map_err(self.fail("look up a rebuilt action"))?
                {
                    self.mark_irreproducible(derivation, crate::Evidence::Rebuilt)?;
                }
                statement
                    .execute(params)
                    .map_err(self.fail("record an action"))?;
                gave.execute([derivation.base_name(), output.base_name()])
                    .map_err(self.fail("record an output's derivation"))?;
            }
            Ok(())
        })
    }

    /// records, for each codegen output, the metadata output its compile released. a row is a
    /// fact about its codegen output, whose bytes hold that metadata, so one recorded again only
    /// says the same.
    pub fn record_partners(&self, pairs: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Partners, || {
            let mut statement = self
                .connection
                .prepare_cached(
                    "INSERT INTO partners (codegen, metadata) VALUES (?1, ?2)
                     ON CONFLICT (codegen) DO UPDATE SET metadata = excluded.metadata",
                )
                .map_err(self.fail("prepare a partner's entry"))?;
            for (codegen, metadata) in pairs {
                statement
                    .execute([codegen.base_name(), metadata.base_name()])
                    .map_err(self.fail("record a partner"))?;
            }
            Ok(())
        })
    }

    /// forgets the partner each of `codegens` was recorded with, so its pair runs again as one
    /// before either is reused.
    pub fn forget_partners(&self, codegens: &[StorePath]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::ForgetPartners, || {
            let mut statement = self
                .connection
                .prepare_cached("DELETE FROM partners WHERE codegen = ?1")
                .map_err(self.fail("prepare a partner's removal"))?;
            for codegen in codegens {
                statement
                    .execute([codegen.base_name()])
                    .map_err(self.fail("forget a partner"))?;
            }
            Ok(())
        })
    }

    /// drops each entry, unless a build has since recorded a different output for its
    /// derivation. that one is newer than whatever found this entry stale.
    pub fn forget_actions(&self, entries: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::ForgetActions, || {
            let mut statement = self
                .connection
                .prepare_cached("DELETE FROM actions WHERE derivation = ?1 AND output = ?2")
                .map_err(self.fail("prepare an action removal"))?;
            for (derivation, output) in entries {
                statement
                    .execute([derivation.base_name(), output.base_name()])
                    .map_err(self.fail("forget an action"))?;
            }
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

    // an asserted output, such as a seeded run's, never takes a built output's place in the
    // index. it replaces an asserted one, as the latest build's does.
    #[test]
    fn an_asserted_output_never_replaces_a_built_one_in_the_index() {
        use crate::{Facts, OutputRecord, Provenance, Redistribution};
        use shikumi_derivation::Sha256;
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (drv, other) = (path("unit.drv"), path("other.drv"));
        let record = |name: &str, provenance| OutputRecord {
            path: path(name),
            facts: Facts {
                provenance,
                nar_hash: Sha256::from_bytes([1; 32]),
                redistribution: Redistribution::Allowed,
                family: None,
                home: crate::Home::Store,
            },
        };
        let records = vec![
            record("built", Provenance::Built),
            record("first", Provenance::Asserted),
            record("seeded", Provenance::Asserted),
        ];
        let entries = vec![(drv.clone(), path("built")), (other.clone(), path("first"))];
        database
            .write(move |write| {
                write.record_outputs(&records)?;
                write.record_actions(&entries)
            })
            .unwrap();
        let seeded = vec![
            (drv.clone(), path("seeded")),
            (other.clone(), path("seeded")),
        ];
        database
            .write(move |write| write.record_actions(&seeded))
            .unwrap();
        let found = database
            .read(|read| read.actions(&[drv.clone(), other.clone()]))
            .unwrap();
        assert_eq!(
            found,
            HashMap::from([(drv, path("built")), (other, path("seeded"))]),
            "a seeded output took a built one's place in the action index"
        );
    }

    // a derivation whose built output meets another built output in the index gave two builds
    // different bytes, and is marked, the new output recorded with no record yet as a derivation's
    // build does. a later build that gives the first bytes again leaves the mark. an asserted
    // output meeting a built one, as a seeded run's does and as a confirmation that found other
    // bytes then replaces, marks nothing. a seeded run differs from a cold build by design.
    #[test]
    fn two_built_outputs_of_one_derivation_mark_it_and_an_asserted_one_never_does() {
        use crate::{Evidence, Facts, OutputRecord, Provenance, Redistribution, Reproducibility};
        use shikumi_derivation::Sha256;
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (clock, seeded) = (path("clock.drv"), path("seeded.drv"));
        let record = |name: &str, provenance| OutputRecord {
            path: path(name),
            facts: Facts {
                provenance,
                nar_hash: Sha256::from_bytes([1; 32]),
                redistribution: Redistribution::Allowed,
                family: None,
                home: crate::Home::Store,
            },
        };
        let records = vec![
            record("clock-1", Provenance::Built),
            record("seeded-asserted", Provenance::Asserted),
        ];
        let (c, s) = (clock.clone(), seeded.clone());
        database
            .write(move |write| {
                write.record_outputs(&records)?;
                write.record_actions(&[(c, path("clock-1")), (s, path("seeded-asserted"))])
            })
            .unwrap();
        let (c, s) = (clock.clone(), seeded.clone());
        database
            .write(move |write| {
                write.record_actions(&[(c, path("clock-2")), (s, path("seeded-built"))])?;
                write.record_outputs(&[
                    record("clock-2", Provenance::Built),
                    record("seeded-built", Provenance::Built),
                ])
            })
            .unwrap();
        let c = clock.clone();
        database
            .write(move |write| {
                write.record_outputs(&[record("clock-1", Provenance::Built)])?;
                write.record_actions(&[(c, path("clock-1"))])
            })
            .unwrap();
        let (c, s) = (clock.clone(), seeded.clone());
        let found = database
            .read(move |read| read.reproducibility([&c, &s]))
            .unwrap();
        assert_eq!(
            found,
            HashMap::from([(clock, Reproducibility::Irreproducible(Evidence::Rebuilt))]),
            "the clock's two builds aren't marked, or the seeded unit is"
        );
    }

    #[test]
    fn an_action_finds_the_output_its_latest_build_gave() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let (drv, other) = (path("unit.drv"), path("other.drv"));
        for output in ["first", "second"] {
            let entry = (drv.clone(), path(output));
            database
                .write(move |write| write.record_actions(&[entry]))
                .unwrap();
        }
        let found = database
            .read(|read| read.actions(&[drv.clone(), other]))
            .unwrap();
        assert_eq!(found, HashMap::from([(drv, path("second"))]));
    }
}
