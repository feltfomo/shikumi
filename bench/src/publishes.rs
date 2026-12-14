//! `bar publishes`: what each timed Shikumi build of a bar's job and its worktree's owners
//! published of their sessions. each snapshot is counted by the seed its run started from and by
//! who wrote it, the build or an owner, with the time it spent writing its file, and each landing
//! with its commit, from the publish and landing lines a kept trace carries.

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
    /// the publishes' writes, summed: a lane's publishes run side by side, so a sum is the work,
    /// not the wall.
    pub write_ns: u64,
}

/// one publisher's landings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Landed {
    pub batches: u64,
    pub snapshots: u64,
    pub commit_ns: u64,
}

/// what one timed build and its owners published, as their traces say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub row: Scenario,
    pub candidate: String,
    pub round: u32,
    pub said: Said,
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
                }
                Line::Landing(landing) => {
                    let cell = self.landed.entry(landing.by).or_default();
                    cell.batches += 1;
                    cell.snapshots += u64::from(landing.snapshots);
                    cell.commit_ns += span_ns(&landing.commit);
                }
                _ => {}
            }
        }
    }
}

/// what the traces at `paths`, a build's and its owners', say of its publishes.
fn said_by(paths: &[&Path]) -> Result<Said, String> {
    let mut said = Said::default();
    for path in paths {
        let (_, lines) = crate::traces::read_file(path)?;
        said.of(&lines);
    }
    Ok(said)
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
        let said = &build.said;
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
        ]);
        for ((by, seed), cell) in &said.published {
            table.row(vec![
                by.to_string(),
                seed.to_string(),
                cell.snapshots.to_string(),
                mib(cell.bytes),
                seconds(cell.write_ns),
            ]);
        }
        out.push_str(&table.render());
        let mut table = Table::new(&[
            ("by", Align::Left),
            ("landings", Align::Right),
            ("snapshots", Align::Right),
            ("commit s", Align::Right),
        ]);
        for (by, landed) in &said.landed {
            table.row(vec![
                by.to_string(),
                landed.batches.to_string(),
                landed.snapshots.to_string(),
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

    /// a trace at the trace crate's version, with `lines` after its header.
    fn trace(lines: &[String]) -> String {
        let (major, minor) = (
            shikumi_trace::TraceVersion::MAJOR,
            shikumi_trace::TraceVersion::MINOR,
        );
        let mut text = format!(
            r#"{{"kind":"header","schema_version":{{"major":{major},"minor":{minor}}},"started_at_unix_ms":1,"started_at_monotonic_ns":1}}"#
        );
        for line in lines {
            text.push('\n');
            text.push_str(line);
        }
        text.push('\n');
        text
    }

    fn publish(unit: &str, seed: &str, by: &str, bytes: u64, write: u64) -> String {
        format!(
            r#"{{"kind":"publish","unit":"{unit}","seed":"{seed}","by":"{by}","bytes":{bytes},"write":{{"start_ns":0,"end_ns":{write}}}}}"#
        )
    }

    fn landing(by: &str, snapshots: u32, commit: u64) -> String {
        format!(
            r#"{{"kind":"landing","by":"{by}","snapshots":{snapshots},"commit":{{"start_ns":0,"end_ns":{commit}}}}}"#
        )
    }

    // a build's and its owner's traces add up by publisher and seed, and each landing's commit by
    // publisher; a build that published nothing renders as such.
    #[test]
    fn publishes_add_up_by_publisher_and_seed() {
        let directory = tempfile::tempdir().unwrap();
        let build = directory.path().join("build.jsonl");
        let owner = directory.path().join("build.jsonl.ingest");
        std::fs::write(
            &build,
            trace(&[
                publish("a-codegen", "empty", "build", 100, 10),
                publish("b-codegen", "empty", "build", 50, 5),
                landing("build", 1, 4),
                landing("build", 1, 6),
            ]),
        )
        .unwrap();
        std::fs::write(
            &owner,
            trace(&[
                publish("c-codegen", "own-copy", "owner", 300, 30),
                publish("d-codegen", "snapshot", "owner", 200, 20),
                landing("owner", 2, 9),
            ]),
        )
        .unwrap();
        let said = said_by(&[&build, &owner]).unwrap();
        let published = |snapshots, bytes, write_ns| Published {
            snapshots,
            bytes,
            write_ns,
        };
        assert_eq!(
            said.published,
            BTreeMap::from([
                ((Publisher::Build, Seed::Empty), published(2, 150, 15)),
                ((Publisher::Owner, Seed::OwnCopy), published(1, 300, 30)),
                ((Publisher::Owner, Seed::Snapshot), published(1, 200, 20)),
            ])
        );
        let landed = |batches, snapshots, commit_ns| Landed {
            batches,
            snapshots,
            commit_ns,
        };
        assert_eq!(
            said.landed,
            BTreeMap::from([
                (Publisher::Build, landed(2, 2, 10)),
                (Publisher::Owner, landed(1, 2, 9)),
            ])
        );
        let rendered = render(&[Build {
            row: Scenario::Cold,
            candidate: "built".to_owned(),
            round: 0,
            said: Said::default(),
        }]);
        assert!(rendered.contains("published nothing"), "{rendered}");
    }
}
