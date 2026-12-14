//! `bar publishes`: what each timed Shikumi build of a bar's job and its worktree's owners
//! published of their sessions. each snapshot is counted by the seed its run started from and by
//! who wrote it, the build or an owner, with the time it spent writing and syncing its file, and
//! each landing with its names' sync and its commit. it reads the publish and landing lines a
//! kept trace carries from 13.9 on; a build whose traces are older is said to say nothing, never
//! counted as publishing none.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Interval, Line, Publisher, Seed};

use crate::record::{Record, Scenario};

/// the publishes of one seed's runs by one publisher.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Published {
    pub snapshots: u64,
    pub bytes: u64,
    /// the publishes' writes and syncs, summed: a lane's publishes run side by side, so a sum is
    /// the work, not the wall.
    pub write_ns: u64,
    pub sync_ns: u64,
}

/// one publisher's landings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Landed {
    pub batches: u64,
    pub snapshots: u64,
    pub names_sync_ns: u64,
    pub commit_ns: u64,
}

/// what one timed build and its owners published, as their traces say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub row: Scenario,
    pub candidate: String,
    pub round: u32,
    /// none where a trace of the build's is from before 13.9, which says nothing of them.
    pub said: Option<Said>,
}

/// what a build's traces said of its publishes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Said {
    pub published: BTreeMap<(Publisher, Seed), Published>,
    pub landed: BTreeMap<Publisher, Landed>,
}

fn span_ns(interval: &Interval) -> u64 {
    interval.end_ns.saturating_sub(interval.start_ns)
}

impl Said {
    /// adds what one trace's `lines` say.
    fn of(&mut self, lines: &[Line]) {
        for line in lines {
            match line {
                Line::Publish(publish) => {
                    let cell = self
                        .published
                        .entry((publish.by, publish.seed))
                        .or_default();
                    cell.snapshots += 1;
                    cell.bytes += publish.bytes;
                    cell.write_ns += span_ns(&publish.write);
                    cell.sync_ns += span_ns(&publish.sync);
                }
                Line::Landing(landing) => {
                    let cell = self.landed.entry(landing.by).or_default();
                    cell.batches += 1;
                    cell.snapshots += u64::from(landing.snapshots);
                    cell.names_sync_ns += landing.names_sync.as_ref().map_or(0, span_ns);
                    cell.commit_ns += span_ns(&landing.commit);
                }
                _ => {}
            }
        }
    }
}

/// what the traces at `paths`, a build's and its owners', say of its publishes; none where one
/// of them is from before 13.9.
fn said_by(paths: &[&Path]) -> Result<Option<Said>, String> {
    let mut said = Said::default();
    for path in paths {
        let (version, lines) = crate::traces::read_file(path)?;
        if !version.says_publishes() {
            return Ok(None);
        }
        said.of(&lines);
    }
    Ok(Some(said))
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, with its owners'
/// traces beside it, in `records`' order, read on the pool.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    let read: Vec<Option<Build>> = records
        .par_iter()
        .map(|record| {
            let Some(kept) = crate::traces::kept(record, traces)? else {
                return Ok(None);
            };
            let owners: Vec<std::path::PathBuf> = [
                shikumi_rust::OwnerTrace::Started,
                shikumi_rust::OwnerTrace::Waited,
            ]
            .into_iter()
            .map(|which| which.of(&kept.path))
            .filter(|owner| owner.exists())
            .collect();
            let paths: Vec<&Path> = std::iter::once(kept.path.as_path())
                .chain(owners.iter().map(std::path::PathBuf::as_path))
                .collect();
            Ok(Some(Build {
                row: record.scenario(),
                candidate: kept.candidate,
                round: record.iteration(),
                said: said_by(&paths)?,
            }))
        })
        .collect::<Result<_, String>>()?;
    Ok(read.into_iter().flatten().collect())
}

