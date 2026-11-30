//! a cargo build's chain from its `--timings` report, as windows a record's CPU is read against: the
//! units the build's end waited on, one after another, each from when the one before it released
//! it to when it released the next, so the windows cover the build's wall once, end to end.

use std::fmt::Write as _;

use serde::Deserialize;

use super::breakdown::{cores, cores_text, seconds};
use super::{Breakdown, Edge, Record};

/// a unit as cargo 1.99's timing report embeds it, in the page's `UNIT_DATA` array (cargo 1.99.0,
/// src/cargo/core/compiler/timings.rs, `UnitData`), its times in seconds from the build's start.
#[derive(Debug, Clone, Deserialize)]
struct Unit {
    i: usize,
    name: String,
    target: String,
    start: f64,
    duration: f64,
    #[serde(default)]
    unblocked_units: Vec<usize>,
    #[serde(default)]
    unblocked_rmeta_units: Vec<usize>,
    /// a compile's frontend and codegen, each from the unit's own start; a unit cargo doesn't split
    /// has none.
    #[serde(default)]
    sections: Option<Vec<(String, Section)>>,
}

#[derive(Debug, Clone, Deserialize)]
struct Section {
    end: f64,
}

impl Unit {
    fn end(&self) -> f64 {
        self.start + self.duration
    }

    /// when this unit let `next` start: its whole build's end for a unit that waits for it all,
    /// else, for one that waits only for its metadata, its frontend's end.
    fn released(&self, next: usize) -> Option<f64> {
        if self.unblocked_units.contains(&next) {
            return Some(self.end());
        }
        if !self.unblocked_rmeta_units.contains(&next) {
            return None;
        }
        let frontend = self
            .sections
            .iter()
            .flatten()
            .find(|(name, _)| name == "frontend")
            .map_or(self.duration, |(_, section)| section.end);
        Some(self.start + frontend)
    }

    fn label(&self) -> String {
        match self.target.trim() {
            "" => self.name.clone(),
            target => format!("{} {target}", self.name),
        }
    }
}

/// the report's units, read from the page cargo writes.
fn units(report: &str) -> Result<Vec<Unit>, String> {
    const START: &str = "const UNIT_DATA = ";
    let at = report
        .find(START)
        .ok_or("the report has no UNIT_DATA, as cargo 1.99's timing page carries")?
        + START.len();
    let rest = &report[at..];
    let end = rest
        .find(";\n")
        .ok_or("the report's UNIT_DATA has no end")?;
    serde_json::from_str(&rest[..end]).map_err(|e| format!("reading the report's UNIT_DATA: {e}"))
}

