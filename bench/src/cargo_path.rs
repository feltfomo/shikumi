//! Cargo's critical path in one of a bar's builds, read from the report `cargo build --timings`
//! writes. Shikumi's path is held beside it, in the same terms where the report can say them.
//! docs/bench/bar.md, under Cargo's critical path, says where a bar takes it from. a line per build
//! lives beside the timing records, never in them.

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, contract_version};
use shikumi_trace::{Activity, Critical, Resource, Step};

use crate::record::{Candidate, Commit, Fixture, RunIdentity, Scenario, Selection, Stretch};

contract_version!(CargoPathVersion, 6, 1, reads_minors_from = 0);

/// the report's resolution: it writes seconds to two decimals, so every stretch of the path is to
/// 10 ms.
pub const RESOLUTION_NS: u64 = 10_000_000;

/// Cargo's critical path in one untimed `--timings` build of a bar's round.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(
    title = "Shikumi bench Cargo critical path",
    transform = shikumi_contract::require_all_properties
)]
pub struct CargoPath {
    schema_version: CargoPathVersion,
    /// the Shikumi commit whose harness ran the build.
    pub commit: Commit,
    /// which run of its campaign the build came from, from 0.
    pub repetition: u32,
    pub fixture: Fixture,
    pub selection: Selection,
    pub scenario: Scenario,
    pub candidate: Candidate,
    /// the round whose timed Cargo build this one follows.
    pub round: u32,
    /// the untimed build's wall time, from its command's start to its exit, which its path sums
    /// to. it's never the timed build's, which its row reports.
    pub wall_time_ns: u64,
    /// the report's resolution, which each of the path's stretches is to.
    pub resolution_ns: u64,
    /// how many jobs Cargo ran at most, as its report says.
    pub jobs: u32,
    /// the path, summed by what it was spent on, in the trace's terms:
    /// - rustc's runs are the compile tool's.
    /// - a unit's wait between what let it start and its start, at an instant every job ran a
    ///   rustc, is the job slots held by those rustc runs.
    /// - the rest of that wait, and the wait before the first unit, is unrecorded. the report
    ///   doesn't name it: it's Cargo's own work, or a slot it hadn't given yet.
    /// - the time outside the report's clock, before it started and after the last unit, is
    ///   the end, which the report can't split.
    pub critical_path: Vec<Stretch>,
}

impl CargoPath {
    pub fn to_json_line(&self) -> String {
        let mut line = serde_json::to_string(self).expect("a Cargo path always serializes");
        line.push('\n');
        line
    }
}

/// the schema of one line of `--cargo-paths`.
pub fn cargo_path_schema() -> Schema {
    schemars::schema_for!(CargoPath)
}

/// what a bar's round knows of the build a path is of.
#[derive(Debug, Clone)]
pub struct Build<'a> {
    pub run: &'a RunIdentity,
    pub fixture: Fixture,
    pub selection: Selection,
    pub scenario: Scenario,
    pub candidate: Candidate,
    pub round: u32,
}

impl CargoPath {
    /// the path of `build`, from the report Cargo wrote, `html`, and the build's wall time.
    pub fn of(build: Build<'_>, html: &str, wall_time_ns: u64) -> Result<Self, ContractError> {
        let report = Report::read(html)?;
        Ok(Self {
            schema_version: CargoPathVersion,
            commit: build.run.commit.clone(),
            repetition: build.run.repetition,
            fixture: build.fixture,
            selection: build.selection,
            scenario: build.scenario,
            candidate: build.candidate,
            round: build.round,
            wall_time_ns,
            resolution_ns: RESOLUTION_NS,
            jobs: report.jobs,
            critical_path: report
                .path(wall_time_ns)
                .into_iter()
                .map(|(on, ns)| Stretch { on: on.into(), ns })
                .collect(),
        })
    }
}

/// one unit as the report has it. the report is Cargo's, not a contract of Shikumi's, so a field
/// this doesn't read is passed over.
#[derive(Debug, Deserialize)]
struct Unit {
    i: usize,
    start: f64,
    duration: f64,
    #[serde(default)]
    unblocked_units: Vec<usize>,
    #[serde(default)]
    unblocked_rmeta_units: Vec<usize>,
    /// null where Cargo has no sections for the unit, as for a test harness.
    #[serde(default)]
    sections: Option<Vec<(String, Section)>>,
}

