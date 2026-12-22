//! what losing each kind of write to a power cut costs, which decides whether its commit waits
//! for the disk. why a lost provenance record isn't safe, and what a lost miss costs, is in
//! docs/architecture/roots-and-state.md, under Durability.

shikumi_closed::closed_set! {
    /// a kind of write the state database takes. every write method runs as one, through
    /// [`crate::Write::writing`], so a transaction's durability follows from what it did.
    pub enum Kind (durability: Durability) {
        /// an output's provenance record.
        Outputs => { durability: Durability::Synchronous },
        /// a record carried to an output's content-addressed path.
        Carry => { durability: Durability::Synchronous },
        /// an asserted record a built output confirmed or refused.
        Confirm => { durability: Durability::Synchronous },
        /// the action index's entries.
        Actions => { durability: Durability::Lossy },
        /// a derivation's reproducibility. a lost mark would let what it gave reach a shared cache,
        /// so it waits for the disk.
        Reproducibility => { durability: Durability::Synchronous },
        /// action index entries whose output the store lost.
        ForgetActions => { durability: Durability::Lossy },
        /// which metadata output each codegen output's compile released. lost, the pair runs once
        /// more and records it again.
        Partners => { durability: Durability::Lossy },
        /// partner rows forgotten. lost, a pair whose row came back runs as it would have.
        ForgetPartners => { durability: Durability::Lossy },
        /// a run's source reads.
        SourceReads => { durability: Durability::Lossy },
        /// a reused run's source reads made fresh again.
        RefreshSourceReads => { durability: Durability::Lossy },
        /// source reads whose output the store lost.
        ForgetSourceReads => { durability: Durability::Lossy },
        /// a slot's kept session, or its use. lost, the slot's session doesn't hold to the record
        /// before it, and is a miss.
        Session => { durability: Durability::Lossy },
        /// a kept session gone from its slot.
        ForgetSession => { durability: Durability::Lossy },
        /// when outputs were last used.
        TouchWarm => { durability: Durability::Lossy },
        /// outputs' last uses forgotten.
        ForgetWarm => { durability: Durability::Lossy },
        /// an output's records forgotten, or its home changed to the store, by eviction. it changes
        /// provenance records, so it waits for the disk.
        Evict => { durability: Durability::Synchronous },
        /// where the cache holds a path, and its landing. lost, a record would name the cache as
        /// a home whose copy no row says where to find, or a front-tier copy the owner already
        /// removed, so it waits for the disk.
        Cached => { durability: Durability::Synchronous },
        /// a path about to be added to the store. the store keeps the path through a power cut, so
        /// a row lost to one would leave a path nothing frees, and it waits for the disk.
        StorePaths => { durability: Durability::Synchronous },
        /// the worktrees eviction reads. lost, a worktree registers again at its next build.
        Worktrees => { durability: Durability::Lossy },
    }
}

/// whether a commit waits for the disk before its writers hear it committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Durability {
    /// a power cut may lose the commit. the database stays whole, and the loss costs a miss.
    Lossy,
    /// the commit is on the disk before anyone hears it committed.
    Synchronous,
}

#[cfg(test)]
mod tests {
    use shikumi_contract::{Family, Provenance};
    use shikumi_derivation::{Sha256, StorePath};

