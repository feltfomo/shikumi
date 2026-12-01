//! each build's timeline as `bar late` prints it, from the trace's lines alone: per stage, side by
//! side across the job's workspaces, how many steps ran, how many were late, by how much and on
//! what; then every late step with what its stretch from ready to start was spent on, as
//! [`shikumi_trace::place`] places it. it's meant to be read by a person with no tool between.

use std::fmt::Write as _;

use shikumi_trace::{Cause, Lateness, Line, Placed, Span, Stage, WaitKind};

/// one build's timeline: its steps per stage, the stretches past the late bound with their parts,
/// and how many lines of each kind its trace has, which the recording's cost is counted by.
#[derive(Debug, Clone)]
pub struct Timeline {
    /// how many steps each stage ran, by its place in [`Stage::ALL`].
    pub steps: [usize; Stage::ALL.len()],
    /// every stretch past the late bound, before a wait for a CPU is taken off.
    pub placed: Vec<Placed>,
    /// the trace's lines in all, and its wait lines by their kind's place in [`WaitKind::ALL`].
    pub lines: usize,
    pub waits: [usize; WaitKind::ALL.len()],
}

impl Timeline {
    /// `lines` and the `spans` read from them, one trace's.
    pub fn of(lines: &[Line], spans: &[Span]) -> Self {
        let mut steps = [0; Stage::ALL.len()];
        for timed in shikumi_trace::timeline(spans) {
            steps[timed.stage as usize] += 1;
        }
        let read: Vec<shikumi_trace::WaitLine> = lines.iter().filter_map(Line::wait).collect();
        let mut waits = [0; WaitKind::ALL.len()];
        for wait in &read {
            waits[wait.kind() as usize] += 1;
        }
        Self {
            steps,
            placed: shikumi_trace::place(spans, &read),
            lines: lines.len(),
            waits,
        }
    }
}

/// a build of the job, as the timeline names it.
#[derive(Debug, Clone, Copy)]
pub struct Named<'a> {
    pub row: &'a str,
    pub candidate: &'a str,
    pub round: u32,
    pub timeline: &'a Timeline,
}

fn ms(ns: u64) -> String {
    format!("{:.3}", ns as f64 / 1e6)
}