#[derive(Debug, Deserialize)]
struct Section {
    end: f64,
}

/// a unit's run on Cargo's clock, in nanoseconds.
#[derive(Debug, Clone, Copy)]
struct Ran {
    start: u64,
    end: u64,
    /// when its metadata was written, which lets a unit unblocked by it start.
    metadata: Option<u64>,
}

/// the parts of a report the path is read from.
#[derive(Debug)]
struct Report {
    units: Vec<Ran>,
    /// for each unit, the unit whose end or metadata let it start, and when.
    released: Vec<Option<(usize, u64)>>,
    jobs: u32,
}

fn ns(seconds: f64) -> u64 {
    (seconds * 1e9).round().max(0.0) as u64
}

impl Report {
    /// reads the report Cargo 1.99.0 and 1.100.0 write (src/compiler/timings/). for each unit it
    /// names when rustc ran and which units its end, or its metadata, let start. it doesn't name
    /// when Cargo found a unit ready, what Cargo did between units, or what ran before its clock
    /// started or after its last unit.
    fn read(html: &str) -> Result<Self, ContractError> {
        let refuse = |detail: &str| ContractError::new(format!("Cargo's timing report {detail}"));
        let data = html
            .split_once("const UNIT_DATA = ")
            .ok_or_else(|| refuse("has no unit data"))?
            .1;
        let units: Vec<Unit> = serde_json::Deserializer::from_str(data)
            .into_iter()
            .next()
            .ok_or_else(|| refuse("has no unit data"))?
            .map_err(|error| refuse(&format!("has unit data that doesn't read: {error}")))?;
        let jobs = html
            .split_once("(jobs=")
            .and_then(|(_, rest)| rest.split_once(' '))
            .and_then(|(jobs, _)| jobs.parse().ok())
            .ok_or_else(|| refuse("doesn't say how many jobs it ran"))?;
        // a unit's number is its place in Cargo's whole graph, of which an incremental build's
        // report has only the units it ran, so it's mapped to the unit's place here.
        let place: std::collections::HashMap<usize, usize> = units
            .iter()
            .enumerate()
            .map(|(place, unit)| (unit.i, place))
            .collect();
        let of = |number: usize| {
            place
                .get(&number)
                .copied()
                .ok_or_else(|| refuse("unblocks a unit it doesn't have"))
        };
        let ran: Vec<Ran> = units
            .iter()
            .map(|unit| {
                let start = ns(unit.start);
                Ran {
                    start,
                    end: start + ns(unit.duration),
                    metadata: unit
                        .sections
                        .iter()
                        .flatten()
                        .find(|(name, _)| name == "frontend")
                        .map(|(_, section)| start + ns(section.end)),
                }
            })
            .collect();
        let mut released = vec![None; ran.len()];
        for (at, unit) in units.iter().enumerate() {
            for &next in &unit.unblocked_units {
                released[of(next)?] = Some((at, ran[at].end));
            }
            for &next in &unit.unblocked_rmeta_units {
                let metadata = ran[at]
                    .metadata
                    .ok_or_else(|| refuse("unblocks on a metadata it doesn't time"))?;
                released[of(next)?] = Some((at, metadata));
            }
        }
        Ok(Self {
            units: ran,
            released,
            jobs,
        })
    }

