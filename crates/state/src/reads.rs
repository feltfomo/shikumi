//! the source-reads index, which holds per key what each run of a unit read of the source its
//! action exposes, in the backend's words, beside the output it gave. how a build uses it is in
//! docs/architecture/cutoff.md, under The source-reads index.

use std::collections::HashMap;

use rusqlite::params;
use shikumi_contract::Provenance;
use shikumi_derivation::{Sha256, StorePath};

use crate::StateError;
use crate::database::{Read, Write};
use crate::provenance::Column;

/// what one run read of its source, and the output it gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceReads {
    /// what the run read, in the backend's words, which the backend checks against the source.
    pub reads: String,
    pub output: StorePath,
}

/// how many sets of reads a key keeps, newest first. it's enough for a few branches' worth of one
/// unit's sources, since a key holds everything else the unit's action names.
const PER_KEY: i64 = 8;

/// how long a set of reads is kept after it was recorded, in milliseconds.
const KEPT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// what share of [`KEPT_MS`] a reused set may go unrefreshed. a set reused on every build is
/// written about once per share rather than every time, and never comes near its expiry.
const REFRESHED_PER_KEPT: i64 = 4;

/// a set of reads as the index holds it, with when it was last recorded or refreshed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub reads: SourceReads,
    recorded_ms: i64,
}

impl Recorded {
    /// whether a build that reuses the set at `now_ms` refreshes it, only once it's older than
    /// its share of the bound, so most builds that reuse it write nothing.
    pub fn due(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.recorded_ms) >= KEPT_MS / REFRESHED_PER_KEPT
    }
}