/// the build's chain as windows on the record's clock, the report's start placed at `origin_ns`:
/// from the last unit to end, back through whichever unit released each latest, then cut at each
/// release. the first window runs from the build's start to the first chain unit's release, so it
/// holds the units the chain's first one waited beside.
pub fn chain(report: &str, origin_ns: u64) -> Result<Vec<(String, u64, u64)>, String> {
    let units = units(report)?;
    let Some(last) = units.iter().max_by(|a, b| a.end().total_cmp(&b.end())) else {
        return Ok(Vec::new());
    };
    // each chain unit, from the last back, with when the one before it released it.
    let mut links: Vec<(&Unit, f64)> = Vec::new();
    let mut at = last;
    loop {
        let before = units
            .iter()
            .filter_map(|unit| unit.released(at.i).map(|released| (unit, released)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        match before {
            Some((unit, released)) => {
                links.push((at, released));
                at = unit;
            }
            None => {
                links.push((at, 0.0));
                break;
            }
        }
    }
    links.reverse();
    let ns = |seconds: f64| origin_ns + (seconds * 1e9).round() as u64;
    let mut windows = Vec::with_capacity(links.len());
    for (index, (unit, from)) in links.iter().enumerate() {
        let to = links
            .get(index + 1)
            .map_or(unit.end(), |(_, released)| *released);
        windows.push((unit.label(), ns(*from), ns(to)));
    }
    Ok(windows)
}

/// the chain of the build `report` times, its start placed where the record's step `step` starts,
/// which the job marks just before it runs cargo.
pub fn chain_in(
    record: &Record,
    report: &str,
    step: &str,
) -> Result<Vec<(String, u64, u64)>, String> {
    let origin = record
        .steps
        .iter()
        .find(|line| line.mark.edge == Edge::Start && line.mark.name.as_str() == step)
        .ok_or_else(|| format!("the record has no step {step:?} to place the report's start at"))?
        .at_ns;
    chain(report, origin)
}

/// the chain's windows against the command's CPU, each with the cores it kept busy and the core
/// seconds it left idle of the record's CPUs, then the whole chain's.
pub fn render_chain(breakdown: &Breakdown, windows: &[(String, u64, u64)], cpus: u32) -> String {
    let (steps, uncovered) = breakdown.spans(windows);
    let idle = |cpu_ns: f64, wall_ns: u64| f64::from(cpus) * wall_ns as f64 - cpu_ns;
    let mut text = String::from(
        "\nthe build's chain, each unit from when the one before released it, with the command's CPU:\n    wall s        CPU s   cores  idle core-s  unit\n",
    );
    let (mut wall_ns, mut cpu_ns) = (0, 0.0);
    for step in &steps {
        let wall = step.to_ns - step.from_ns;
        wall_ns += wall;
        cpu_ns += step.command_ns;
        writeln!(
            text,
            "{:>10} {:>12} {:>7} {:>12}  {}",
            seconds(i128::from(wall)),
            seconds(step.command_ns as i128),
            cores_text(cores(step.command_ns, wall)),
            seconds(idle(step.command_ns, wall) as i128),
            step.name
        )
        .unwrap();
    }
    writeln!(
        text,
        "{:>10} {:>12} {:>7} {:>12}  the chain, of {cpus} CPUs",
        seconds(i128::from(wall_ns)),
        seconds(cpu_ns as i128),
        cores_text(cores(cpu_ns, wall_ns)),
        seconds(idle(cpu_ns, wall_ns) as i128)
    )
    .unwrap();
    writeln!(
        text,
        "{:>10} {:>12} {:>7} {:>12}  remainder: the command's CPU outside the chain",
        "",
        seconds(uncovered as i128),
        "",
        ""
    )
    .unwrap();
    text
}

#[cfg(test)]
mod tests {
    use super::super::breakdown;
    use super::super::fixtures::*;
    use super::*;

    fn unit(
        i: usize,
        name: &str,
        start: f64,
        duration: f64,
        full: &[usize],
        rmeta: &[usize],
    ) -> String {
        format!(
            r#"{{"i":{i},"name":"{name}","version":"1.0.0","mode":"todo","target":"","features":[],"start":{start},"duration":{duration},"unblocked_units":{full:?},"unblocked_rmeta_units":{rmeta:?},"sections":[["frontend",{{"start":0.0,"end":{frontend}}}],["codegen",{{"start":{frontend},"end":{duration}}}]]}}"#,
            frontend = duration / 2.0
        )
    }

    // a binary that waits for a library's whole build, which waited for another's metadata, beside
    // a unit the chain doesn't wait on: the windows follow the chain back from the last end, cut at
    // each release, the metadata's at its frontend's end, and cover the build's wall once.
    #[test]
    fn a_report_s_chain_is_cut_at_each_release() {
        let report = format!(
            "<script>\nconst UNIT_DATA = [{}];\nconst CONCURRENCY_DATA = [];\n",
            [
                unit(0, "core", 0.0, 0.4, &[], &[1]),
                unit(1, "lib", 0.2, 0.6, &[2], &[]),
                unit(2, "bin", 0.8, 0.4, &[], &[]),
                unit(3, "beside", 0.0, 0.9, &[], &[]),
            ]
            .join(",")
        );
        let windows = chain(&report, 100 * MS).unwrap();
        assert_eq!(
            windows,
            [
                ("core".to_owned(), 100 * MS, 300 * MS),
                ("lib".to_owned(), 300 * MS, 900 * MS),
                ("bin".to_owned(), 900 * MS, 1300 * MS),
            ]
        );
    }

    // the chain read against a record whose command spends 2 ticks every 100 ms, the report's start
    // placed at the step the job marked: each unit gets the CPU of its own window, the three
    // windows add up to the chain's, and the render says each and the whole.
    #[test]
    fn a_record_s_cpu_is_read_along_the_chain() {
        let mut plan = Plan::new(15);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 2);
        plan.line(mark(100, Edge::Start, "build"));
        let record = plan.record();
        let report = format!(
            "const UNIT_DATA = [{}];\n",
            [
                unit(0, "core", 0.0, 0.4, &[], &[1]),
                unit(1, "lib", 0.2, 0.6, &[2], &[]),
                unit(2, "bin", 0.8, 0.4, &[], &[]),
            ]
            .join(",")
        );
        let windows = chain_in(&record, &report, "build").unwrap();
        let broken = breakdown(&record, SECOND);
        let (steps, _) = broken.spans(&windows);
        let ticks: Vec<u64> = steps
            .iter()
            .map(|step| (step.command_ns / TICK_NS as f64).round() as u64)
            .collect();
        assert_eq!(ticks, [4, 12, 8]);
        let text = render_chain(&broken, &windows, 2);
        assert!(
            text.contains("1.200        0.240    0.20        2.160  the chain, of 2 CPUs"),
            "{text}"
        );
        assert!(
            chain_in(&record, &report, "other")
                .unwrap_err()
                .contains("other")
        );
    }

    #[test]
    fn a_page_without_unit_data_is_refused() {
        assert!(chain("<html></html>", 0).unwrap_err().contains("UNIT_DATA"));
    }
}
