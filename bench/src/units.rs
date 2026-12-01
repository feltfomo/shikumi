//! tool time by how each unit ran: every kept Shikumi build of a job, its units' tool intervals
//! summed by the executor that ran them, by the work its program did and, in the owned sandbox, by
//! whether a unit's process was its pair's and whether it started from a session an earlier build
//! left, beside the build's memory word. a unit's line names no kind, so how it ran and the step
//! its spans time its program as, which the trace does type, are the key.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use shikumi_action::Work;
use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Line, Memory, Outcome, Run};

use crate::record::Record;

/// the units of one build that ran one way and did one work, and their tool's time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Group {
    pub run: Run,
    /// what the units' program did, by the step their spans time it as: none for units no span
    /// times a program of, as a derivation's builder runs inside the daemon's build step.
    pub work: Option<Work>,
    pub units: u32,
    /// those whose program said when its tool ran.
    pub timed: u32,
    pub tool_ns: u64,
}

/// one build's units by how they ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Units {
    /// none for a trace with no build line, or one whose build placed no work of its own.
    pub memory: Option<Memory>,
    /// one per way a unit ran, in [`order`]'s order.
    pub groups: Vec<Group>,
    /// nodes the engine wrote and outputs the action index reused.
    pub not_run: u32,
    pub failed: u32,
}

/// one kept build of a job, by the record it belongs to.
#[derive(Debug, Clone)]
pub struct Build {
    pub row: String,
    pub candidate: String,
    pub round: u32,
    pub units: Units,
}

/// the order groups print in, derivations first, and within a way of running by work. a new way
/// to run makes this match fail to compile rather than print in no particular place.
fn order(run: Run, work: Option<Work>) -> (u8, bool, bool, Option<Work>) {
    match run {
        Run::Derivation => (0, false, false, work),
        Run::OwnedSandbox { fused, seeded } => (1, fused, seeded, work),
    }
}

/// the work each unit's program did, by the program step its spans time. a unit with spans of two
/// works is refused, since its group would be whichever came last.
fn works(lines: &[Line]) -> Result<HashMap<&str, Work>, String> {
    let mut works = HashMap::new();
    for line in lines {
        let Line::Span(span) = line else { continue };
        let (Some(unit), Some(work)) = (span.unit(), Work::of_step(span.step())) else {
            continue;
        };
        if let Some(other) = works.insert(unit.as_str(), work)
            && other != work
        {
            return Err(format!("{unit}: its spans time both {other} and {work}"));
        }
    }
    Ok(works)
}

/// `lines`' units by how they ran and what they did, and the build's memory word.
pub fn of_lines(lines: &[Line]) -> Result<Units, String> {
    let works = works(lines)?;
    let mut units = Units {
        memory: None,
        groups: Vec::new(),
        not_run: 0,
        failed: 0,
    };
    for line in lines {
        match line {
            Line::Build(build) => units.memory = build.memory,
            Line::Unit(unit) => match &unit.outcome {
                Outcome::Ran { run, .. } => {
                    let work = works.get(unit.unit.as_str()).copied();
                    let at = match units
                        .groups
                        .iter()
                        .position(|group| group.run == *run && group.work == work)
                    {
                        Some(at) => at,
                        None => {
                            units.groups.push(Group {
                                run: *run,
                                work,
                                units: 0,
                                timed: 0,
                                tool_ns: 0,
                            });
                            units.groups.len() - 1
                        }
                    };
                    let group = &mut units.groups[at];
                    group.units += 1;
                    if let Some(tool) = unit.tool {
                        let took = tool.end_ns.checked_sub(tool.start_ns).ok_or_else(|| {
                            format!("{}: its tool ends before it starts", unit.unit)
                        })?;
                        group.timed += 1;
                        group.tool_ns += took;
                    }
                }
                Outcome::Reused | Outcome::Written => units.not_run += 1,
                Outcome::Failed { .. } => units.failed += 1,
            },
            _ => {}
        }
    }
    units
        .groups
        .sort_by_key(|group| order(group.run, group.work));
    Ok(units)
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, its units by how they
/// ran, in `records`' order. the traces are read and summed on the pool.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    let kept: Vec<Option<Build>> = records
        .par_iter()
        .map(|record| {
            let Some(kept) = crate::traces::kept(record, traces)? else {
                return Ok(None);
            };
            let units =
                of_lines(&kept.lines).map_err(|e| format!("{}: {e}", kept.path.display()))?;
            Ok(Some(Build {
                row: record.scenario().name().to_owned(),
                candidate: kept.candidate,
                round: record.iteration(),
                units,
            }))
        })
        .collect::<Result<_, String>>()?;
    Ok(kept.into_iter().flatten().collect())
}

