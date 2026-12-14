//! each build's timeline as `bar late` prints it, from the trace's lines alone: per stage, side by
//! side across the job's workspaces, how many steps ran, how many were late, by how much and on
//! what; then every late step with what its stretch from ready to start was spent on, as
//! [`shikumi_trace::place`] places it. it's meant to be read by a person with no tool between, so
//! it opens by saying which stage was late, by how much and on what.

use std::fmt::Write as _;
use std::num::NonZeroU32;

use shikumi_trace::{
    Cause, Handoff, Idle, Inside, Lateness, Line, Placed, Span, Stage, WaitKind, Written,
};

use crate::table::{Align, Table, seconds, wrap};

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
    /// the critical path inside each unit it runs through, in order.
    pub insides: Vec<Inside>,
    /// its timed wall as its record has it, and Cargo's in the same row and round, where known.
    pub wall_ns: Option<u64>,
    pub cargo_ns: Option<u64>,
    /// its runtime's blocking pool at its start and its end, where its build line says.
    pub blocking_pool: Option<shikumi_trace::BlockingPool>,
    /// the threads it started outside its pools, where its build line says.
    pub threads: Option<shikumi_trace::Threads>,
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
        let read: Vec<shikumi_trace::WaitLine> =
            lines.iter().filter_map(Line::wait).cloned().collect();
        let wakes = crate::steps::wakes(lines);
        let mut waits = [0; WaitKind::ALL.len()];
        for wait in &read {
            waits[wait.kind() as usize] += 1;
        }
        Self {
            steps,
            placed: shikumi_trace::place(spans, &read, &wakes),
            lines: lines.len(),
            waits,
            idle: cores.map(|cores| shikumi_trace::idle(spans, &read, cores.get())),
            handoffs: shikumi_trace::handoffs(spans, &units, &read),
            insides: shikumi_trace::insides(spans),
            wall_ns,
            cargo_ns: None,
            blocking_pool: shikumi_trace::build_line(lines).and_then(|build| build.blocking_pool),
            threads: shikumi_trace::build_line(lines).and_then(|build| build.threads),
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

impl Named<'_> {
    fn name(&self) -> String {
        format!("{} {} round {}", self.row, self.candidate, self.round)
    }
}

/// a stretch in milliseconds, to the tenth a reader needs.
fn ms(ns: u64) -> String {
    format!("{:.1}", ns as f64 / 1e6)
}

const WRITING: &str = "writing to a String can't fail";

/// a part of a step's time, under the step: its milliseconds, then what it went to.
fn part_row(out: &mut String, ns: u64, what: impl std::fmt::Display) {
    writeln!(out, "  {:>10} ms  {what}", ms(ns)).expect(WRITING);
}

/// Shikumi's time less Cargo's as a reader says it: which way, and by how much.
fn against_cargo(gap_ns: i128) -> String {
    let abs = u64::try_from(gap_ns.unsigned_abs()).unwrap_or(u64::MAX);
    // past a second, seconds read at a glance where thousands of milliseconds don't.
    let by = if abs >= 1_000_000_000 {
        format!("{} s", seconds(abs))
    } else {
        format!("{} ms", ms(abs))
    };
    match gap_ns {
        0 => "the same".to_owned(),
        gap if gap > 0 => format!("slower by {by}"),
        _ => format!("faster by {by}"),
    }
}

/// one stage's late steps in one workspace's builds: the builds, the steps they ran, the late
/// ones, their time from ready to start, the longest, and the part most of it went to.
struct StageRow {
    stage: Stage,
    workspace: String,
    builds: usize,
    steps: usize,
    late: usize,
    total_ns: u64,
    longest_ns: u64,
    most: Option<(Cause, u64)>,
}