    /// the path from the unit that ended last back through whatever let each start, then the
    /// time outside the report's clock until `wall_ns`. it sums to `wall_ns`, or to the last
    /// unit's end if the clock's rounding puts that later.
    fn path(&self, wall_ns: u64) -> Vec<(Critical, u64)> {
        let mut spent: std::collections::BTreeMap<Critical, u64> = Default::default();
        let mut add = |on: Critical, ns: u64| {
            if ns > 0 {
                *spent.entry(on).or_default() += ns;
            }
        };
        let tool = Critical::Tool {
            step: Step::Compile,
        };
        let held = Critical::Held {
            resource: Resource::Core,
            activity: Activity::Tool,
        };
        let Some(last) = (0..self.units.len()).max_by_key(|&at| self.units[at].end) else {
            add(Critical::Ended, wall_ns);
            return spent.into_iter().collect();
        };
        add(
            Critical::Ended,
            wall_ns.saturating_sub(self.units[last].end),
        );
        let (mut at, mut until) = (last, self.units[last].end);
        loop {
            let unit = self.units[at];
            add(tool, until.min(unit.end).saturating_sub(unit.start));
            let ready = self.released[at].map_or(0, |(_, ready)| ready);
            let (busy, free) = self.busy(at, ready.min(unit.start), unit.start);
            add(held, busy);
            add(Critical::Unrecorded, free);
            match self.released[at] {
                // a unit started earlier than what released it, by the clock's rounding, goes
                // back no further than its start.
                Some((by, ready)) if self.units[by].start < unit.start => {
                    (at, until) = (by, ready.min(unit.start));
                }
                _ => break,
            }
        }
        spent.into_iter().collect()
    }

    /// of the time from `from` to `to`, the part every job ran a rustc other than `waiting`'s,
    /// and the rest.
    fn busy(&self, waiting: usize, from: u64, to: u64) -> (u64, u64) {
        let mut edges: Vec<(u64, i64)> = Vec::new();
        for (at, unit) in self.units.iter().enumerate() {
            let (start, end) = (unit.start.max(from), unit.end.min(to));
            if at != waiting && start < end {
                edges.push((start, 1));
                edges.push((end, -1));
            }
        }
        edges.sort_unstable();
        let (mut running, mut since, mut busy) = (0i64, from, 0);
        for (at, change) in edges {
            if running >= i64::from(self.jobs) {
                busy += at - since;
            }
            running += change;
            since = at;
        }
        if running >= i64::from(self.jobs) {
            busy += to - since;
        }
        (busy, (to - from) - busy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a report as Cargo 1.99.0 and 1.100.0 write one, cut to what the reader reads: its unit data,
    /// with the fields it passes over, and the line that says its jobs.
    fn report(jobs: u32, units: &str) -> String {
        format!(
            "<td>Max concurrency:</td><td>2 (jobs={jobs} ncpu=16)</td>\n\
             <script>\nconst UNIT_DATA = {units};\nconst CONCURRENCY_DATA = [];\n</script>"
        )
    }

    fn unit(i: usize, start: f64, duration: f64, unblocks: &[usize], metadata: &[usize]) -> String {
        format!(
            r#"{{"i": {i}, "name": "c{i}", "version": "0.1.0", "mode": "todo", "target": "",
                "features": [], "start": {start}, "duration": {duration},
                "unblocked_units": {unblocks:?}, "unblocked_rmeta_units": {metadata:?},
                "sections": [["frontend", {{"start": 0.0, "end": 0.1}}],
                             ["codegen", {{"start": 0.1, "end": {duration}}}]]}}"#
        )
    }

    fn spent(path: &[(Critical, u64)], on: Critical) -> u64 {
        path.iter()
            .find(|(found, _)| *found == on)
            .map_or(0, |(_, ns)| *ns)
    }

    use crate::MS;

