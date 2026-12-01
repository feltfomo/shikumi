//! each build's timeline as `bar late` prints it, from the trace's lines alone: per stage, side by
//! side across the job's workspaces, how many steps ran, how many were late, by how much and on
//! what; then every late step with what its stretch from ready to start was spent on, as
//! [`shikumi_trace::place`] places it. it's meant to be read by a person with no tool between.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use shikumi_trace::{Cause, Handoff, Idle, Lateness, Line, Placed, Span, Stage, WaitKind, Written};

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
    /// its cores and why each idle one was, for a build whose record says the cores it was given.
    pub idle: Option<Idle>,
    /// every handoff on its critical path, from its start to its end.
    pub handoffs: Vec<Handoff>,
    /// its timed wall as its record has it, and Cargo's in the same row and round, where known.
    pub wall_ns: Option<u64>,
    pub cargo_ns: Option<u64>,
}

impl Timeline {
    /// `lines` and the `spans` read from them, one trace's, with no cores or wall known.
    pub fn of(lines: &[Line], spans: &[Span]) -> Self {
        Self::given(lines, spans, None, None)
    }

    /// [`Timeline::of`] a build given `cores`, the build slots its record names, that took
    /// `wall_ns`.
    pub fn given(
        lines: &[Line],
        spans: &[Span],
        cores: Option<NonZeroU32>,
        wall_ns: Option<u64>,
    ) -> Self {
        let units: Vec<shikumi_trace::UnitLine> = lines
            .iter()
            .filter_map(|line| match line {
                Line::Unit(unit) => Some(unit.clone()),
                _ => None,
            })
            .collect();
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
            idle: cores.map(|cores| shikumi_trace::idle(spans, &read, cores.get())),
            handoffs: shikumi_trace::handoffs(spans, &units, &read),
            wall_ns,
            cargo_ns: None,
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
    render_idle(&mut out, builds);
    render_handoffs(&mut out, builds);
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

fn core_s(core_ns: u128) -> String {
    format!("{:.3}", core_ns as f64 / 1e9)
}

/// the cores each build was given and where they sat idle, then the steps that waited while they
/// did, with what held each.
fn render_idle(out: &mut String, builds: &[Named<'_>]) {
    out.push_str(
        "\nthe cores each build was given, and why the idle ones were: idle with nothing ready is \
         the plan's shape, which Cargo pays too; idle while a ready step hadn't started is the \
         build's own overhead, and the part of it on the critical path costs wall time\n\n\
         | build | cores | wall s | busy core-s | idle, nothing ready | idle, ready work waiting \
         | of it on the path |\n| --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for build in builds {
        let name = format!("{} {} round {}", build.row, build.candidate, build.round);
        let _ = match &build.timeline.idle {
            Some(idle) => writeln!(
                out,
                "| {name} | {} | {} | {} | {} | {} | {} |",
                idle.cores,
                ms(idle.wall_ns / 1000),
                core_s(idle.busy_ns),
                core_s(idle.shape_ns),
                core_s(idle.waiting_ns),
                core_s(idle.waiting_on_path_ns)
            ),
            None => writeln!(out, "| {name} | not recorded | - | - | - | - | - |"),
        };
    }
    for build in builds {
        let Some(idle) = build
            .timeline
            .idle
            .as_ref()
            .filter(|idle| !idle.waiting.is_empty())
        else {
            continue;
        };
        let _ = writeln!(
            out,
            "\n{} {} round {}: the steps that waited longest while cores sat idle",
            build.row, build.candidate, build.round
        );
        for waiting in &idle.waiting {
            let whose = match &waiting.unit {
                Some(unit) => format!(" of {unit}"),
                None => String::new(),
            };
            let path = if waiting.on_path {
                ", on the critical path"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  {}{whose}: ready at {} ms, started at {} ms, {} idle core-ms over its wait{path}",
                waiting.step,
                ms(waiting.ready_ns),
                ms(waiting.start_ns),
                ms(u64::try_from(waiting.idle_ns).unwrap_or(u64::MAX))
            );
            for (cause, ns) in &waiting.parts {
                let _ = writeln!(out, "    {:>10} ms  {cause}", ms(*ns));
            }
        }
    }
}

fn signed_ms(ns: i128) -> String {
    format!("{:.3}", ns as f64 / 1e6)
}

/// each build's gap to Cargo set against the handoffs on its critical path, then each handoff's
/// stretches with what held each.
fn render_handoffs(out: &mut String, builds: &[Named<'_>]) {
    out.push_str(
        "\neach build's gap to Cargo beside the handoffs on its critical path: the gap per handoff \
         against Shikumi's own time per handoff, from the program saying its output is written to \
         the dependent's start; what the handoffs don't cover is left to place elsewhere\n\n\
         | build | gap to Cargo ms | handoffs | gap per handoff ms | handoff median ms | spread ms \
         | handoffs' sum ms | left to place ms |\n| --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for build in builds {
        let timeline = build.timeline;
        let mut each: Vec<u64> = timeline.handoffs.iter().map(Handoff::ns).collect();
        each.sort_unstable();
        let sum: u64 = each.iter().sum();
        let count = each.len();
        let median = each.get(count / 2).map_or("-".to_owned(), |ns| ms(*ns));
        let spread = match (each.first(), each.last()) {
            (Some(low), Some(high)) => format!("{}-{}", ms(*low), ms(*high)),
            _ => "-".to_owned(),
        };
        let gap = timeline
            .wall_ns
            .zip(timeline.cargo_ns)
            .map(|(wall, cargo)| i128::from(wall) - i128::from(cargo));
        let (gap_ms, per, left) = match gap {
            Some(gap) => (
                signed_ms(gap),
                match count {
                    0 => "-".to_owned(),
                    count => signed_ms(gap / count as i128),
                },
                signed_ms(gap - i128::from(sum)),
            ),
            None => ("not known".to_owned(), "-".to_owned(), "-".to_owned()),
        };
        let _ = writeln!(
            out,
            "| {} {} round {} | {gap_ms} | {count} | {per} | {median} | {spread} | {} | {left} |",
            build.row,
            build.candidate,
            build.round,
            ms(sum)
        );
    }
    for build in builds
        .iter()
        .filter(|build| !build.timeline.handoffs.is_empty())
    {
        let _ = writeln!(
            out,
            "\n{} {} round {}: the handoffs on its critical path, in order",
            build.row, build.candidate, build.round
        );
        for handoff in &build.timeline.handoffs {
            let written = match handoff.written {
                Written::ToolExit => "its tool exited",
                Written::MetadataRead => {
                    "rustc's notice of its metadata was read (the time from rustc writing it to \
                     the read isn't seen)"
                }
                Written::StepEnd => "its step ended (its program said nothing of its tool)",
            };
            let _ = writeln!(
                out,
                "  {} to {}: {written} at {} ms; released {} ms after, ready {} ms after that, \
                 started {} ms after that",
                handoff.from,
                handoff.to,
                ms(handoff.written_ns),
                ms(handoff.released_ns - handoff.written_ns),
                ms(handoff.ready_ns - handoff.released_ns),
                ms(handoff.start_ns - handoff.ready_ns)
            );
            if let Some((read, said)) = handoff.release {
                let _ = writeln!(
                    out,
                    "    {:>10} ms  the builder's release: copying the metadata and what rustc read",
                    ms(said - read)
                );
            }
            for (step, ns) in &handoff.after_written {
                let _ = writeln!(out, "    {:>10} ms  before the release: {step}", ms(*ns));
            }
            for (resource, ns) in &handoff.queued {
                let _ = writeln!(out, "    {:>10} ms  queued for {resource}", ms(*ns));
            }
            for (cause, ns) in &handoff.before_start {
                let _ = writeln!(out, "    {:>10} ms  before the start: {cause}", ms(*ns));
            }
        }
    }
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

    // a person reads a build's cores: two compiles ready at once on two cores, the second started
    // 6 ms late, give 6 idle core-ms waiting, on the path, and 6 of the plan's shape after the
    // first ends; the step that waited is named with its wait; a build whose record names no
    // cores says so.
    #[test]
    fn a_build_s_idle_cores_read_by_why_with_the_steps_that_waited() {
        let header = serde_json::to_string(&Line::Header(shikumi_trace::Header {
            schema_version: shikumi_trace::TraceVersion,
            started_at_unix_ms: 1,
            started_at_monotonic_ns: 1,
        }))
        .unwrap();
        let text = [
            header,
            r#"{"kind":"span","step":"compile","unit":"a","start_ns":0,"end_ns":10000000,"released":[{"kind":"start"}]}"#.to_owned(),
            r#"{"kind":"span","step":"compile","unit":"b","start_ns":6000000,"end_ns":16000000,"released":[{"kind":"start"}]}"#.to_owned(),
        ]
        .join("\n");
        let lines = shikumi_trace::read(&text).unwrap();
        let spans = crate::steps::spans(&lines);
        let given = Timeline::given(&lines, &spans, NonZeroU32::new(2), None);
        let unknown = Timeline::of(&lines, &spans);
        let report = render(&[
            Named {
                row: "cold",
                candidate: "c",
                round: 0,
                timeline: &given,
            },
            Named {
                row: "no-op",
                candidate: "c",
                round: 0,
                timeline: &unknown,
            },
        ]);
        for expected in [
            "| no-op c round 0 | not known | 0 | - | - | - | 0.000 | - |",
            "| cold c round 0 | 2 | 0.016 | 0.020 | 0.006 | 0.006 | 0.006 |",
            "| no-op c round 0 | not recorded | - | - | - | - | - |",
            "  compile of b: ready at 0.000 ms, started at 6.000 ms, 6.000 idle core-ms over its \
             wait, on the critical path",
            "     6.000 ms  unaccounted",
        ] {
            assert!(report.contains(expected), "no {expected:?} in:\n{report}");
        }
    }

    // a person reads a build's gap to Cargo beside its handoffs: a's tool exits at 8 ms, its
    // output is added by 10 and b starts at 13; the build took 5 ms longer than Cargo's, which the
    // one handoff's 5 ms accounts for, with nothing left to place.
    #[test]
    fn a_build_s_gap_reads_beside_its_handoffs_and_their_stretches() {
        let header = Line::Header(shikumi_trace::Header {
            schema_version: shikumi_trace::TraceVersion,
            started_at_unix_ms: 1,
            started_at_monotonic_ns: 1,
        });
        let unit = Line::Unit(shikumi_trace::UnitLine {
            unit: shikumi_contract::Text::new("a").unwrap(),
            outcome: shikumi_trace::Outcome::Reused,
            tool: Some(shikumi_trace::Interval {
                start_ns: MS,
                end_ns: 8 * MS,
            }),
            parts: Vec::new(),
            holds: Vec::new(),
            ran_out: None,
            session_ran_out: None,
            irreproducible: None,
        });
        let text = [
            serde_json::to_string(&header).unwrap(),
            r#"{"kind":"span","step":"compile","unit":"a","start_ns":0,"end_ns":8000000,"released":[{"kind":"start"}]}"#.to_owned(),
            r#"{"kind":"span","step":"output-add","unit":"a","start_ns":8000000,"end_ns":10000000,"released":[{"kind":"after","span":0}]}"#.to_owned(),
            r#"{"kind":"span","step":"compile","unit":"b","start_ns":13000000,"end_ns":20000000,"released":[{"kind":"after","span":1}]}"#.to_owned(),
            serde_json::to_string(&unit).unwrap(),
        ]
        .join("\n");
        let lines = shikumi_trace::read(&text).unwrap();
        let spans = crate::steps::spans(&lines);
        let mut timeline = Timeline::given(&lines, &spans, None, Some(30 * MS));
        timeline.cargo_ns = Some(25 * MS);
        let report = render(&[Named {
            row: "cold",
            candidate: "c",
            round: 0,
            timeline: &timeline,
        }]);
        for expected in [
            "| cold c round 0 | 5.000 | 1 | 5.000 | 5.000 | 5.000-5.000 | 5.000 | 0.000 |",
            "  a to b: its tool exited at 8.000 ms; released 2.000 ms after, ready 0.000 ms after \
             that, started 3.000 ms after that",
            "         2.000 ms  before the release: output-add",
            "         3.000 ms  before the start: unaccounted",
        ] {
            assert!(report.contains(expected), "no {expected:?} in:\n{report}");
        }
    }
}