impl Read<'_> {
    /// every set of reads recorded for each of `keys`, newest first, for the keys that have any.
    pub fn source_reads<'k>(
        &self,
        keys: impl IntoIterator<Item = &'k Sha256>,
    ) -> Result<HashMap<Sha256, Vec<Recorded>>, StateError> {
        let mut statement = self
            .connection
            .prepare_cached(
                "SELECT reads, output, recorded_ms FROM source_reads WHERE key = ?1
                 ORDER BY recorded_ms DESC, output",
            )
            .map_err(self.fail("prepare a source-reads lookup"))?;
        let mut found = HashMap::new();
        for key in keys {
            let rows = statement
                .query_map([key.as_bytes().as_slice()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(self.fail("look up source reads"))?;
            let mut records = Vec::new();
            for row in rows {
                let (reads, output, recorded_ms) =
                    row.map_err(self.fail("read a source-reads row"))?;
                let output =
                    StorePath::from_base_name(&output).map_err(|error| StateError::Row {
                        path: self.path.to_owned(),
                        detail: format!("a source-reads row names '{output}': {error}"),
                    })?;
                records.push(Recorded {
                    reads: SourceReads { reads, output },
                    recorded_ms,
                });
            }
            if !records.is_empty() {
                found.insert(*key, records);
            }
        }
        Ok(found)
    }
}

impl Write<'_> {
    /// records each run's reads under its key at `now_ms`, replacing the output an earlier run
    /// with the same reads recorded, unless that one is built and this one asserted, as the
    /// action index keeps built bytes. then each key keeps only its newest sets, and sets older
    /// than the bound go.
    pub fn record_source_reads(
        &self,
        records: &[(Sha256, SourceReads)],
        now_ms: i64,
    ) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::SourceReads, || {
            let mut insert = self
                .connection
                .prepare_cached(
                    "INSERT INTO source_reads (key, digest, reads, output, recorded_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (key, digest) DO UPDATE
                         SET output = excluded.output, recorded_ms = excluded.recorded_ms
                     WHERE NOT (
                         EXISTS (SELECT 1 FROM outputs
                             WHERE outputs.path = source_reads.output AND outputs.provenance = ?6)
                         AND EXISTS (SELECT 1 FROM outputs
                             WHERE outputs.path = excluded.output AND outputs.provenance = ?7)
                     )",
                )
                .map_err(self.fail("prepare a source-reads record"))?;
            let mut trim = self
                .connection
                .prepare_cached(
                    "DELETE FROM source_reads WHERE key = ?1 AND digest NOT IN (
                         SELECT digest FROM source_reads WHERE key = ?1
                         ORDER BY recorded_ms DESC, digest LIMIT ?2)",
                )
                .map_err(self.fail("prepare a source-reads trim"))?;
            let (built, asserted) = (Column(Provenance::Built), Column(Provenance::Asserted));
            for (key, record) in records {
                let digest = Sha256::digest(record.reads.as_bytes());
                insert
                    .execute(params![
                        key.as_bytes().as_slice(),
                        digest.as_bytes().as_slice(),
                        record.reads,
                        record.output.base_name(),
                        now_ms,
                        built,
                        asserted,
                    ])
                    .map_err(self.fail("record source reads"))?;
                trim.execute(params![key.as_bytes().as_slice(), PER_KEY])
                    .map_err(self.fail("trim a key's source reads"))?;
            }
            self.connection
                .prepare_cached("DELETE FROM source_reads WHERE recorded_ms < ?1")
                .map_err(self.fail("prepare a source-reads expiry"))?
                .execute([now_ms.saturating_sub(KEPT_MS)])
                .map_err(self.fail("expire source reads"))?;
            Ok(())
        })
    }

    /// marks each key's rows that name `output` recorded at `now_ms`. a build reused that output
    /// through them, so they're as fresh as a run that recorded them now, and a unit reused this
    /// way is never built again only because its run was long ago.
    pub fn refresh_source_reads(
        &self,
        entries: &[(Sha256, StorePath)],
        now_ms: i64,
    ) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::RefreshSourceReads, || {
            let mut statement = self
                .connection
                .prepare_cached(
                    "UPDATE source_reads SET recorded_ms = MAX(recorded_ms, ?3)
                     WHERE key = ?1 AND output = ?2",
                )
                .map_err(self.fail("prepare a source-reads refresh"))?;
            for (key, output) in entries {
                statement
                    .execute(params![
                        key.as_bytes().as_slice(),
                        output.base_name(),
                        now_ms
                    ])
                    .map_err(self.fail("refresh source reads"))?;
            }
            Ok(())
        })
    }

    /// drops each key's rows that name `output`, which a build found the store no longer has.
    pub fn forget_source_reads(&self, entries: &[(Sha256, StorePath)]) -> Result<(), StateError> {
        self.writing(crate::durability::Kind::ForgetSourceReads, || {
            let mut statement = self
                .connection
                .prepare_cached("DELETE FROM source_reads WHERE key = ?1 AND output = ?2")
                .map_err(self.fail("prepare a source-reads removal"))?;
            for (key, output) in entries {
                statement
                    .execute(params![key.as_bytes().as_slice(), output.base_name()])
                    .map_err(self.fail("forget source reads"))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{Database, Facts, OutputRecord, Redistribution};

    use super::*;

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    fn record(reads: &str, output: &str) -> SourceReads {
        SourceReads {
            reads: reads.to_owned(),
            output: path(output),
        }
    }

    fn database() -> (tempfile::TempDir, Database) {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        (directory, database)
    }

    // the same reads recorded again take the newer output, other reads sit beside them newest
    // first, and a key keeps no more than its bound.
    #[test]
    fn a_key_keeps_its_newest_sets_of_reads() {
        let (_directory, database) = database();
        let key = Sha256::from_bytes([1; 32]);
        let mut written = Vec::new();
        for at in 0..10 {
            written.push((key, record(&format!("file\t{at}"), &format!("out-{at}"))));
        }
        written.push((key, record("file\t9", "again")));
        for (at, entry) in written.into_iter().enumerate() {
            database
                .write(move |write| write.record_source_reads(&[entry], at as i64))
                .unwrap();
        }
        let found = database.read(|read| read.source_reads(&[key])).unwrap();
        let outputs: Vec<String> = found[&key]
            .iter()
            .map(|record| record.reads.output.base_name().to_owned())
            .collect();
        assert_eq!(outputs.len(), PER_KEY as usize);
        assert!(outputs[0].ends_with("-again"), "{outputs:?}");
        assert!(outputs.last().unwrap().ends_with("-out-2"), "{outputs:?}");
    }

    // an asserted output, such as a seeded run's, never takes a built one's place for the same
    // reads, as in the action index.
    #[test]
    fn an_asserted_output_never_replaces_a_built_one_for_the_same_reads() {
        let (_directory, database) = database();
        let key = Sha256::from_bytes([2; 32]);
        let facts = |provenance| Facts {
            provenance,
            nar_hash: Sha256::from_bytes([1; 32]),
            redistribution: Redistribution::Allowed,
            family: None,
            home: crate::Home::Store,
        };
        let outputs = vec![
            OutputRecord {
                path: path("built"),
                facts: facts(Provenance::Built),
            },
            OutputRecord {
                path: path("seeded"),
                facts: facts(Provenance::Asserted),
            },
        ];
        database
            .write(move |write| {
                write.record_outputs(&outputs)?;
                write.record_source_reads(&[(key, record("file\ta", "built"))], 1)?;
                write.record_source_reads(&[(key, record("file\ta", "seeded"))], 2)
            })
            .unwrap();
        let found = database.read(|read| read.source_reads(&[key])).unwrap();
        let found: Vec<&SourceReads> = found[&key].iter().map(|record| &record.reads).collect();
        assert_eq!(found, vec![&record("file\ta", "built")]);
    }

    // a set a build reused is as fresh as one recorded then, so a unit reused through its reads
    // every day isn't built again once its run is older than the bound. a set nobody reused goes.
    #[test]
    fn a_reused_set_outlives_the_bound_its_run_alone_would_have() {
        let (_directory, database) = database();
        let (reused, idle) = (Sha256::from_bytes([5; 32]), Sha256::from_bytes([6; 32]));
        database
            .write(move |write| {
                write.record_source_reads(
                    &[
                        (reused, record("file\ta", "reused")),
                        (idle, record("file\ta", "idle")),
                    ],
                    0,
                )?;
                write.refresh_source_reads(&[(reused, path("reused"))], KEPT_MS - 1)?;
                write.record_source_reads(&[], KEPT_MS + 1)
            })
            .unwrap();
        let found = database
            .read(|read| read.source_reads(&[reused, idle]))
            .unwrap();
        assert_eq!(
            found.get(&reused).map(|records| sets(records)),
            Some(vec![record("file\ta", "reused")]),
            "a set reused within the bound expired with its run"
        );
        assert!(!found.contains_key(&idle));
    }

    #[test]
    fn old_sets_and_forgotten_outputs_go() {
        let (_directory, database) = database();
        let (old, kept) = (Sha256::from_bytes([3; 32]), Sha256::from_bytes([4; 32]));
        database
            .write(move |write| {
                write.record_source_reads(&[(old, record("file\ta", "old"))], 0)?;
                write.record_source_reads(
                    &[
                        (kept, record("file\tb", "kept")),
                        (kept, record("file\tc", "gone")),
                    ],
                    KEPT_MS + 1,
                )?;
                write.forget_source_reads(&[(kept, path("gone"))])
            })
            .unwrap();
        let found = database
            .read(|read| read.source_reads(&[old, kept]))
            .unwrap();
        assert!(!found.contains_key(&old));
        assert_eq!(sets(&found[&kept]), vec![record("file\tb", "kept")]);
    }

    // a set reused on every build is written once per share of the bound, not on every build. it
    // isn't due until it's that old, and a refresh makes it new again.
    #[test]
    fn a_reused_set_is_due_for_a_refresh_only_once_its_share_of_the_bound_has_passed() {
        let (_directory, database) = database();
        let key = Sha256::from_bytes([7; 32]);
        let share = KEPT_MS / REFRESHED_PER_KEPT;
        database
            .write(move |write| write.record_source_reads(&[(key, record("file\ta", "a"))], 0))
            .unwrap();
        let found = |database: &Database| {
            database
                .read(|read| read.source_reads(&[key]))
                .unwrap()
                .remove(&key)
                .unwrap()
                .remove(0)
        };
        let recorded = found(&database);
        assert!(!recorded.due(share - 1));
        assert!(recorded.due(share));
        database
            .write(move |write| write.refresh_source_reads(&[(key, path("a"))], share))
            .unwrap();
        assert!(
            !found(&database).due(share + 1),
            "a refreshed set was due again at once"
        );
    }

    fn sets(records: &[Recorded]) -> Vec<SourceReads> {
        records.iter().map(|record| record.reads.clone()).collect()
    }
}
