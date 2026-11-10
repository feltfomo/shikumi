//! the action index: which content-addressed output each unit's derivation gave, whichever
//! executor ran it. a unit's derivation names its action exactly, so a build that finds its
//! derivation here has the output without running anything, once a hold says the store still has
//! it. the index is a hint, never a promise: the store collects what nothing roots, and the hold
//! is what decides. a row whose output the store has lost is retired by the warm manifest's
//! refresh; what lookups and the refresh cost is in docs/explanation/architecture.md, under Scale.

use std::collections::HashMap;

use rusqlite::OptionalExtension;
use shikumi_derivation::StorePath;

use crate::StateError;
use crate::database::{Read, Write};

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
    /// records the output each derivation gave, replacing what an earlier build recorded: a unit
    /// whose output wasn't reproducible has the address its latest build gave.
    pub fn record_actions(&self, entries: &[(StorePath, StorePath)]) -> Result<(), StateError> {
        let mut statement = self
            .connection
            .prepare_cached(
                "INSERT INTO actions (derivation, output) VALUES (?1, ?2)
                 ON CONFLICT (derivation) DO UPDATE SET output = excluded.output",
            )
            .map_err(self.fail("prepare an action entry"))?;
        for (derivation, output) in entries {
            statement
                .execute([derivation.base_name(), output.base_name()])
                .map_err(self.fail("record an action"))?;
        }
        Ok(())
    }

    /// drops each entry, unless a build has since recorded a different output for its
    /// derivation: that one is newer than whatever found this entry stale.
    pub fn forget_actions(&self, entries: &[(StorePath, StorePath)]) -> Result<(), StateError> {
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
    }
}

#[cfg(test)]
mod tests {
    use crate::Database;

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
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
