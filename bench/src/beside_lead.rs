//! `bar beside-lead`: a second worktree's timed build set beside its lead's, unit by unit:
//! whether the two made the unit into the same derivation, what the second's lookup found, and
//! whether the lead's records had committed before the second looked, with the gap, from a job's
//! kept traces.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use shikumi_trace::{Line, Lookup, LookupFound, Outcome};

use crate::record::{Record, Scenario};
use crate::traces::Lines;

/// one second worktree's timed build beside its lead's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beside {
    pub build: String,
    /// when the lead's records committed, on the machine's monotonic clock: its commit's end.
    /// none where the lead's trace doesn't say, as one from before builds said, or one that
    /// handed nothing over.
    pub lead_committed_ns: Option<u64>,
    /// each unit of the second build's, in its trace's order.
    pub units: Vec<UnitBeside>,
}

/// one unit of a second build, beside the lead's line for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitBeside {
    pub unit: String,
    pub ran: bool,
    pub derivation: Derivation,
    /// what the second's last lookup of it found; none where nothing looked it up.
    pub found: Option<LookupFound>,
    /// the second's last lookup's start less the lead's commit's end, so a lookup that began
    /// before the lead's records committed is negative; none where either isn't known.
    pub gap_ns: Option<i64>,
}

/// whether the second build made a unit into the derivation its lead made it into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Derivation {
    Same,
    Differs,
    /// one side gives none: a node, a unit the lead's trace doesn't name, or a trace from before
    /// lines said.
    Unknown,
}

/// `second` beside `lead`, as `build` names it. each unit is set beside by its last lookup,
/// the one its build acted on.
pub fn of(build: &str, second: Lines<'_>, lead: Lines<'_>) -> Beside {
    let (lead_start, lead) = (lead.started_ns, lead.lines);
    let (second_start, second) = (second.started_ns, second.lines);
    let lead_committed_ns = shikumi_trace::build_line(lead)
        .and_then(|build| build.records.as_ref())
        .map(|records| lead_start + records.commit.end_ns);
    let lead_derivations: HashMap<&str, &str> = lead
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some((unit.unit.as_str(), derivation(&unit.lookups)?)),
            _ => None,
        })
        .collect();
    let units = second
        .iter()
        .filter_map(|line| match line {
            Line::Unit(unit) => Some(unit),
            _ => None,
        })
        .map(|unit| {
            let last = unit.lookups.last();
            let derivation = match (
                derivation(&unit.lookups),
                lead_derivations.get(unit.unit.as_str()),
            ) {
                (Some(second), Some(lead)) if second == *lead => Derivation::Same,
                (Some(_), Some(_)) => Derivation::Differs,
                _ => Derivation::Unknown,
            };
            let looked_ns = last
                .and_then(|lookup| lookup.by_derivation.or(lookup.by_key))
                .map(|read| second_start + read.start_ns);
            let gap_ns = looked_ns
                .zip(lead_committed_ns)
                .map(|(looked, committed)| signed(looked) - signed(committed));
            UnitBeside {
                unit: unit.unit.as_str().to_owned(),
                ran: matches!(unit.outcome, Outcome::Ran { .. }),
                derivation,
                found: last.map(|lookup| lookup.found),
                gap_ns,
            }
        })
        .collect();
    Beside {
        build: build.to_owned(),
        lead_committed_ns,
        units,
    }
}

/// the derivation a unit's last lookup that had one was made for.
fn derivation(lookups: &[Lookup]) -> Option<&str> {
    lookups
        .iter()
        .rev()
        .find_map(|lookup| lookup.derivation.as_ref())
        .map(|derivation| derivation.as_str())
}

/// a monotonic-clock reading as a signed count, which every reading on a running machine fits.
fn signed(ns: u64) -> i64 {
    i64::try_from(ns).unwrap_or(i64::MAX)
}

/// every second-worktree row's timed build in `records` beside its lead, from the traces the job
/// kept in `traces`; a row whose trace or lead's trace wasn't kept is passed over.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Beside>, String> {
    let second: Vec<&Record> = records
        .iter()
        .filter(|record| record.scenario() == Scenario::SecondWorktreeCold)
        .collect();
    crate::traces::each_kept(&second, traces, |record, kept| {
        let lead = lead_of(&kept.path);
        if !lead.exists() {
            return Ok(None);
        }
        let lead = crate::traces::read_file(&lead)?;
        Ok(Some(of(&kept.build(record), kept.view(), lead.view())))
    })
}