    use super::*;
    use crate::{Database, Facts, OutputRecord, Redistribution, SourceReads, StateError, Write};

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
            Kind::Actions => write.record_actions(&[crate::Binding {
                derivation: path("drv"),
                output: path("out"),
                origin: crate::Origin::Asserted,
            }]),
            Kind::Reproducibility => {
                write.mark_irreproducible(&path("drv"), crate::Evidence::Rebuilt)
            }
            Kind::ForgetActions => write.forget_actions(&[(path("drv"), path("out"))]),
            Kind::Partners => write.record_partners(&[(path("code"), path("meta"))]),
            Kind::ForgetPartners => write.forget_partners(&[path("code")]),
            Kind::SourceReads => write.record_source_reads(&[(key, reads)], 1),
            Kind::RefreshSourceReads => write.refresh_source_reads(&[(key, path("out"))], 2),
            Kind::ForgetSourceReads => write.forget_source_reads(&[(key, path("out"))]),
            Kind::Session => write.keep_session(&crate::KeptSession {
                key,
                sessions: std::path::PathBuf::from("/sessions"),
                worktree: std::path::PathBuf::from("/roots"),
                kept_ms: 1,
                record: Vec::new(),
            }),
            Kind::ForgetSession => write.forget_session(std::path::Path::new("/sessions"), &key),
            Kind::TouchWarm => write.touch_warm(&[path("out")], 1),
            Kind::ForgetWarm => write.forget_warm(&[path("out")]),
            Kind::Evict => write.forget_outputs(&[path("out")]),
            // the cache's rows are written by the cache's own crate, so these two write a row of
            // their tables as another crate does.
            Kind::Cached => write.writing(kind, |statements| {
                statements
                    .prepare(
                        "prepare a cache row",
                        "INSERT INTO cached (path, kind, nar_hash, bytes, refs, stats, front)
                         VALUES (?1, 0, ?2, 1, '', '{}', NULL)",
                    )?
                    .execute(rusqlite::params![
                        path("cached").base_name(),
                        [1u8; 32].as_slice()
                    ])
                    .map(drop)
                    .map_err(write.fail("record a cache row"))
            }),
            Kind::StorePaths => write.writing(kind, |statements| {
                statements
                    .prepare(
                        "prepare a store path's record",
                        "INSERT INTO store_paths (path, adder) VALUES (?1, 0)",
                    )?
                    .execute([path("added").base_name()])
                    .map(drop)
                    .map_err(write.fail("record a store path"))
            }),
            Kind::Worktrees => write.writing(kind, |statements| {
                statements
                    .prepare(
                        "prepare a worktree",
                        "INSERT INTO worktrees (roots) VALUES ('/w')",
                    )?
                    .execute([])
                    .map(drop)
                    .map_err(write.fail("register a worktree"))
            }),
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
    // made the change. the provenance table, not the list of kinds, says which writes carry one,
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

