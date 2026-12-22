//! the action index: which content-addressed output each unit's derivation gave, whichever
//! executor ran it, and for a pair, which metadata output each codegen output's compile released.
//! how a build uses it is docs/architecture/roots-and-state.md, "Action index", and
//! docs/architecture/cutoff.md, "Pairs are reused whole". what lookups and the refresh cost is in
//! docs/architecture/scale.md.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use shikumi_derivation::StorePath;

use crate::database::{Read, Write};
use crate::{Binding, Origin, StateError};

impl Read<'_> {
    /// what vouches for the binding of each of `derivations`, for those the index has.
    pub fn origins<'p>(
        &self,
        derivations: impl IntoIterator<Item = &'p StorePath>,
    ) -> Result<HashMap<StorePath, Origin>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT origin FROM actions WHERE derivation = ?1")
            .map_err(self.fail("prepare an origin lookup"))?;
        let mut found = HashMap::new();
        for derivation in derivations {
            let origin = statement
                .query_row([derivation.base_name()], |row| row.get(0))
                .optional()
                .map_err(self.fail("look up a binding's origin"))?;
            if let Some(origin) = origin {
                found.insert(derivation.clone(), origin);
            }
        }
        Ok(found)
    }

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
    /// records each binding, replacing what an earlier build of its derivation recorded. so a unit
    /// whose output wasn't reproducible has the address its latest build gave. the one exception is
    /// a binding worth less than the one recorded, such as a seeded run's over a daemon's build,
    /// which never replaces it. what a binding is worth is its own origin, never its output's
    /// record: another action's build of the same bytes says nothing of this one.
    ///
    /// a derivation whose built output meets another built output is marked irreproducible, since
    /// two of its builds gave different bytes. an asserted output differing from a built one says
    /// nothing of the derivation, since a seeded run differs from a cold build by design.
    pub fn record_actions(&self, bindings: &[Binding]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Actions, |statements| {
            let mut rebuilt = statements.prepare(
                "prepare a rebuilt action lookup",
                "SELECT 1 FROM actions WHERE derivation = ?1 AND output != ?2 AND origin != ?3",
            )?;
            let mut gave = statements.prepare(
                "prepare an output's derivation",
                "INSERT INTO gave (output, derivation) VALUES (?2, ?1)
                     ON CONFLICT (output) DO NOTHING",
            )?;
            let mut statement = statements.prepare(
                "prepare an action entry",
                "INSERT INTO actions (derivation, output, origin) VALUES (?1, ?2, ?3)
                     ON CONFLICT (derivation) DO UPDATE
                         SET output = excluded.output, origin = excluded.origin
                     WHERE excluded.origin >= actions.origin",
            )?;
            for Binding {
                derivation,
                output,
                origin,
            } in bindings
            {
                let (derived, gives) = (derivation.base_name(), output.base_name());
                if *origin != Origin::Asserted
                    && rebuilt
                        .exists(rusqlite::params![derived, gives, Origin::Asserted])
                        .map_err(self.fail("look up a rebuilt action"))?
                {
                    self.mark_irreproducible(derivation, crate::Evidence::Rebuilt)?;
                }
                statement
                    .execute(rusqlite::params![derived, gives, origin])
                    .map_err(self.fail("record an action"))?;
                gave.execute([derived, gives])
                    .map_err(self.fail("record an output's derivation"))?;
            }
            Ok(())
        })
    }

    /// records, for each codegen output, the metadata output its compile released. a row is a
    /// fact about its codegen output, whose bytes hold that metadata, so one recorded again only
    /// says the same.
    pub fn record_partners(&self, pairs: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::Partners, |statements| {
            let mut statement = statements.prepare(
                "prepare a partner's entry",
                "INSERT INTO partners (codegen, metadata) VALUES (?1, ?2)
                     ON CONFLICT (codegen) DO UPDATE SET metadata = excluded.metadata",
            )?;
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
        self.writing(crate::durability::Kind::ForgetPartners, |statements| {
            let mut statement = statements.prepare(
                "prepare a partner's removal",
                "DELETE FROM partners WHERE codegen = ?1",
            )?;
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
        self.writing(crate::durability::Kind::ForgetActions, |statements| {
            let mut statement = statements.prepare(
                "prepare an action removal",
                "DELETE FROM actions WHERE derivation = ?1 AND output = ?2",
            )?;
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
    use shikumi_derivation::Sha256;

    use super::*;
    use crate::{
        Database, Evidence, Facts, OutputRecord, Provenance, Redistribution, Reproducibility,
    };

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    /// a database, and the build of `derivation` that gave `output`, vouched for by `origin`,
    /// recorded in it.
    struct World {
        _directory: tempfile::TempDir,
        database: Database,
    }

    impl World {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
            Self {
                _directory: directory,
                database,
            }
        }

        fn gave(&self, derivation: &str, output: &str, origin: Origin) {
            let binding = Binding {
                derivation: path(derivation),
                output: path(output),
                origin,
            };
            self.database
                .write(move |write| write.record_actions(&[binding]))
                .unwrap();
        }

        /// the output `derivation` is bound to, by name, and what vouches for it.
        fn bound(&self, derivation: &str) -> (String, Origin) {
            let derivation = path(derivation);
            let (outputs, origins) = self
                .database
                .read(|read| Ok((read.actions([&derivation])?, read.origins([&derivation])?)))
                .unwrap();
            (outputs[&derivation].name().to_owned(), origins[&derivation])
        }

        fn marked(&self, derivation: &str) -> bool {
            let derivation = path(derivation);
            self.database
                .read(|read| read.reproducibility([&derivation]))
                .unwrap()
                .get(&derivation)
                == Some(&Reproducibility::Irreproducible(Evidence::Rebuilt))
        }
    }

    // a binding is replaced by one worth as much or more, as the latest build's, and never by one
    // worth less, whichever output each names.
    #[test]
    fn a_binding_is_never_replaced_by_one_worth_less() {
        for (at, &earlier) in Origin::ALL.iter().enumerate() {
            for (later_at, &later) in Origin::ALL.iter().enumerate() {
                let world = World::new();
                world.gave("unit.drv", "first", earlier);
                world.gave("unit.drv", "second", later);
                let expected = if later_at >= at {
                    ("second".to_owned(), later)
                } else {
                    ("first".to_owned(), earlier)
                };
                assert_eq!(
                    world.bound("unit.drv"),
                    expected,
                    "{later:?} over {earlier:?}"
                );
            }
        }
    }

    // another action's build of the same bytes makes their record built and says nothing of this
    // action's binding. it stays asserted, so its own next run replaces it, and a daemon's build of
    // this action that gives other bytes is its first build, not a second that disagrees.
    #[test]
    fn a_built_record_on_the_same_bytes_leaves_an_asserted_binding_asserted() {
        let world = World::new();
        world
            .database
            .write(|write| {
                write.record_outputs(&[OutputRecord {
                    path: path("same"),
                    facts: Facts {
                        provenance: Provenance::Built,
                        nar_hash: Sha256::from_bytes([1; 32]),
                        redistribution: Redistribution::Allowed,
                        family: None,
                        home: crate::Home::Store,
                    },
                }])
            })
            .unwrap();
        world.gave("another.drv", "same", Origin::Unshown);
        world.gave("unit.drv", "same", Origin::Asserted);
        assert_eq!(world.bound("unit.drv").1, Origin::Asserted);
        world.gave("unit.drv", "later", Origin::Asserted);
        assert_eq!(
            world.bound("unit.drv"),
            ("later".to_owned(), Origin::Asserted),
            "an asserted binding took its output's record for its own"
        );
        world.gave("unit.drv", "same", Origin::Asserted);
        world.gave("unit.drv", "built", Origin::Unshown);
        assert!(
            !world.marked("unit.drv"),
            "one build of an action was counted as two that disagree"
        );
    }

    // a derivation two of whose builds gave different bytes is marked, and a later build that gives
    // the first bytes again leaves the mark. an asserted output meeting a built one marks nothing.
    #[test]
    fn two_built_outputs_of_one_derivation_mark_it_and_an_asserted_one_never_does() {
        let world = World::new();
        world.gave("clock.drv", "clock-1", Origin::Unshown);
        world.gave("clock.drv", "clock-1", Origin::Unshown);
        assert!(
            !world.marked("clock.drv"),
            "the same bytes twice were marked"
        );
        world.gave("clock.drv", "clock-2", Origin::Unshown);
        assert!(world.marked("clock.drv"));
        world.gave("clock.drv", "clock-1", Origin::Unshown);
        assert!(
            world.marked("clock.drv"),
            "a matching build cleared the mark"
        );
        world.gave("seeded.drv", "seeded", Origin::Asserted);
        world.gave("seeded.drv", "built", Origin::Unshown);
        world.gave("seeded.drv", "seeded", Origin::Asserted);
        assert!(!world.marked("seeded.drv"));
    }
}
