//! `bar owner-work`: what the worktree's owners of each timed Shikumi build of a bar's job did
//! after it returned: the sessions they kept, counted and summed, and each part of their upkeep,
//! summed, from the spans their kept traces carry.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use shikumi_trace::{Line, Step};

use crate::record::{Record, Scenario};

/// whether `step` is an owner's work after a build: its keeps and each keep's parts, or its
/// upkeep's parts.
fn owners(step: Step) -> bool {
    crate::seed_waits::KeepPart::of(step).is_some()
        || matches!(
            step,
            Step::IncrementalState
                | Step::MemorySweep
                | Step::Landing
                | Step::CacheSweep
                | Step::Eviction
        )
}

/// what one step's spans came to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Spent {
    pub spans: u64,
    /// the spans' lengths, summed: keeps run one after another, so this is their wall too.
    pub ns: u64,
}

/// what one timed build's owners did, as their traces say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub row: Scenario,
    pub candidate: String,
    pub round: u32,
    pub steps: BTreeMap<Step, Spent>,
}

/// what the owner traces' `lines` say of each step [`owners`] names, added to `steps`.
fn add(steps: &mut BTreeMap<Step, Spent>, lines: &[Line]) {
    for line in lines {
        if let Line::Span(span) = line
            && owners(span.step())
        {
            let spent = steps.entry(span.step()).or_default();
            spent.spans += 1;
            spent.ns += span.end_ns().saturating_sub(span.start_ns());
        }
    }
}

/// what the owner traces at `paths` say.
fn said_by(paths: &[&Path]) -> Result<BTreeMap<Step, Spent>, String> {
    let mut steps = BTreeMap::new();
    for path in paths {
        let lines = crate::traces::read_file(path)?.lines;
        add(&mut steps, &lines);
    }
    Ok(steps)
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, with what its owners'
/// traces beside it say, in `records`' order, read on the pool.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    crate::traces::each_kept(records, traces, |record, kept| {
        let owners: Vec<std::path::PathBuf> = [
            shikumi_rust::OwnerTrace::Started,
            shikumi_rust::OwnerTrace::Waited,
        ]
        .into_iter()
        .map(|which| which.of(&kept.path))
        .filter(|owner| owner.exists())
        .collect();
        let paths: Vec<&Path> = owners.iter().map(std::path::PathBuf::as_path).collect();
        Ok(Some(Build {
            row: record.scenario(),
            candidate: kept.candidate,
            round: record.iteration(),
            steps: said_by(&paths)?,
        }))
    })
}

/// each build's owner steps as a table.
pub fn render(builds: &[Build]) -> String {
    use crate::table::{Align, Table, seconds};
    let mut out = String::new();
    for build in builds {
        writeln!(
            out,
            "\nround {} {} {}",
            build.round,
            build.row.name(),
            build.candidate
        )
        .expect("writing to a String can't fail");
        if build.steps.is_empty() {
            out.push_str("its owners kept nothing and kept no upkeep\n");
            continue;
        }
        let mut table = Table::new(&[
            ("step", Align::Left),
            ("spans", Align::Right),
            ("s", Align::Right),
        ]);
        for (step, spent) in &build.steps {
            table.row(vec![
                step.to_string(),
                spent.spans.to_string(),
                seconds(spent.ns),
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
    fn trace(lines: &[shikumi_trace::Line]) -> String {
        crate::trace_text::trace(1, lines)
    }

    fn span(step: &str, unit: Option<&str>, start: u64, end: u64) -> shikumi_trace::Line {
        let step = Step::named(step).expect("a step the trace names");
        crate::trace_text::started(step, unit, (start, end))
    }

    // an owner's keeps and each part of its upkeep add up by step, across the traces of the
    // owners a build started and waited for, and nothing else in them counts; a build whose owners
    // did nothing renders as such.
    #[test]
    fn owner_steps_add_up_by_step() {
        let directory = tempfile::tempdir().unwrap();
        let (started, waited) = (
            directory.path().join("started.jsonl"),
            directory.path().join("waited.jsonl"),
        );
        std::fs::write(
            &started,
            trace(&[
                span("incremental-state", Some("a"), 0, 10),
                span("incremental-state", Some("b"), 10, 25),
                span("memory-sweep", None, 25, 30),
                span("landing", None, 30, 70),
                span("rooting-files", None, 70, 90),
            ]),
        )
        .unwrap();
        std::fs::write(&waited, trace(&[span("eviction", None, 0, 4)])).unwrap();
        let steps = said_by(&[&started, &waited]).unwrap();
        let spent = |spans, ns| Spent { spans, ns };
        assert_eq!(
            steps,
            BTreeMap::from([
                (Step::IncrementalState, spent(2, 25)),
                (Step::MemorySweep, spent(1, 5)),
                (Step::Landing, spent(1, 40)),
                (Step::Eviction, spent(1, 4)),
            ])
        );
        let rendered = render(&[Build {
            row: Scenario::Cold,
            candidate: "built".to_owned(),
            round: 0,
            steps: BTreeMap::new(),
        }]);
        assert!(rendered.contains("kept nothing"), "{rendered}");
    }
}