/// where the bar keeps the first lead's trace beside a timed build's kept at `timed`.
fn lead_of(timed: &Path) -> PathBuf {
    let stem = timed.to_string_lossy();
    let stem = stem.strip_suffix(".jsonl").unwrap_or(&stem);
    crate::bar::lead_kept_as(stem, 0)
}

/// each build's counts, then each unit that ran, one line a unit.
pub fn render(builds: &[Beside]) -> String {
    let ms = |ns: i64| ns as f64 / 1e6;
    let mut out = String::new();
    for build in builds {
        let count = |keep: &dyn Fn(&UnitBeside) -> bool| {
            build.units.iter().filter(|unit| keep(unit)).count()
        };
        let derivations = |which| count(&|unit| unit.derivation == which);
        out.push_str(&format!(
            "{}: {} units, {} the same derivation as the lead's, {} another, {} unknown\n",
            build.build,
            build.units.len(),
            derivations(Derivation::Same),
            derivations(Derivation::Differs),
            derivations(Derivation::Unknown),
        ));
        let found = |which: Option<LookupFound>| count(&|unit| unit.found == which);
        out.push_str(&format!(
            "  found: {} by the action index, {} by source reads, {} written, {} missed, {} not looked up\n",
            found(Some(LookupFound::Action)),
            found(Some(LookupFound::SourceReads)),
            found(Some(LookupFound::Written)),
            found(Some(LookupFound::Missed)),
            found(None),
        ));
        match build.lead_committed_ns {
            Some(_) => out.push_str(&format!(
                "  looked after the lead's records committed: {}; before: {}; with no lookup: {}\n",
                count(&|unit| unit.gap_ns.is_some_and(|gap| gap >= 0)),
                count(&|unit| unit.gap_ns.is_some_and(|gap| gap < 0)),
                count(&|unit| unit.gap_ns.is_none()),
            )),
            None => out.push_str("  the lead's trace says no commit of its records\n"),
        }
        for unit in build.units.iter().filter(|unit| unit.ran) {
            let derivation = match unit.derivation {
                Derivation::Same => "the lead's derivation",
                Derivation::Differs => "another derivation than the lead's",
                Derivation::Unknown => "no derivation to set beside the lead's",
            };
            let found = unit.found.map_or("not looked up", LookupFound::as_str);
            let when = match unit.gap_ns {
                Some(gap) if gap >= 0 => {
                    format!(
                        "looked {:.3} ms after the lead's records committed",
                        ms(gap)
                    )
                }
                Some(gap) => format!(
                    "looked {:.3} ms before the lead's records committed",
                    ms(-gap)
                ),
                None => "with no lookup or commit to set beside each other".to_owned(),
            };
            out.push_str(&format!(
                "  {}: ran, {derivation}, {found}, {when}\n",
                unit.unit
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use shikumi_contract::Text;
    use shikumi_trace::{BuildLine, Committed, Header, Interval, Run, TraceVersion, UnitLine};

    use super::*;

    const MS: u64 = 1_000_000;

    fn header(monotonic_ms: u64) -> Line {
        Line::Header(Header {
            schema_version: TraceVersion,
            started_at_unix_ms: 1,
            started_at_monotonic_ns: monotonic_ms * MS,
        })
    }

    fn unit(name: &str, outcome: Outcome, lookups: Vec<Lookup>) -> Line {
        Line::Unit(UnitLine {
            unit: Text::new(name).unwrap(),
            outcome,
            tool: None,
            parts: Vec::new(),
            holds: Vec::new(),
            ran_out: None,
            irreproducible: None,
            height: None,
            started: None,
            lookups,
        })
    }

    fn lookup(derivation: &str, found: LookupFound, from_ms: u64) -> Lookup {
        Lookup {
            derivation: Some(Text::new(derivation).unwrap()),
            key: None,
            found,
            by_derivation: Some(Interval {
                start_ns: from_ms * MS,
                end_ns: from_ms * MS + 10,
            }),
            by_key: None,
        }
    }

    fn committed(from_ms: u64, to_ms: u64) -> Option<Committed> {
        Some(Committed {
            queued_ns: from_ms * MS,
            commit: Interval {
                start_ns: from_ms * MS,
                end_ns: to_ms * MS,
            },
        })
    }

    fn build(records: Option<Committed>) -> Line {
        Line::Build(BuildLine {
            records: records.map(Box::new),
            ..BuildLine::default()
        })
    }

    fn ran() -> Outcome {
        Outcome::Ran {
            run: Run::Derivation,
            provenance: shikumi_trace::Provenance::Built,
        }
    }

    // the lead's trace starts at 1000 ms on the machine's clock and commits its records from 400
    // to 500 ms in, so they're visible from 1500. the second's starts at 2000: unit a, made into
    // the lead's derivation, looks it up at 100 ms in, 600 ms after the commit, and finds it; b
    // is made into another derivation than the lead's and misses at 0 ms in, 500 after; c is the
    // second's alone, and nothing looked it up; d is made into the lead's derivation and misses
    // all the same. a lead that committed after the second looked gives a negative gap, and one
    // whose trace says no commit gives none.
    #[test]
    fn a_second_build_s_units_are_set_beside_its_lead_s_derivations_and_commit() {
        let lead = [
            header(1000),
            unit(
                "a",
                ran(),
                vec![lookup("/nix/store/a-a.drv", LookupFound::Missed, 5)],
            ),
            unit(
                "b",
                ran(),
                vec![lookup("/nix/store/b-b.drv", LookupFound::Missed, 5)],
            ),
            unit(
                "d",
                ran(),
                vec![lookup("/nix/store/d-d.drv", LookupFound::Missed, 5)],
            ),
            build(committed(400, 500)),
        ];
        let second = [
            header(2000),
            unit(
                "a",
                Outcome::Reused,
                vec![lookup("/nix/store/a-a.drv", LookupFound::Action, 100)],
            ),
            unit(
                "b",
                ran(),
                vec![lookup("/nix/store/b2-b.drv", LookupFound::Missed, 0)],
            ),
            unit("c", ran(), Vec::new()),
            unit(
                "d",
                ran(),
                vec![lookup("/nix/store/d-d.drv", LookupFound::Missed, 0)],
            ),
        ];
        let read = crate::traces::read_lines;
        let (second, lead) = (read(&second), read(&lead));
        let beside = of("round 0", second.view(), lead.view());
        let expected = |unit: &str, ran, derivation, found, gap_ns| UnitBeside {
            unit: unit.to_owned(),
            ran,
            derivation,
            found,
            gap_ns,
        };
        let ms = |ms: i64| ms * 1_000_000;
        assert_eq!(beside.lead_committed_ns, Some(1500 * MS));
        assert_eq!(
            beside.units,
            vec![
                expected(
                    "a",
                    false,
                    Derivation::Same,
                    Some(LookupFound::Action),
                    Some(ms(600))
                ),
                expected(
                    "b",
                    true,
                    Derivation::Differs,
                    Some(LookupFound::Missed),
                    Some(ms(500))
                ),
                expected("c", true, Derivation::Unknown, None, None),
                expected(
                    "d",
                    true,
                    Derivation::Same,
                    Some(LookupFound::Missed),
                    Some(ms(500))
                ),
            ]
        );
        let mut later = lead.lines.clone();
        later.pop();
        later.push(build(committed(3000, 3500)));
        let early = of("round 0", second.view(), read(&later).view());
        assert_eq!(early.units[0].gap_ns, Some(ms(2100 - 4500)));
        let unsaid = of(
            "round 0",
            second.view(),
            read(&[header(1000), build(None)]).view(),
        );
        assert!(unsaid.units.iter().all(|unit| unit.gap_ns.is_none()));
        let rendered = render(&[beside]);
        assert!(
            rendered.contains(
                "round 0: 4 units, 2 the same derivation as the lead's, 1 another, 1 unknown"
            ),
            "{rendered}"
        );
        assert!(
            rendered.contains(
                "b: ran, another derivation than the lead's, missed, looked 500.000 ms after the \
                 lead's records committed"
            ),
            "{rendered}"
        );
        let rendered = render(&[early]);
        assert!(
            rendered.contains("d: ran, the lead's derivation, missed, looked 2500.000 ms before"),
            "{rendered}"
        );
    }
}