    // a durable write whose WAL sync is held for 50 ms. the sync is timed apart from the commit,
    // so a slow disk shows as the sync and the commit stays SQLite's own. the held sleep is in the
    // sync's part, which starts once the commit's has ended, so none of it is the commit's.
    #[test]
    fn a_durable_commit_s_sync_is_timed_apart_from_the_commit() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
        let held = 50_000_000;
        database
            .probe()
            .sync_delay_ns
            .store(held, std::sync::atomic::Ordering::SeqCst);
        let (_, times) = database
            .write_timed(|write| write.record_outputs(&[asserted("out")]))
            .unwrap();
        let length = |(from, to): (u64, u64)| to.saturating_sub(from);
        assert!(
            length(times.sync) >= held && times.commit.1 <= times.sync.0,
            "the WAL's sync wasn't its own part, after the commit: {times:?}"
        );
    }

    /// commits from `database` until its WAL is past SQLite's own checkpoint threshold, each
    /// growing it, then gives the pages it reached. it fails with what showed a commit
    /// checkpointing, the database file at `file` grown past its size before them, or a commit
    /// that didn't grow the WAL. a committer with SQLite's checkpoint on copies the WAL into the
    /// file at the commit that crosses the threshold.
    fn past_the_threshold(database: &Database, file: &std::path::Path) -> Result<u32, String> {
        let size = || std::fs::metadata(file).unwrap().len();
        // the WAL's frames from its file. it's a 32-byte header, then each frame a 24-byte header
        // and a page (sqlite.org/fileformat.html, "WAL File Format"), the pages SQLite's default
        // 4096.
        let frames = || {
            let mut wal = file.as_os_str().to_owned();
            wal.push("-wal");
            let length = std::fs::metadata(&wal).map_or(0, |wal| wal.len());
            u32::try_from(length.saturating_sub(32) / (4096 + 24)).unwrap()
        };
        let before = size();
        let mut pages = 0;
        let mut batch = 0;
        while pages <= crate::commit::AUTOCHECKPOINT_DEFAULT {
            batch += 1;
            let outputs: Vec<OutputRecord> = (0..200)
                .map(|n| asserted(&format!("out{batch}-{n}")))
                .collect();
            let (_, times) = database
                .write_timed(move |write| write.record_outputs(&outputs))
                .unwrap();
            // the committer's watching hook says the WAL's size. one that SQLite's own hook
            // replaced says nothing, and the file does.
            let now = times.wal_pages.unwrap_or_else(frames);
            if now <= pages {
                return Err(format!(
                    "write {batch} left the WAL at {now} pages after {pages}"
                ));
            }
            pages = now;
            if size() != before {
                return Err(format!(
                    "write {batch} grew the database file from {before} to {} bytes",
                    size()
                ));
            }
        }
        Ok(pages)
    }

    // a checkpoint held open keeps no commit waiting, and the commit checkpoints nothing itself.
    // commits made while the checkpointer's checkpoint is held, past SQLite's own threshold,
    // return with the checkpoint still held and the database file as it was. the hold lasts until
    // the commits have returned, so the order is forced, whatever their own time.
    #[test]
    fn a_commit_returns_while_a_checkpoint_is_held_open() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        let database = Database::open(&file).unwrap();
        database
            .write(|write| write.record_outputs(&[asserted("first")]))
            .unwrap();
        let probe = database.probe();
        probe
            .checkpoint_hold
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .armed = true;
        let checkpointing = {
            let database = database.clone();
            std::thread::spawn(move || database.checkpoint().unwrap())
        };
        probe.checkpoint_holding();
        let past = past_the_threshold(&database, &file);
        let held_through_the_commits = !checkpointing.is_finished();
        probe.release_checkpoint();
        checkpointing.join().unwrap();
        past.unwrap();
        assert!(
            held_through_the_commits,
            "the held checkpoint ended before the commits returned"
        );
    }

    // either check above fails on a committer that keeps SQLite's own checkpoint, so neither
    // passes because its commits never reached the threshold.
    #[test]
    fn a_committer_that_checkpoints_fails_the_checks() {
        crate::commit::CHECKPOINTS_BACK.with(|back| back.set(true));
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        let database = Database::open(&file).unwrap();
        let past = past_the_threshold(&database, &file);
        crate::commit::CHECKPOINTS_BACK.with(|back| back.set(false));
        let error = past.expect_err("a committer with SQLite's checkpoint on passed the check");
        assert!(error.contains("grew the database file"), "{error}");
    }

    // commits never checkpoint, however far the WAL grows. past SQLite's own threshold they leave
    // the database file as it was, each growing the WAL, and the checkpointer's passive
    // checkpoint, with no reader holding a snapshot, then copies every frame into the file.
    #[test]
    fn only_the_checkpointer_copies_the_wal_into_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        let database = Database::open(&file).unwrap();
        let size = || std::fs::metadata(&file).unwrap().len();
        let before = size();
        let pages = past_the_threshold(&database, &file).unwrap();
        let checkpointed = database.checkpoint().unwrap();
        assert!(
            checkpointed.wal_frames >= u64::from(pages)
                && checkpointed.copied == checkpointed.wal_frames,
            "{checkpointed:?} after the WAL reached {pages} pages"
        );
        assert!(
            size() > before,
            "the checkpoint copied nothing into the file"
        );
    }

    // the last connection to close leaves the WAL as it was. a build drops its database as it
    // ends, and a close that checkpointed would copy the whole WAL into the file inside that drop,
    // which the build awaits. the file keeps its size and the WAL its frames, for the owner's
    // checkpointer.
    #[test]
    fn closing_the_last_connection_checkpoints_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("state.sqlite");
        let wal = directory.path().join("state.sqlite-wal");
        let database = Database::open(&file).unwrap();
        let before = std::fs::metadata(&file).unwrap().len();
        database
            .write(|write| write.record_outputs(&[asserted("out")]))
            .unwrap();
        let frames = std::fs::metadata(&wal).unwrap().len();
        drop(database);
        assert_eq!(
            std::fs::metadata(&file).unwrap().len(),
            before,
            "closing the last connection copied the WAL into the database file"
        );
        let after = std::fs::metadata(&wal).map(|wal| wal.len());
        assert!(
            after
                .as_ref()
                .is_ok_and(|after| *after >= frames && *after > 0),
            "closing the last connection emptied the WAL, of {frames} bytes: {after:?}"
        );
    }

    // a write that changes rows without declaring its kind, as a new write method that forgets to
    // would, costs its commit a wait for the disk. lossy is what a write declares, never what it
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