/// each build's publishes by publisher and seed, then its landings, as tables.
pub fn render(builds: &[Build]) -> String {
    use crate::table::{Align, Table, seconds};
    let mut out = String::new();
    let mib = |bytes: u64| format!("{:.1}", bytes as f64 / f64::from(1 << 20));
    for build in builds {
        let _ = writeln!(
            out,
            "\nround {} {} {}",
            build.round,
            build.row.name(),
            build.candidate
        );
        let Some(said) = &build.said else {
            out.push_str("its traces are from before 13.9, which say nothing of publishes\n");
            continue;
        };
        if said.published.is_empty() && said.landed.is_empty() {
            out.push_str("it and its owners published nothing\n");
            continue;
        }
        let mut table = Table::new(&[
            ("by", Align::Left),
            ("seed", Align::Left),
            ("snapshots", Align::Right),
            ("MiB", Align::Right),
            ("write s", Align::Right),
            ("sync s", Align::Right),
        ]);
        for ((by, seed), cell) in &said.published {
            table.row(vec![
                by.to_string(),
                seed.to_string(),
                cell.snapshots.to_string(),
                mib(cell.bytes),
                seconds(cell.write_ns),
                seconds(cell.sync_ns),
            ]);
        }
        out.push_str(&table.render());
        let mut table = Table::new(&[
            ("by", Align::Left),
            ("landings", Align::Right),
            ("snapshots", Align::Right),
            ("names sync s", Align::Right),
            ("commit s", Align::Right),
        ]);
        for (by, landed) in &said.landed {
            table.row(vec![
                by.to_string(),
                landed.batches.to_string(),
                landed.snapshots.to_string(),
                seconds(landed.names_sync_ns),
                seconds(landed.commit_ns),
            ]);
        }
        out.push_str(&table.render());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a trace at version `minor` of the trace's major, with `lines` after its header.
    fn trace(minor: u32, lines: &[String]) -> String {
        let mut text = format!(
            r#"{{"kind":"header","schema_version":{{"major":13,"minor":{minor}}},"started_at_unix_ms":1,"started_at_monotonic_ns":1}}"#
        );
        for line in lines {
            text.push('\n');
            text.push_str(line);
        }
        text.push('\n');
        text
    }

    fn publish(unit: &str, seed: &str, by: &str, bytes: u64, write: u64, sync: u64) -> String {
        format!(
            r#"{{"kind":"publish","unit":"{unit}","seed":"{seed}","by":"{by}","bytes":{bytes},"write":{{"start_ns":0,"end_ns":{write}}},"sync":{{"start_ns":{write},"end_ns":{}}}}}"#,
            write + sync
        )
    }

    fn landing(by: &str, snapshots: u32, names: Option<u64>, commit: u64) -> String {
        let names = names.map_or("null".to_owned(), |ns| {
            format!(r#"{{"start_ns":0,"end_ns":{ns}}}"#)
        });
        format!(
            r#"{{"kind":"landing","by":"{by}","snapshots":{snapshots},"names_sync":{names},"commit":{{"start_ns":0,"end_ns":{commit}}}}}"#
        )
    }

    // a build's and its owner's traces add up by publisher and seed, each publish's write and
    // sync apart, and each landing's names' sync and commit apart, a landing that named nothing
    // included; a trace older than 13.9 makes the build say nothing rather than none.
    #[test]
    fn publishes_add_up_by_publisher_and_seed_and_older_traces_say_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let build = directory.path().join("build.jsonl");
        let owner = directory.path().join("build.jsonl.ingest");
        std::fs::write(
            &build,
            trace(
                9,
                &[
                    publish("a-codegen", "empty", "build", 100, 10, 20),
                    publish("b-codegen", "empty", "build", 50, 5, 7),
                    landing("build", 1, Some(3), 4),
                    landing("build", 1, None, 6),
                ],
            ),
        )
        .unwrap();
        std::fs::write(
            &owner,
            trace(
                9,
                &[
                    publish("c-codegen", "own-copy", "owner", 300, 30, 40),
                    publish("d-codegen", "snapshot", "owner", 200, 20, 60),
                    landing("owner", 2, Some(8), 9),
                ],
            ),
        )
        .unwrap();
        let said = said_by(&[&build, &owner]).unwrap().unwrap();
        assert_eq!(
            said.published,
            BTreeMap::from([
                (
                    (Publisher::Build, Seed::Empty),
                    Published {
                        snapshots: 2,
                        bytes: 150,
                        write_ns: 15,
                        sync_ns: 27
                    }
                ),
                (
                    (Publisher::Owner, Seed::OwnCopy),
                    Published {
                        snapshots: 1,
                        bytes: 300,
                        write_ns: 30,
                        sync_ns: 40
                    }
                ),
                (
                    (Publisher::Owner, Seed::Snapshot),
                    Published {
                        snapshots: 1,
                        bytes: 200,
                        write_ns: 20,
                        sync_ns: 60
                    }
                ),
            ])
        );
        assert_eq!(
            said.landed,
            BTreeMap::from([
                (
                    Publisher::Build,
                    Landed {
                        batches: 2,
                        snapshots: 2,
                        names_sync_ns: 3,
                        commit_ns: 10
                    }
                ),
                (
                    Publisher::Owner,
                    Landed {
                        batches: 1,
                        snapshots: 2,
                        names_sync_ns: 8,
                        commit_ns: 9
                    }
                ),
            ])
        );
        let older = directory.path().join("older.jsonl");
        std::fs::write(&older, trace(8, &[])).unwrap();
        assert_eq!(said_by(&[&build, &older]).unwrap(), None);
        let rendered = render(&[Build {
            row: Scenario::Cold,
            candidate: "built".to_owned(),
            round: 0,
            said: None,
        }]);
        assert!(rendered.contains("before 13.9"), "{rendered}");
    }
}