fn stage_rows(builds: &[Named<'_>]) -> Vec<StageRow> {
    let mut workspaces: Vec<&str> = Vec::new();
    for build in builds {
        if !workspaces.contains(&build.row) {
            workspaces.push(build.row);
        }
    }
    let mut rows = Vec::new();
    for &stage in Stage::ALL {
        for &workspace in &workspaces {
            let of: Vec<&Named<'_>> = builds.iter().filter(|b| b.row == workspace).collect();
            let placed: Vec<&Placed> = of
                .iter()
                .flat_map(|b| &b.timeline.placed)
                .filter(|placed| placed.stage == stage && placed.late.is_late())
                .collect();
            rows.push(StageRow {
                stage,
                workspace: workspace.to_owned(),
                builds: of.len(),
                steps: of.iter().map(|b| b.timeline.steps[stage as usize]).sum(),
                late: placed.len(),
                total_ns: placed.iter().map(|p| p.late.past_ns()).sum(),
                longest_ns: placed.iter().map(|p| p.late.past_ns()).max().unwrap_or(0),
                most: summed(&placed).into_iter().next(),
            });
        }
    }
    rows
}

/// the report's opening: how much was late in all, the stage and workspace most of it was in and
/// what held it, and the build furthest from Cargo with what its handoffs account for.
fn summary(builds: &[Named<'_>], rows: &[StageRow]) -> String {
    let late: Vec<&Placed> = builds
        .iter()
        .flat_map(|build| &build.timeline.placed)
        .filter(|placed| placed.late.is_late())
        .collect();
    let past: u64 = late.iter().map(|placed| placed.late.past_ns()).sum();
    let unaccounted: u64 = late.iter().map(|placed| placed.unaccounted_ns()).sum();
    let asked = late
        .iter()
        .filter(|placed| placed.late.what == Lateness::Asked)
        .count();
    let mut out = format!(
        "Across {} Shikumi build(s), {} step(s) started late and {asked} asked for a resource \
         late: {} ms from ready to start or ask in all, {} ms of it with no trace line to place it.",
        builds.len(),
        late.len() - asked,
        ms(past),
        ms(unaccounted)
    );
    if let Some(worst) = rows
        .iter()
        .filter(|row| row.late > 0)
        .max_by_key(|row| row.total_ns)
    {
        write!(
            out,
            " The latest stage was {} in the {} workspace: {} late step(s), {} ms, the longest {} ms.",
            worst.stage,
            worst.workspace,
            worst.late,
            ms(worst.total_ns),
            ms(worst.longest_ns)
        )
        .expect(WRITING);
        if let Some((cause, ns)) = &worst.most {
            write!(out, " Most of it, {} ms, went to {cause}.", ms(*ns)).expect(WRITING);
        }
    }
    let gaps = builds.iter().filter_map(|build| {
        let timeline = build.timeline;
        let gap = i128::from(timeline.wall_ns?) - i128::from(timeline.cargo_ns?);
        Some((build, gap))
    });
    if let Some((build, gap)) = gaps.max_by_key(|(_, gap)| gap.unsigned_abs()) {
        let sum: u64 = build.timeline.handoffs.iter().map(Handoff::ns).sum();
        write!(
            out,
            " Against Cargo, the {} build was {}; the {} handoff(s) on its critical path took {} ms.",
            build.name(),
            against_cargo(gap),
            build.timeline.handoffs.len(),
            ms(sum)
        )
        .expect(WRITING);
    }
    wrap(&out)
}

/// the timeline report: a few sentences that say what was late, then the stage table, the late
/// steps, the builds' cores, their handoffs, and each build's lines.
pub fn render(builds: &[Named<'_>]) -> String {
    let rows = stage_rows(builds);
    let mut out = summary(builds, &rows);
    out.push_str(&wrap(
        "\nPer stage and workspace: the steps its builds ran, the late ones, their time from ready \
         to start, the longest, and what most of it went to.\n\n",
    ));
    let mut table = Table::new(&[
        ("stage", Align::Left),
        ("workspace", Align::Left),
        ("builds", Align::Right),
        ("steps", Align::Right),
        ("late", Align::Right),
        ("late (ms)", Align::Right),
        ("longest (ms)", Align::Right),
        ("most of it went to", Align::Left),
        ("of it (ms)", Align::Right),
    ]);
    for row in &rows {
        let (most, most_ns) = match &row.most {
            Some((cause, ns)) => (cause.to_string(), ms(*ns)),
            None => ("-".to_owned(), "-".to_owned()),
        };
        table.row(vec![
            row.stage.to_string(),
            row.workspace.clone(),
            row.builds.to_string(),
            row.steps.to_string(),
            row.late.to_string(),
            ms(row.total_ns),
            ms(row.longest_ns),
            most,
            most_ns,
        ]);
    }
    out.push_str(&table.render());
    out.push_str(&wrap(
        "\nEvery late step, by workspace, round and stage, with what its stretch from ready to \
         start was spent on:\n",
    ));
    let mut any = false;
    for build in builds {
        for placed in build.timeline.placed.iter().filter(|p| p.late.is_late()) {
            any = true;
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
            writeln!(
                out,
                "\n{}, {}: {}{whose}\n    ready at {} ms, {what} at {} ms: {} ms late{cpu}",
                build.name(),
                placed.stage,
                late.step,
                ms(late.allowed_ns),
                ms(late.at_ns),
                ms(late.past_ns())
            )
            .expect(WRITING);
            for (cause, ns) in &placed.parts {
                part_row(&mut out, *ns, cause);
            }
        }
    }
    if !any {
        out.push_str("\nNone.\n");
    }
    let before = builds
        .iter()
        .flat_map(|build| &build.timeline.placed)
        .filter(|placed| !placed.late.is_late())
        .count();
    writeln!(
        out,
        "\n{before} more step(s) were past the bound, but not late once their wait for a CPU is \
         taken off."
    )
    .expect(WRITING);
    render_idle(&mut out, builds);
    render_handoffs(&mut out, builds);
    render_insides(&mut out, builds);
    out.push_str(&wrap(
        "\nEach build's trace lines, its wait lines by kind, its blocking pool's threads as it \
         started and as it ended, which grew where a job found none idle and made one, and the \
         threads it started outside its pools and those still running as it ended:\n\n",
    ));
    let titles: Vec<String> = WaitKind::ALL.iter().map(ToString::to_string).collect();
    let mut columns = vec![("build", Align::Left), ("lines", Align::Right)];
    columns.extend(titles.iter().map(|title| (title.as_str(), Align::Right)));
    columns.extend([
        ("pool at start", Align::Right),
        ("pool at end", Align::Right),
        ("threads started", Align::Right),
        ("threads at end", Align::Right),
    ]);
    let mut table = Table::new(&columns);
    for build in builds {
        let mut row = vec![build.name(), build.timeline.lines.to_string()];
        row.extend(build.timeline.waits.iter().map(ToString::to_string));
        let pool = build.timeline.blocking_pool;
        row.extend([
            pool.map_or("-".to_owned(), |pool| pool.threads_at_start.to_string()),
            pool.map_or("-".to_owned(), |pool| pool.threads_at_end.to_string()),
        ]);
        let threads = build.timeline.threads;
        row.extend([
            threads.map_or("-".to_owned(), |threads| threads.started.to_string()),
            threads.map_or("-".to_owned(), |threads| threads.live_at_end.to_string()),
        ]);
        table.row(row);
    }
    out.push_str(&table.render());
    out.push_str(&crate::table::Terms::Timeline.line());
    out
}

/// core-nanoseconds as core-seconds.
fn core_s(core_ns: u128) -> String {
    format!("{:.2}", core_ns as f64 / 1e9)
}

/// the cores each build was given and where they sat idle, then the steps that waited while they
/// did, with what held each.
fn render_idle(out: &mut String, builds: &[Named<'_>]) {
    out.push_str(&wrap(
        "\nThe cores each build was given, and why the idle ones were: idle with nothing ready is \
         the plan's shape, which Cargo pays too; idle while a ready step hadn't started is the \
         build's own overhead, and the part of it on the critical path costs wall time.\n\n",
    ));
    let mut table = Table::new(&[
        ("build", Align::Left),
        ("cores", Align::Right),
        ("wall (s)", Align::Right),
        ("busy (core-s)", Align::Right),
        ("idle, none ready (core-s)", Align::Right),
        ("idle, work waiting (core-s)", Align::Right),
        ("on the path (core-s)", Align::Right),
    ]);
    for build in builds {
        table.row(match &build.timeline.idle {
            Some(idle) => vec![
                build.name(),
                idle.cores.to_string(),
                seconds(idle.wall_ns),
                core_s(idle.busy_ns),
                core_s(idle.shape_ns),
                core_s(idle.waiting_ns),
                core_s(idle.waiting_on_path_ns),
            ],
            None => vec![build.name(), "not recorded".to_owned()],
        });
    }
    out.push_str(&table.render());
    for build in builds {
        let Some(idle) = build
            .timeline
            .idle
            .as_ref()
            .filter(|idle| !idle.waiting.is_empty())
        else {
            continue;
        };
        writeln!(
            out,
            "\n{}: the steps that waited longest while cores sat idle",
            build.name()
        )
        .expect(WRITING);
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
            writeln!(
                out,
                "  {}{whose}{path}\n    ready at {} ms, started at {} ms: {} idle core-ms over its \
                 wait",
                waiting.step,
                ms(waiting.ready_ns),
                ms(waiting.start_ns),
                ms(u64::try_from(waiting.idle_ns).unwrap_or(u64::MAX))
            )
            .expect(WRITING);
            for (cause, ns) in &waiting.parts {
                part_row(out, *ns, cause);
            }
        }
    }
}

/// each build's gap to Cargo set against the handoffs on its critical path, then each handoff's
/// stretches with what held each.
fn render_handoffs(out: &mut String, builds: &[Named<'_>]) {
    out.push_str(&wrap(
        "\nEach build against Cargo, beside the handoffs on its critical path: the gap per handoff \
         against Shikumi's own time per handoff, from the program saying its output is written to \
         the dependent's start. What the handoffs don't cover is left to place elsewhere.\n\n",
    ));
    let gap = |timeline: &Timeline| {
        timeline
            .wall_ns
            .zip(timeline.cargo_ns)
            .map(|(wall, cargo)| i128::from(wall) - i128::from(cargo))
    };
    // a gap is only there to place where Shikumi was slower, so with no build slower than Cargo
    // the two columns that place it would hold nothing.
    let placed = builds
        .iter()
        .any(|build| gap(build.timeline).is_some_and(|gap| gap > 0));
    let mut columns = vec![
        ("build", Align::Left),
        ("against Cargo", Align::Left),
        ("handoffs", Align::Right),
        ("handoff median (ms)", Align::Right),
        ("shortest-longest (ms)", Align::Right),
        ("handoffs' sum (ms)", Align::Right),
    ];
    if placed {
        columns.extend([
            ("gap per handoff (ms)", Align::Right),
            ("left to place (ms)", Align::Right),
        ]);
    }
    let mut table = Table::new(&columns);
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
        // a faster build has nothing to spread over its handoffs or leave over.
        let (against, per, left) = match gap(timeline) {
            Some(gap) if gap > 0 => {
                let left = gap - i128::from(sum);
                (
                    against_cargo(gap),
                    match count {
                        0 => "-".to_owned(),
                        count => ms(u64::try_from(gap / count as i128).unwrap_or(u64::MAX)),
                    },
                    if left >= 0 {
                        ms(u64::try_from(left).unwrap_or(u64::MAX))
                    } else {
                        "none".to_owned()
                    },
                )
            }
            Some(gap) => (against_cargo(gap), "-".to_owned(), "-".to_owned()),
            None => ("not known".to_owned(), "-".to_owned(), "-".to_owned()),
        };
        let mut row = vec![
            build.name(),
            against,
            count.to_string(),
            median,
            spread,
            ms(sum),
        ];
        if placed {
            row.extend([per, left]);
        }
        table.row(row);
    }
    out.push_str(&table.render());
    for build in builds
        .iter()
        .filter(|build| !build.timeline.handoffs.is_empty())
    {
        writeln!(
            out,
            "\n{}: the handoffs on its critical path, in order",
            build.name()
        )
        .expect(WRITING);
        for handoff in &build.timeline.handoffs {
            let written = match handoff.written {
                Written::ToolExit => "its tool exited",
                Written::MetadataRead => {
                    "rustc's notice of its metadata was read (the time from rustc writing it to \
                     the read isn't seen)"
                }
                Written::StepEnd => "its step ended (its program said nothing of its tool)",
            };
            writeln!(
                out,
                "  {} to {}\n    {written} at {} ms\n    released {} ms after, ready {} ms after \
                 that, started {} ms after that",
                handoff.from,
                handoff.to,
                ms(handoff.written_ns),
                ms(handoff.released_ns - handoff.written_ns),
                ms(handoff.ready_ns - handoff.released_ns),
                ms(handoff.start_ns - handoff.ready_ns)
            )
            .expect(WRITING);
            if let Some((read, said)) = handoff.release {
                part_row(
                    out,
                    said - read,
                    "the builder's release: copying the metadata and what rustc read",
                );
            }
            for (step, ns) in &handoff.after_written {
                part_row(out, *ns, format_args!("before the release: {step}"));
            }
            for (resource, ns) in &handoff.queued {
                part_row(out, *ns, format_args!("queued for {resource}"));
            }
            for (cause, ns) in &handoff.before_start {
                part_row(out, *ns, format_args!("before the start: {cause}"));
            }
        }
    }
}

/// each build's critical path inside its units, after the handoff into each: every unit whose
/// stretch queued for a resource 1 ms or more, and the path's last unit whatever it queued, each
/// with its steps, its queues and the remainder neither covers.
fn render_insides(out: &mut String, builds: &[Named<'_>]) {
    for build in builds {
        let insides = &build.timeline.insides;
        let last = insides.len().saturating_sub(1);
        let shown: Vec<(usize, &Inside)> = insides
            .iter()
            .enumerate()
            .filter(|&(at, inside)| {
                at == last || inside.queued.iter().any(|&(_, ns)| ns >= 1_000_000)
            })
            .collect();
        if shown.is_empty() {
            continue;
        }
        writeln!(
            out,
            "\n{}: the critical path inside its units, after the handoff into each: each unit \
             that queued 1 ms or more on it, and its last unit",
            build.name()
        )
        .expect(WRITING);
        for (_, inside) in shown {
            writeln!(
                out,
                "  {} from {} to {} ms, {} ms",
                inside.unit,
                ms(inside.from_ns),
                ms(inside.to_ns),
                ms(inside.to_ns.saturating_sub(inside.from_ns))
            )
            .expect(WRITING);
            for (resource, ns) in &inside.queued {
                part_row(out, *ns, format_args!("queued for {resource}"));
            }
            for (step, ns) in &inside.steps {
                part_row(out, *ns, step);
            }
            part_row(
                out,
                inside.remainder_ns,
                "remainder: between its steps, asking for nothing",
            );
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
    fn trace(start: u64, waits: &[Line]) -> Vec<Line> {
        let mut lines = vec![
            planning(),
            state(start * MS, vec![crate::trace_text::after(0)]),
        ];
        lines.extend_from_slice(waits);
        shikumi_trace::read(&crate::trace_text::trace(1, &lines)).unwrap()
    }

    /// the build's planning span, to 10 ms.
    fn planning() -> Line {
        crate::trace_text::started(shikumi_trace::Step::Planning, None, (0, 10 * MS))
    }

    /// a state step of task 1 from `start_ns`, 1 ms long, released by `released`.
    fn state(start_ns: u64, released: Vec<shikumi_trace::Release>) -> Line {
        let stretch = (start_ns, start_ns + MS);
        let span = crate::trace_text::span(shikumi_trace::Step::State, None, stretch, released);
        Line::Span(span.with_task(Some(1)))
    }

    fn timeline(lines: &[Line]) -> Timeline {
        Timeline::of(lines, &crate::steps::spans(lines))
    }

    /// the report's opening paragraph as its words with one space between, after checking it's
    /// wrapped to a terminal's width.
    fn opening(report: &str) -> String {
        let paragraph = report.split("\n\n").next().unwrap();
        assert!(
            paragraph
                .lines()
                .all(|line| line.chars().count() <= crate::table::WIDTH),
            "the opening isn't wrapped to the terminal's width:\n{paragraph}"
        );
        paragraph.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    // a step whose data was there at 10 ms, which asked for its admission at 30 ms and started as
    // it was granted, asked late and started on time: the opening counts it as an ask, not as a
    // step started late.
    #[test]
    fn a_late_ask_is_counted_as_an_ask() {
        let queued = shikumi_trace::Release::Queued {
            resource: shikumi_trace::Resource::Admission,
            asked_ns: 30 * MS,
            granted_ns: 30 * MS,
            asked_runtime_thread: None,
            granted_runtime_thread: None,
        };
        let text = crate::trace_text::trace(
            1,
            &[
                planning(),
                state(30 * MS, vec![crate::trace_text::after(0), queued]),
            ],
        );
        let lines = shikumi_trace::read(&text).unwrap();
        let asked = timeline(&lines);
        let report = render(&[Named {
            row: "cold",
            candidate: "c",
            round: 0,
            timeline: &asked,
        }]);
        let summary = opening(&report);
        assert!(
            summary.contains(
                "Across 1 Shikumi build(s), 0 step(s) started late and 1 asked for a resource late: \
                 20.0 ms from ready to start or ask in all"
            ),
            "{summary}"
        );
    }

    // a build's line saying its blocking pool's threads at its start and end shows both in the
    // build's row; one that doesn't say shows neither.
    #[test]
    fn a_build_s_blocking_pool_shows_its_threads_at_its_start_and_end() {
        let mut lines = trace(20, &[]);
        lines.push(Line::Build(shikumi_trace::BuildLine {
            blocking_pool: Some(shikumi_trace::BlockingPool {
                threads_at_start: 16,
                threads_at_end: 19,
            }),
            threads: Some(shikumi_trace::Threads {
                started: 3,
                live_at_start: 2,
                live_at_end: 1,
            }),
            ..shikumi_trace::BuildLine::default()
        }));
        let (said, unsaid) = (timeline(&lines), timeline(&lines[..lines.len() - 1]));
        let none = [0; WaitKind::ALL.len()];
        let report = render(&[
            Named {
                row: "cold",
                candidate: "c",
                round: 0,
                timeline: &said,
            },
            Named {
                row: "cold",
                candidate: "c",
                round: 1,
                timeline: &unsaid,
            },
        ]);
        for cells in [
            row("cold c round 0", lines.len(), none, ["16", "19", "3", "1"]),
            row(
                "cold c round 1",
                lines.len() - 1,
                none,
                ["-", "-", "-", "-"],
            ),
        ] {
            let cells: Vec<&str> = cells.iter().map(String::as_str).collect();
            assert!(has_row(&report, &cells), "{cells:?}\n{report}");
        }
    }

    /// a build's row of the lines table: its name, its lines in all, its wait lines by their
    /// kind's place in [`WaitKind::ALL`], and its pools' four cells.
    fn row(
        name: &str,
        lines: usize,
        waits: [usize; WaitKind::ALL.len()],
        pool: [&str; 4],
    ) -> Vec<String> {
        let mut cells = vec![name.to_owned(), lines.to_string()];
        cells.extend(waits.map(|count| count.to_string()));
        cells.extend(pool.map(str::to_owned));
        cells
    }

    /// whether `report` has a table row whose cells, split where two or more spaces part them,
    /// are `cells`.
    fn has_row(report: &str, cells: &[&str]) -> bool {
        report.lines().any(|line| {
            line.split("  ")
                .map(str::trim)
                .filter(|cell| !cell.is_empty())
                .eq(cells.iter().copied())
        })
    }

    // a person reads, from the trace's lines alone: a summary naming the late stage, the time and
    // what held it, each workspace's late step in its stage beside the other workspace's row, its
    // time placed on the lock and the job it was spent on with the rest unaccounted, and the
    // build's lines counted by kind.
    #[test]
    fn a_late_step_reads_by_stage_and_workspace_with_its_parts() {
        let held = trace(
            30,
            &[
                crate::trace_text::waited(
                    shikumi_trace::WaitKind::Job,
                    Some(("crates/engine/src/ingest.rs", 312)),
                    None,
                    Some(1),
                    (10 * MS, 10 * MS, 25 * MS),
                ),
                crate::trace_text::waited(
                    shikumi_trace::WaitKind::Lock,
                    None,
                    Some("/state/ingest.lock"),
                    Some(1),
                    (12 * MS, 12 * MS, 22 * MS),
                ),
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
        assert!(
            report.ends_with(&crate::table::Terms::Timeline.line()),
            "the timeline doesn't say where its terms are defined"
        );
        let summary = opening(&report);
        for expected in [
            "Across 2 Shikumi build(s), 1 step(s) started late and 0 asked for a resource late: \
             20.0 ms from ready to start or ask in all, 5.0 ms of it with no trace line to place \
             it.",
            "The latest stage was start in the cold workspace: 1 late step(s), 20.0 ms, the \
             longest 20.0 ms.",
            "Most of it, 10.0 ms, went to lock: /state/ingest.lock, from an unnamed call.",
        ] {
            assert!(summary.contains(expected), "no {expected:?} in:\n{summary}");
        }
        assert!(
            has_row(
                &report,
                &[
                    "start",
                    "cold",
                    "1",
                    "2",
                    "1",
                    "20.0",
                    "20.0",
                    "lock: /state/ingest.lock, from an unnamed call",
                    "10.0"
                ]
            ),
            "{report}"
        );
        assert!(
            has_row(
                &report,
                &["start", "no-op", "1", "2", "0", "0.0", "0.0", "-", "-"]
            ),
            "{report}"
        );
        let cells = row(
            "cold c round 0",
            5,
            [1, 1, 0, 0, 0, 0],
            ["-", "-", "-", "-"],
        );
        let cells: Vec<&str> = cells.iter().map(String::as_str).collect();
        assert!(has_row(&report, &cells), "{cells:?}\n{report}");
        for expected in [
            "cold c round 0, start: state\n    ready at 10.0 ms, started at 30.0 ms: 20.0 ms late\n",
            "        10.0 ms  lock: /state/ingest.lock, from an unnamed call",
            "         5.0 ms  job: running, from crates/engine/src/ingest.rs:312",
            "         5.0 ms  unaccounted",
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
        let compile = shikumi_trace::Step::Compile;
        let text = crate::trace_text::trace(
            1,
            &[
                crate::trace_text::started(compile, Some("a"), (0, 10 * MS)),
                crate::trace_text::started(compile, Some("b"), (6 * MS, 16 * MS)),
            ],
        );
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
        assert!(
            has_row(
                &report,
                &["no-op c round 0", "not known", "0", "-", "-", "0.0"]
            ),
            "{report}"
        );
        assert!(
            has_row(
                &report,
                &[
                    "cold c round 0",
                    "2",
                    "0.02",
                    "0.02",
                    "0.01",
                    "0.01",
                    "0.01"
                ]
            ),
            "{report}"
        );
        assert!(
            has_row(&report, &["no-op c round 0", "not recorded"]),
            "{report}"
        );
        for expected in [
            "  compile of b, on the critical path\n    ready at 0.0 ms, started at 6.0 ms: 6.0 idle \
             core-ms over its wait\n",
            "         6.0 ms  unaccounted",
        ] {
            assert!(report.contains(expected), "no {expected:?} in:\n{report}");
        }
    }

    // a person reads a build's gap to Cargo beside its handoffs, its direction in words: a's tool
    // exits at 8 ms, its output is added by 10 and b starts at 13; the build took 5 ms longer
    // than Cargo's, which the one handoff's 5 ms accounts for, with nothing left to place. the
    // summary says the same.
    #[test]
    fn a_build_s_gap_reads_beside_its_handoffs_and_their_stretches() {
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
            irreproducible: None,
            height: None,
            started: None,
            lookups: Vec::new(),
        });
        let after = |step, unit, stretch, span| {
            let released = vec![crate::trace_text::after(span)];
            Line::Span(crate::trace_text::span(step, Some(unit), stretch, released))
        };
        use shikumi_trace::Step::{Compile, OutputAdd};
        let text = crate::trace_text::trace(
            1,
            &[
                crate::trace_text::started(Compile, Some("a"), (0, 8 * MS)),
                after(OutputAdd, "a", (8 * MS, 10 * MS), 0),
                after(Compile, "b", (13 * MS, 20 * MS), 1),
                unit,
            ],
        );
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
        assert!(
            opening(&report).contains(
                "Against Cargo, the cold c round 0 build was slower by 5.0 ms; the 1 handoff(s) \
                 on its critical path took 5.0 ms."
            ),
            "{report}"
        );
        assert!(
            has_row(
                &report,
                &[
                    "cold c round 0",
                    "slower by 5.0 ms",
                    "1",
                    "5.0",
                    "5.0-5.0",
                    "5.0",
                    "5.0",
                    "0.0"
                ]
            ),
            "{report}"
        );
        for expected in [
            "  a to b\n    its tool exited at 8.0 ms\n    released 2.0 ms after, ready 0.0 ms after \
             that, started 3.0 ms after that\n",
            "         2.0 ms  before the release: output-add",
            "         3.0 ms  before the start: unaccounted",
        ] {
            assert!(report.contains(expected), "no {expected:?} in:\n{report}");
        }
        let words = report.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            words.contains("from ready to start was spent on: None."),
            "{report}"
        );
        let handoffs = report
            .split("the handoffs on its critical path, in order")
            .nth(1)
            .unwrap();
        assert!(
            handoffs
                .lines()
                .take_while(|line| !line.is_empty())
                .all(|line| line.chars().count() <= crate::table::WIDTH),
            "a handoff's line runs past the terminal's width:\n{handoffs}"
        );
        // a build faster than Cargo by more than a second says so in seconds, and has no gap to
        // spread over its handoffs or leave over.
        timeline.cargo_ns = Some(1030 * MS);
        let report = render(&[Named {
            row: "cold",
            candidate: "c",
            round: 0,
            timeline: &timeline,
        }]);
        assert!(
            has_row(
                &report,
                &[
                    "cold c round 0",
                    "faster by 1.00 s",
                    "1",
                    "5.0",
                    "5.0-5.0",
                    "5.0"
                ]
            ),
            "{report}"
        );
    }
}