    // Cargo 1.99.0 and 1.100.0 write `"sections": null` for a unit it has no sections for, as for
    // the test harnesses a tests build runs, and the report still reads: such a unit has no
    // metadata time.
    #[test]
    fn a_unit_without_sections_reads_as_one_with_no_metadata() {
        let without = r#"{"i": 1, "name": "c1", "version": "0.1.0", "mode": "test",
            "target": "", "features": [], "start": 0.5, "duration": 0.25,
            "unblocked_units": [], "unblocked_rmeta_units": [], "sections": null}"#;
        let units = format!("[{}, {without}]", unit(0, 0.0, 0.5, &[1], &[]));
        let read = Report::read(&report(1, &units)).unwrap();
        assert_eq!(read.units.len(), 2);
        assert_eq!(read.units[1].metadata, None);
        assert_eq!(read.units[1].end, 750 * MS);
    }

    // a unit let start by another's metadata, which waited while every job ran a rustc, waited
    // behind those rustc runs. its wait with a job free is Cargo's own, which the report doesn't
    // name. the path sums to the build's wall time.
    #[test]
    fn a_wait_while_every_job_runs_rustc_is_held_by_them() {
        // two jobs. c0 runs 0.05-0.45 s, and its metadata at 0.15 s unblocks c2. c1 runs
        // 0.15-0.35 s, so c2, ready at 0.15 s, finds both jobs running a rustc until 0.35 s, then
        // one free until it starts at 0.45 s, and runs to 0.65 s.
        let units = format!(
            "[{}, {}, {}]",
            unit(0, 0.05, 0.4, &[], &[2]),
            unit(1, 0.15, 0.2, &[], &[]),
            unit(2, 0.45, 0.2, &[], &[])
        );
        let path = Report::read(&report(2, &units)).unwrap().path(700 * MS);
        let tool = Critical::Tool {
            step: Step::Compile,
        };
        let held = Critical::Held {
            resource: Resource::Core,
            activity: Activity::Tool,
        };
        // c2's run, and c0's up to its metadata.
        assert_eq!(spent(&path, tool), 200 * MS + 100 * MS);
        // c2's wait while c0's and c1's rustc held both jobs, 0.15-0.35 s.
        assert_eq!(spent(&path, held), 200 * MS);
        // the rest of c2's wait, 0.35-0.45 s, with a job free, and the time before c0, the
        // first unit, started, 0-0.05 s: the report says nothing of either.
        assert_eq!(spent(&path, Critical::Unrecorded), 100 * MS + 50 * MS);
        assert_eq!(spent(&path, Critical::Ended), 50 * MS);
        assert_eq!(path.iter().map(|(_, ns)| ns).sum::<u64>(), 700 * MS);
    }

    // an incremental build's report numbers its units by their places in Cargo's whole graph, so
    // the numbers it has are sparse: the path is read the same.
    #[test]
    fn a_report_of_some_of_a_graph_s_units_reads_by_their_numbers() {
        let units = format!(
            "[{}, {}]",
            unit(7, 0.05, 0.4, &[], &[42]),
            unit(42, 0.25, 0.2, &[], &[])
        );
        let path = Report::read(&report(2, &units)).unwrap().path(500 * MS);
        let tool = Critical::Tool {
            step: Step::Compile,
        };
        // c42's run, from 0.25 s to 0.45 s, and c7's up to its metadata at 0.15 s.
        assert_eq!(spent(&path, tool), 200 * MS + 100 * MS);
        assert_eq!(path.iter().map(|(_, ns)| ns).sum::<u64>(), 500 * MS);
    }

    /// the page the toolchain's own Cargo writes for a build of two crates, as both readers read
    /// it. they're a library `a`, and a `b` that reads it, whose `code` is in `src/<file>`. Cargo
    /// runs rustc through a wrapper, which runs the shell's `after` once rustc has ended. `$crate`
    /// is the crate's name there, and `$shared/b-started` a file that's there once `b` has started.
    fn timed(file: &str, code: &str, after: &str) -> (Report, Vec<String>) {
        let root = std::env::var_os(shikumi_rust::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        let dir = shikumi_derivation::StoreDir::default();
        let toolchain = shikumi_rust::Toolchain::from_links(std::path::Path::new(&root), &dir)
            .expect("the toolchain directory reads");
        let work = tempfile::tempdir().unwrap();
        let ws = work.path().join("ws");
        for (name, file, code, deps) in [
            ("a", "lib.rs", "pub fn a() -> u64 { 1 }\n", ""),
            ("b", file, code, "a = { path = \"../a\" }\n"),
        ] {
            std::fs::create_dir_all(ws.join(name).join("src")).unwrap();
            std::fs::write(
                ws.join(name).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                     [dependencies]\n{deps}"
                ),
            )
            .unwrap();
            std::fs::write(ws.join(name).join("src").join(file), code).unwrap();
        }
        std::fs::write(
            ws.join("Cargo.toml"),
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"3\"\n",
        )
        .unwrap();
        let wrapper = work.path().join("wrapper");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\
                 shared='{}'\n\
                 for argument; do\n\
                 if [ \"$before\" = --crate-name ]; then crate=$argument; fi\n\
                 before=$argument\n\
                 done\n\
                 if [ \"$crate\" = b ]; then : > \"$shared/b-started\"; fi\n\
                 \"$@\" || exit\n\
                 {after}\n",
                work.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(
            &wrapper,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        // a home of its own, so no configuration of the machine's reaches the build, and a
        // jobserver of its own, whose one token past Cargo's is the second unit's.
        let built = std::process::Command::new(&toolchain.cargo)
            .args(["build", "--offline", "--timings", "-j2"])
            .current_dir(&ws)
            .env("CARGO_HOME", work.path().join("home"))
            .env("RUSTC_WRAPPER", &wrapper)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_BUILD_RUSTFLAGS")
            .env_remove("CARGO_MAKEFLAGS")
            .env_remove("MAKEFLAGS")
            .env_remove("MFLAGS")
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "{}",
            String::from_utf8_lossy(&built.stderr)
        );
        let html =
            std::fs::read_to_string(ws.join("target/cargo-timings/cargo-timing.html")).unwrap();
        let read = Report::read(&html).unwrap();
        assert_eq!((read.units.len(), read.jobs), (2, 2));
        // a binary's label has its target after its package's name.
        let chain = crate::cores::chain(&html, 0).unwrap();
        let names = chain
            .iter()
            .filter_map(|(label, ..)| label.split_whitespace().next())
            .map(str::to_owned)
            .collect();
        (read, names)
    }

    // the page the toolchain's own Cargo writes for a real build reads, with both readers, under
    // each toolchain the flake builds with, so a Cargo whose page has another shape fails here. a
    // library's metadata lets the crate that reads it start while its own code is still being made,
    // so either can end last, and the chain is of what the build's end waited on. each order is
    // forced. the tenth of a second each wrapper adds outlasts the page's rounding to a hundredth.
    #[test]
    fn a_real_build_s_timing_page_reads() {
        // `a` ends last, and nothing let it start. its wrapper takes the token Cargo holds for `b`,
        // which Cargo gives back only once it has recorded `b`'s end (Cargo 1.99.0 and 1.100.0,
        // src/compiler/job_queue/mod.rs, `handle_event` then `wait_for_events`).
        let (read, chain) = timed(
            "lib.rs",
            "pub fn b() -> u64 { a::a() + 1 }\n",
            "if [ \"$crate\" = a ]; then\n\
             until [ -e \"$shared/b-started\" ]; do sleep 0.01; done\n\
             pipe=${CARGO_MAKEFLAGS##*--jobserver-auth=}; pipe=${pipe%% *}\n\
             take=/proc/self/fd/${pipe%,*} give=/proc/self/fd/${pipe#*,}\n\
             dd bs=1 count=1 if=\"$take\" of=\"$give\" || exit\n\
             sleep 0.1\n\
             fi",
        );
        let (first, second) = if read.released[0].is_some() {
            (1, 0)
        } else {
            (0, 1)
        };
        let (by, at) = read.released[second].expect("one unit was let start by the other");
        assert_eq!(by, first);
        assert_eq!(
            Some(at),
            read.units[first].metadata,
            "the second library didn't start from the first's metadata"
        );
        assert_eq!(chain, ["a"]);

        // `b` ends last, since a binary links `a`'s code and so waits for its end.
        let (read, chain) = timed(
            "main.rs",
            "fn main() { println!(\"{}\", a::a()); }\n",
            "if [ \"$crate\" = b ]; then sleep 0.1; fi",
        );
        assert_eq!(read.released.iter().flatten().count(), 1);
        assert_eq!(chain, ["a", "b"]);
    }

    // a report that's missing what the path needs is refused, naming what it lacks.
    #[test]
    fn a_report_without_its_unit_data_or_jobs_is_refused() {
        let refused = Report::read("<html></html>").unwrap_err().to_string();
        assert!(refused.contains("no unit data"), "{refused}");
        let units = format!("[{}]", unit(0, 0.0, 0.1, &[], &[]));
        let without_jobs = report(1, &units).replace("(jobs=1 ", "(");
        let refused = Report::read(&without_jobs).unwrap_err().to_string();
        assert!(refused.contains("jobs"), "{refused}");
    }
}