/// the timeline report: the stage table, then the late steps, then each build's lines.
pub fn render(builds: &[Named<'_>]) -> String {
    let mut out = String::new();
    let late = |placed: &&Placed| placed.late.is_late();
    let all: Vec<&Placed> = builds
        .iter()
        .flat_map(|build| &build.timeline.placed)
        .filter(late)
        .collect();
    let past: u64 = all.iter().map(|placed| placed.late.past_ns()).sum();
    let unaccounted: u64 = all.iter().map(|placed| placed.unaccounted_ns()).sum();
    let _ = writeln!(
        out,
        "the timeline: {} late steps in {} Shikumi builds, {} ms from ready to start in all, \
         {} ms of it unaccounted",
        all.len(),
        builds.len(),
        ms(past),
        ms(unaccounted)
    );
    out.push_str(
        "\nper stage and workspace: the steps its builds ran, the late ones, their time from \
         ready to start, the longest, and what most of it went to\n\n",
    );
    out.push_str(
        "| stage | workspace | builds | steps | late | late ms | longest ms | most of it | ms |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    let mut workspaces: Vec<&str> = Vec::new();
    for build in builds {
        if !workspaces.contains(&build.row) {
            workspaces.push(build.row);
        }
    }
    for &stage in Stage::ALL {
        for &workspace in &workspaces {
            let of: Vec<&Named<'_>> = builds.iter().filter(|b| b.row == workspace).collect();
            let steps: usize = of.iter().map(|b| b.timeline.steps[stage as usize]).sum();
            let placed: Vec<&Placed> = of
                .iter()
                .flat_map(|b| &b.timeline.placed)
                .filter(|placed| placed.stage == stage)
                .filter(late)
                .collect();
            let total: u64 = placed.iter().map(|p| p.late.past_ns()).sum();
            let longest = placed.iter().map(|p| p.late.past_ns()).max().unwrap_or(0);
            let (most, most_ns) = match summed(&placed).into_iter().next() {
                Some((cause, ns)) => (cause.to_string(), ms(ns)),
                None => ("-".to_owned(), "-".to_owned()),
            };
            let _ = writeln!(
                out,
                "| {stage} | {workspace} | {} | {steps} | {} | {} | {} | {most} | {most_ns} |",
                of.len(),
                placed.len(),
                ms(total),
                ms(longest)
            );
        }
    }
    out.push_str(
        "\nevery late step, by workspace, round and stage, with what its stretch from ready to \
         start was spent on:\n",
    );
    for build in builds {
        for placed in build.timeline.placed.iter().filter(late) {
            let late = &placed.late;
            let whose = match &late.unit {
                Some(unit) => format!(" of {unit}"),
                None => String::new(),
            };
            let what = match late.what {
                Lateness::Started => "started",
                Lateness::Asked => "asked for a resource",
            };
            let cpu = match late.cpu_wait_ns() {
                Some(ns) => format!(", {} ms of it waiting for a CPU", ms(ns)),
                None => String::new(),
            };
            let _ = writeln!(
                out,
                "\n{} {} round {}, {}: {}{whose} ready at {} ms, {what} at {} ms, {} ms late{cpu}",
                build.row,
                build.candidate,
                build.round,
                placed.stage,
                late.step,
                ms(late.allowed_ns),
                ms(late.at_ns),
                ms(late.past_ns())
            );
            for (cause, ns) in &placed.parts {
                let _ = writeln!(out, "    {:>10} ms  {cause}", ms(*ns));
            }
        }
    }
    let before = builds
        .iter()
        .flat_map(|build| &build.timeline.placed)
        .filter(|placed| !placed.late.is_late())
        .count();
    let _ = writeln!(
        out,
        "\n{before} more steps were past the bound, but not late once their wait for a CPU is \
         taken off"
    );
    out.push_str("\neach build's trace lines, and its wait lines by kind:\n\n| build | lines |");
    for kind in WaitKind::ALL {
        let _ = write!(out, " {kind} |");
    }
    out.push_str("\n| --- | --- |");
    for _ in WaitKind::ALL {
        out.push_str(" --- |");
    }
    out.push('\n');
    for build in builds {
        let _ = write!(
            out,
            "| {} {} round {} | {} |",
            build.row, build.candidate, build.round, build.timeline.lines
        );
        for count in build.timeline.waits {
            let _ = write!(out, " {count} |");
        }
        out.push('\n');
    }
    out
}

/// every cause of `placed` with its time summed, the most first, unaccounted time last.
fn summed(placed: &[&Placed]) -> Vec<(Cause, u64)> {
    let mut summed: Vec<(Cause, u64)> = Vec::new();
    for (cause, ns) in placed.iter().flat_map(|placed| &placed.parts) {
        match summed.iter_mut().find(|(seen, _)| seen == cause) {
            Some((_, sum)) => *sum += ns,
            None => summed.push((cause.clone(), *ns)),
        }
    }
    summed.sort_by_key(|(cause, ns)| (*cause == Cause::Unaccounted, std::cmp::Reverse(*ns)));
    summed
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// a trace's lines: a header, a planning span to 10 ms, a state step it releases started at
    /// `start` ms, and `waits`.
    fn trace(start: u64, waits: &[&str]) -> Vec<Line> {
        let header = serde_json::to_string(&Line::Header(shikumi_trace::Header {
            schema_version: shikumi_trace::TraceVersion,
            started_at_unix_ms: 1,
            started_at_monotonic_ns: 1,
        }))
        .unwrap();
        let text = [
            header,
            r#"{"kind":"span","step":"planning","unit":null,"start_ns":0,"end_ns":10000000,"released":[{"kind":"start"}]}"#.to_owned(),
            format!(
                r#"{{"kind":"span","step":"state","unit":null,"start_ns":{},"end_ns":{},"released":[{{"kind":"after","span":0}}],"task":1}}"#,
                start * MS,
                start * MS + MS
            ),
        ]
        .into_iter()
        .chain(waits.iter().map(|wait| (*wait).to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
        shikumi_trace::read(&text).unwrap()
    }

    fn timeline(lines: &[Line]) -> Timeline {
        Timeline::of(lines, &crate::steps::spans(lines))
    }

    // a person reads, from the trace's lines alone: each workspace's late step in its stage
    // beside the other workspace's row, its time placed on the lock and the job it was spent on
    // with the rest unaccounted, and the build's lines counted by kind.
    #[test]
    fn a_late_step_reads_by_stage_and_workspace_with_its_parts() {
        let held = trace(
            30,
            &[
                r#"{"kind":"wait","on":"job","site":{"file":"crates/engine/src/ingest.rs","line":312},"what":null,"task":1,"asked_ns":10000000,"began_ns":10000000,"ended_ns":25000000}"#,
                r#"{"kind":"wait","on":"lock","site":null,"what":"/state/ingest.lock","task":1,"asked_ns":12000000,"began_ns":12000000,"ended_ns":22000000}"#,
            ],
        );
        let quick = trace(11, &[]);
        let (held, quick) = (timeline(&held), timeline(&quick));
        let report = render(&[
            Named {
                row: "cold",
                candidate: "c",
                round: 0,
                timeline: &held,
            },
            Named {
                row: "no-op",
                candidate: "c",
                round: 0,
                timeline: &quick,
            },
        ]);
        for expected in [
            "the timeline: 1 late steps in 2 Shikumi builds, 20.000 ms from ready to start in all, \
             5.000 ms of it unaccounted",
            "| start | cold | 1 | 2 | 1 | 20.000 | 20.000 | lock: /state/ingest.lock, from an \
             unnamed call | 10.000 |",
            "| start | no-op | 1 | 2 | 0 | 0.000 | 0.000 | - | - |",
            "cold c round 0, start: state ready at 10.000 ms, started at 30.000 ms, 20.000 ms late",
            "    10.000 ms  lock: /state/ingest.lock, from an unnamed call",
            "     5.000 ms  job: running, from crates/engine/src/ingest.rs:312",
            "     5.000 ms  unaccounted",
            "| cold c round 0 | 5 | 1 | 1 | 0 | 0 | 0 |",
        ] {
            assert!(report.contains(expected), "no {expected:?} in:\n{report}");
        }
    }
}
