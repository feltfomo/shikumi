//! what losing each kind of write to a power cut costs, which decides whether its commit waits
//! for the disk. why a lost provenance record isn't safe, and what a lost miss costs, is in
//! docs/architecture/roots-and-state.md, under Durability.

/// the kinds of write the state database takes, each with what losing it to a power cut costs:
/// the one list below, from which the enum, [`Kind::ALL`] and [`Kind::durability`] are made, so
/// nothing restates it.
macro_rules! kinds {
    ($($(#[doc = $doc:literal])* $kind:ident => $durability:ident,)*) => {
        /// a kind of write the state database takes. every write method runs as one, through
        /// [`crate::Write::writing`], so a transaction's durability follows from what it did.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum Kind {
            $($(#[doc = $doc])* $kind,)*
        }

        impl Kind {
            /// every kind, in the list's order.
            #[cfg(test)]
            pub(crate) const ALL: &[Kind] = &[$(Kind::$kind,)*];

            /// what losing a write of this kind costs. a provenance record is never lossy: a path
            /// the push only reaches passes with no record, and a derivation built from an input
            /// with no record is recorded built, so a lost record lets an asserted output's bytes
            /// reach a shared cache. everything else is looked up again, or built again, when
            /// it's lost.
            pub(crate) const fn durability(self) -> Durability {
                match self {
                    $(Self::$kind => Durability::$durability,)*
                }
            }
        }
    };
}

kinds! {
    /// an output's provenance record.
    Outputs => Synchronous,
    /// a record carried to an output's content-addressed path.
    Carry => Synchronous,
    /// an asserted record a built output confirmed or refused.
    Confirm => Synchronous,
    /// the action index's entries.
    Actions => Lossy,
    /// a derivation's reproducibility: lost, a mark would let what it gave reach a shared cache,
    /// so it waits for the disk.
    Reproducibility => Synchronous,
    /// action index entries whose output the store lost.
    ForgetActions => Lossy,
    /// a run's source reads.
    SourceReads => Lossy,
    /// a reused run's source reads made fresh again.
    RefreshSourceReads => Lossy,
    /// source reads whose output the store lost.
    ForgetSourceReads => Lossy,
    /// a key's store snapshot.
    Snapshot => Lossy,
    /// a snapshot the store lost.
    ForgetSnapshot => Lossy,
    /// when warm paths were last used.
    TouchWarm => Lossy,
    /// warm paths unused past their bound.
    ExpireWarm => Lossy,
    /// warm paths the store lost.
    ForgetWarm => Lossy,
    /// an output's records forgotten, or its home changed to the store, by eviction: it changes
    /// provenance records, so it waits for the disk.
    Evict => Synchronous,
    /// where the cache holds a path, and its landing: lost, a record would name the cache as a
    /// home whose copy no row says where to find, or a front-tier copy the owner already removed,
    /// so it waits for the disk.
    Cached => Synchronous,
    /// the worktrees eviction reads: lost, a worktree registers again at its next build.
    Worktrees => Lossy,
}

/// whether a commit waits for the disk before its writers hear it committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Durability {
    /// a power cut may lose the commit; the database stays whole, and the loss costs a miss.
    Lossy,
    /// the commit is on the disk before anyone hears it committed.
    Synchronous,
}

#[cfg(test)]
mod tests {
    use shikumi_contract::{Family, Provenance};
    use shikumi_derivation::{Sha256, StorePath};

    use super::*;
    use crate::{
        Database, Facts, OutputRecord, Redistribution, Shareable, Snapshot, SourceReads,
        StateError, Write,
    };

    fn path(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-{name}")).unwrap()
    }

    fn family() -> Family {
        Family::new("dev").unwrap()
    }

    fn asserted(name: &str) -> OutputRecord {
        OutputRecord {
            path: path(name),
            facts: Facts {
                provenance: Provenance::Asserted,
                nar_hash: Sha256::from_bytes([1; 32]),
                redistribution: Redistribution::Allowed,
                family: Some(family()),
                home: crate::Home::Cache,
            },
        }
    }

    /// one write of `kind`, on a database that already holds an asserted output, `out`, with the
    /// reads of the run that gave it.
    fn sample(kind: Kind, write: &Write<'_>) -> Result<(), StateError> {
        let key = Sha256::from_bytes([2; 32]);
        let reads = SourceReads {
            reads: "file\ta".to_owned(),
            output: path("out"),
        };
        match kind {
            Kind::Outputs => write.record_outputs(&[asserted("new")]),
            Kind::Carry => write.carry(&[(path("out"), path("carried"))]),
            Kind::Confirm => write
                .confirm(&family(), &[(path("out"), Sha256::from_bytes([1; 32]))])
                .map(drop),
            Kind::Actions => write.record_actions(&[(path("drv"), path("out"))]),
            Kind::Reproducibility => {
                write.mark_irreproducible(&path("drv"), crate::Evidence::Rebuilt)
            }
            Kind::ForgetActions => write.forget_actions(&[(path("drv"), path("out"))]),
            Kind::SourceReads => write.record_source_reads(&[(key, reads)], 1),
            Kind::RefreshSourceReads => write.refresh_source_reads(&[(key, path("out"))], 2),
            Kind::ForgetSourceReads => write.forget_source_reads(&[(key, path("out"))]),
            Kind::Snapshot => write.record_snapshot(&Snapshot {
                key,
                path: path("snapshot"),
                reads: String::new(),
                shareable: Shareable::Local,
            }),
            Kind::ForgetSnapshot => write.forget_snapshot(&key, &path("snapshot")),
            Kind::TouchWarm => write.touch_warm(&[path("out")], 1),
            Kind::ExpireWarm => write.expire_warm(2).map(drop),
            Kind::ForgetWarm => write.forget_warm(&[path("out")]),
            Kind::Evict => write.forget_outputs(&[path("out")]),
            Kind::Cached => write.record_cached(&[crate::Cached {
                path: path("cached"),
                kind: crate::CachedKind::Output,
                nar_hash: Sha256::from_bytes([1; 32]),
                bytes: 1,
                references: Vec::new(),
                stats: crate::CopyStats::of(std::path::Path::new(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/Cargo.toml"
                )))
                .unwrap(),
                front: None,
            }]),
            Kind::Worktrees => write.register_worktree(std::path::Path::new("/w")),
        }
    }

    /// the provenance table, every column of every row quoted as SQL writes it.
    fn records(database: &Database) -> Vec<String> {
        database
            .read(|read| {
                let mut statement = read
                    .connection
                    .prepare("SELECT * FROM outputs ORDER BY path")
                    .unwrap();
                let columns = statement.column_count();
                let rows = statement
                    .query_map([], |row| {
                        (0..columns)
                            .map(|column| {
                                row.get::<_, rusqlite::types::Value>(column)
                                    .map(|value| format!("{value:?}"))
                            })
                            .collect::<Result<Vec<_>, _>>()
                            .map(|row| row.join(","))
                    })
                    .unwrap()
                    .map(Result::unwrap)
                    .collect();
                Ok(rows)
            })
            .unwrap()
    }

    // a commit that changed a provenance record has waited for the disk, whichever kind of write
    // made the change: the provenance table, not the list of kinds, says which writes carry one,
    // so a kind called lossy that writes a record fails here. a commit of lossy writes alone
    // doesn't wait, and one mixing both waits.
    #[test]
    fn a_commit_that_changes_a_provenance_record_waits_for_the_disk() {
        for &kind in Kind::ALL {
            let directory = tempfile::tempdir().unwrap();
            let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
            database
                .write(|write| {
                    write.record_outputs(&[asserted("out")])?;
                    write.record_source_reads(
                        &[(
                            Sha256::from_bytes([2; 32]),
                            SourceReads {
                                reads: "file\ta".to_owned(),
                                output: path("out"),
                            },
                        )],
                        1,
                    )
                })
                .unwrap();
            let before = records(&database);
            database.write(move |write| sample(kind, write)).unwrap();
            let changed = records(&database) != before;
            let durabilities = database.probe().durabilities.lock().unwrap().clone();
            let last = *durabilities.last().unwrap();
            if changed {
                assert_eq!(
                    last,
                    Durability::Synchronous,
                    "{kind:?} changed a provenance record in a commit that didn't wait"
                );
            }
            assert_eq!(last, kind.durability(), "{kind:?}");
        }
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        database
            .write(|write| {
                write.touch_warm(&[path("out")], 1)?;
                write.record_outputs(&[asserted("out")])
            })
            .unwrap();
        let durabilities = database.probe().durabilities.lock().unwrap();
        assert_eq!(*durabilities, [Durability::Synchronous]);
    }

    // a write that changes rows without declaring its kind, as a new write method that forgets to
    // would, costs its commit a wait for the disk: lossy is what a write declares, never what it
    // gets by saying nothing.
    #[test]
    fn a_write_that_declares_no_kind_waits_for_the_disk() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        database
            .write(|write| {
                write.touch_warm(&[path("declared")], 1)?;
                write
                    .connection
                    .execute(
                        "INSERT INTO warm (path, last_used_ms) VALUES (?1, 1)",
                        [path("undeclared").base_name()],
                    )
                    .map_err(write.fail("write without a kind"))?;
                Ok(())
            })
            .unwrap();
        let durabilities = database.probe().durabilities.lock().unwrap();
        assert_eq!(*durabilities, [Durability::Synchronous]);
    }
}