/// the label a way of running and a work print under.
fn label(run: Run, work: Option<Work>) -> String {
    let run = match run {
        Run::Derivation => "derivation".to_owned(),
        Run::OwnedSandbox { fused, seeded } => format!(
            "owned sandbox, {}, {}",
            if fused { "fused" } else { "apart" },
            if seeded { "seeded" } else { "unseeded" }
        ),
    };
    match work {
        Some(work) => format!("{run}, {work}"),
        None => format!("{run}, no program span"),
    }
}

/// `values`' median, the lower middle one of an even count, and its range.
fn spread(mut values: Vec<u64>) -> Option<(u64, u64, u64)> {
    values.sort_unstable();
    Some((
        crate::verdict::median(&values)?,
        *values.first()?,
        *values.last()?,
    ))
}

/// each row's builds by candidate, in the order the job first ran each: their memory words, and
/// each way a unit ran as its units and its tool seconds, median and range over the builds that
/// ran a unit that way, with how many did.
pub fn render(builds: &[Build]) -> String {
    let mut first_seen: Vec<(&str, &str)> = Vec::new();
    let mut by: BTreeMap<(&str, &str), Vec<&Units>> = BTreeMap::new();
    for build in builds {
        let key = (build.row.as_str(), build.candidate.as_str());
        if !by.contains_key(&key) {
            first_seen.push(key);
        }
        by.entry(key).or_default().push(&build.units);
    }
    let seconds = |ns: u64| ns as f64 / 1e9;
    let mut out = String::from(
        "row candidate: builds, memory words; each way a unit ran: in how many builds, units and \
         tool seconds a build, median (min-max)\n",
    );
    for key in first_seen {
        let units = &by[&key];
        let mut words: BTreeMap<Option<Memory>, u32> = BTreeMap::new();
        for build in units {
            *words.entry(build.memory).or_default() += 1;
        }
        let words: Vec<String> = words
            .iter()
            .map(|(word, count)| match word {
                Some(word) => format!("{word} {count}"),
                None => format!("none {count}"),
            })
            .collect();
        out.push_str(&format!(
            "{} {}: {} builds, memory {}\n",
            key.0,
            key.1,
            units.len(),
            words.join(", ")
        ));
        let mut runs: Vec<(Run, Option<Work>)> = units
            .iter()
            .flat_map(|build| build.groups.iter().map(|group| (group.run, group.work)))
            .collect();
        runs.sort_by_key(|&(run, work)| order(run, work));
        runs.dedup();
        let totals = spread(
            units
                .iter()
                .map(|build| build.groups.iter().map(|group| group.tool_ns).sum())
                .collect(),
        );
        if let Some((median, min, max)) = totals {
            out.push_str(&format!(
                "  every unit: tool s {:.3} ({:.3}-{:.3})\n",
                seconds(median),
                seconds(min),
                seconds(max)
            ));
        }
        for (run, work) in runs {
            let groups: Vec<&Group> = units
                .iter()
                .filter_map(|build| {
                    build
                        .groups
                        .iter()
                        .find(|group| group.run == run && group.work == work)
                })
                .collect();
            let Some((units_median, units_min, units_max)) =
                spread(groups.iter().map(|group| u64::from(group.units)).collect())
            else {
                continue;
            };
            let Some((tool_median, tool_min, tool_max)) =
                spread(groups.iter().map(|group| group.tool_ns).collect())
            else {
                continue;
            };
            let untimed: u32 = groups.iter().map(|group| group.units - group.timed).sum();
            out.push_str(&format!(
                "  {}: in {} of {}; units {units_median} ({units_min}-{units_max}); tool s {:.3} \
                 ({:.3}-{:.3}); {untimed} units without a tool interval\n",
                label(run, work),
                groups.len(),
                units.len(),
                seconds(tool_median),
                seconds(tool_min),
                seconds(tool_max)
            ));
        }
        let not_run = spread(units.iter().map(|build| u64::from(build.not_run)).collect());
        let failed: u32 = units.iter().map(|build| build.failed).sum();
        if let Some((median, min, max)) = not_run {
            out.push_str(&format!(
                "  not run: {median} ({min}-{max}); failed: {failed}\n"
            ));
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use shikumi_trace::Step;

    pub(crate) const S: u64 = 1_000_000_000;

    // the unit lines the trace readers' tests plant, shared so each reader is fed the same lines.
    pub(crate) fn unit(name: &str, run: Option<(bool, bool)>, tool: Option<(u64, u64)>) -> Line {
        let outcome = match run {
            Some((fused, seeded)) => serde_json::json!({
                "kind": "ran",
                "run": {"executor": "owned-sandbox", "fused": fused, "seeded": seeded},
                "provenance": "asserted"
            }),
            None => serde_json::json!({"kind": "written"}),
        };
        let tool = tool.map(|(start, end)| serde_json::json!({"start_ns": start, "end_ns": end}));
        serde_json::from_value(serde_json::json!({
            "kind": "unit", "unit": name, "outcome": outcome, "tool": tool,
            "parts": [], "holds": [], "ran_out": null
        }))
        .unwrap()
    }

    pub(crate) fn derived(name: &str, tool: (u64, u64)) -> Line {
        serde_json::from_value(serde_json::json!({
            "kind": "unit", "unit": name,
            "outcome": {"kind": "ran", "run": {"executor": "derivation"}, "provenance": "asserted"},
            "tool": {"start_ns": tool.0, "end_ns": tool.1},
            "parts": [], "holds": [], "ran_out": null
        }))
        .unwrap()
    }

    pub(crate) fn reused(name: &str) -> Line {
        serde_json::from_value(serde_json::json!({
            "kind": "unit", "unit": name, "outcome": {"kind": "reused"},
            "tool": null, "parts": [], "holds": [], "ran_out": null
        }))
        .unwrap()
    }

    fn build(memory: &str) -> Line {
        serde_json::from_value(serde_json::json!({
            "kind": "build", "source_bytes_sent": 0, "output_bytes_sent": 0, "reused": null,
            "added": [], "handed": null, "copied": null, "installed": null, "held": [], "rooted": [], "memory": memory
        }))
        .unwrap()
    }

    /// a span of `step` for the unit `name`.
    fn span(name: &str, step: Step) -> Line {
        serde_json::from_value(serde_json::json!({
            "kind": "span", "step": step, "unit": name, "start_ns": 0, "end_ns": 1,
            "released": [{"kind": "start"}], "runtime_thread": null, "stopped": false
        }))
        .unwrap()
    }

    // a planted build's tool seconds come back summed by how each unit ran: seeded and unseeded
    // apart, a fused unit without a tool interval counted but not timed, a derivation's on its
    // own, and written and reused units outside every group.
    #[test]
    fn tool_seconds_are_summed_by_how_each_unit_ran() {
        let lines = [
            unit("a-0.1.0-codegen", Some((true, true)), Some((0, 2 * S))),
            unit("b-0.1.0-codegen", Some((true, true)), Some((S, 4 * S))),
            unit("a-0.1.0-test-lib", Some((false, true)), Some((0, 3 * S))),
            unit("c-0.1.0-metadata", Some((true, false)), None),
            unit("c-0.1.0-codegen", Some((true, false)), Some((S, 6 * S))),
            unit("d-0.1.0-metadata-node", None, None),
            reused("e-0.1.0-codegen"),
            derived("f-0.1.0-build-run", (0, S)),
            build("no-filesystem"),
        ];
        let units = of_lines(&lines).unwrap();
        let ran = |fused, seeded| Run::OwnedSandbox { fused, seeded };
        let group = |run, units, timed, tool_ns| Group {
            run,
            work: None,
            units,
            timed,
            tool_ns,
        };
        assert_eq!(units.memory, Some(Memory::NoFilesystem));
        assert_eq!(
            units.groups,
            [
                group(Run::Derivation, 1, 1, S),
                group(ran(false, true), 1, 1, 3 * S),
                group(ran(true, false), 2, 1, 5 * S),
                group(ran(true, true), 2, 2, 5 * S),
            ]
        );
        assert_eq!((units.not_run, units.failed), (2, 0));
    }

    // units that ran the same way are told apart by the work their spans time their program as,
    // so apart units with no tool interval show whether they're unpacks, which run no tool, or
    // compiles that should have said when theirs ran.
    #[test]
    fn units_that_ran_one_way_are_grouped_by_their_work() {
        let apart = Some((false, false));
        let lines = [
            span("a-0.1.0-src", Step::SandboxSetup),
            span("a-0.1.0-src", Step::Unpack),
            unit("a-0.1.0-src", apart, None),
            span("b-0.1.0-src", Step::Unpack),
            unit("b-0.1.0-src", apart, None),
            span("a-0.1.0-build-script", Step::Link),
            unit("a-0.1.0-build-script", apart, Some((0, S))),
            span("a-0.1.0-codegen", Step::Compile),
            span("a-0.1.0-codegen", Step::Compile),
            unit("a-0.1.0-codegen", apart, None),
            unit("a-0.1.0-test-lib", apart, Some((0, 2 * S))),
        ];
        let units = of_lines(&lines).unwrap();
        let run = Run::OwnedSandbox {
            fused: false,
            seeded: false,
        };
        let group = |work, units, timed, tool_ns| Group {
            run,
            work,
            units,
            timed,
            tool_ns,
        };
        assert_eq!(
            units.groups,
            [
                group(None, 1, 1, 2 * S),
                group(Some(Work::Compile), 1, 0, 0),
                group(Some(Work::Link), 1, 1, S),
                group(Some(Work::Unpack), 2, 0, 0),
            ]
        );
    }

    // a unit whose spans time two different works would land in whichever group came last, so
    // it's refused by its name.
    #[test]
    fn a_unit_whose_spans_time_two_works_is_refused() {
        let error = of_lines(&[
            span("a-0.1.0-codegen", Step::Compile),
            span("a-0.1.0-codegen", Step::Unpack),
            unit("a-0.1.0-codegen", Some((false, false)), None),
        ])
        .unwrap_err();
        assert!(error.contains("a-0.1.0-codegen"), "{error}");
    }

    // a tool interval that ends before it starts is refused by its unit's name rather than summed
    // as a wrapped or zero time.
    #[test]
    fn a_tool_that_ends_before_it_starts_is_refused() {
        let error = of_lines(&[unit(
            "a-0.1.0-codegen",
            Some((true, true)),
            Some((2 * S, S)),
        )])
        .unwrap_err();
        assert!(error.contains("a-0.1.0-codegen"), "{error}");
    }

    // a row's builds by candidate come back as medians and ranges over the builds that ran a unit
    // each way, with the memory words counted and a way only some builds ran saying how many.
    #[test]
    fn a_row_s_builds_print_as_medians_and_ranges_by_candidate() {
        let seeded = Run::OwnedSandbox {
            fused: true,
            seeded: true,
        };
        let fresh = Run::OwnedSandbox {
            fused: true,
            seeded: false,
        };
        let build = |candidate: &str, memory, groups: Vec<Group>| Build {
            row: "edit".to_owned(),
            candidate: candidate.to_owned(),
            round: 0,
            units: Units {
                memory: Some(memory),
                groups,
                not_run: 4,
                failed: 0,
            },
        };
        let group = |run, units, tool_s| Group {
            run,
            work: Some(Work::Compile),
            units,
            timed: units,
            tool_ns: tool_s * S,
        };
        let unpacks = Group {
            run: fresh,
            work: Some(Work::Unpack),
            units: 3,
            timed: 0,
            tool_ns: 0,
        };
        let builds = [
            build("disk", Memory::NoFilesystem, vec![group(seeded, 2, 4)]),
            build("memory", Memory::Used, vec![group(seeded, 2, 2)]),
            build("disk", Memory::NoFilesystem, vec![group(seeded, 2, 8)]),
            build(
                "disk",
                Memory::NoFilesystem,
                vec![group(fresh, 1, 1), unpacks, group(seeded, 2, 6)],
            ),
        ];
        let text = render(&builds);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[1..],
            [
                "edit disk: 3 builds, memory no-filesystem 3",
                "  every unit: tool s 7.000 (4.000-8.000)",
                "  owned sandbox, fused, unseeded, compile: in 1 of 3; units 1 (1-1); tool s \
                 1.000 (1.000-1.000); 0 units without a tool interval",
                "  owned sandbox, fused, unseeded, unpack: in 1 of 3; units 3 (3-3); tool s \
                 0.000 (0.000-0.000); 3 units without a tool interval",
                "  owned sandbox, fused, seeded, compile: in 3 of 3; units 2 (2-2); tool s 6.000 \
                 (4.000-8.000); 0 units without a tool interval",
                "  not run: 4 (4-4); failed: 0",
                "edit memory: 1 builds, memory used 1",
                "  every unit: tool s 2.000 (2.000-2.000)",
                "  owned sandbox, fused, seeded, compile: in 1 of 1; units 2 (2-2); tool s 2.000 \
                 (2.000-2.000); 0 units without a tool interval",
                "  not run: 4 (4-4); failed: 0",
            ]
        );
    }
}
