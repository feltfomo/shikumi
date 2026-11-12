//! the build trace, whose lines docs/explanation/architecture.md describes under Contracts. the
//! benchmark harness reads the same spans to fill a record's buckets, so a cost the product pays
//! can't hide from a measurement of it. times are nanoseconds on the monotonic clock, as offsets
//! from the trace's start, so a span recorded in another process on the same machine lines up
//! with the rest.
//!
//! [`Line`] is the contract's one definition: the schema is generated from it, and a trace is
//! read back, and checked, through it.

mod step;

use std::fmt;
use std::io;
use std::sync::{Arc, Mutex};

use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use shikumi_contract::{ContractError, Text, contract_version};

pub use shikumi_contract::Provenance;
pub use step::Step;

contract_version!(
    /// the trace contract's version.
    TraceVersion,
    3,
    1
);

/// where the trace's schema is tracked, from the repository's root.
pub const SCHEMA_PATH: &str = "crates/trace/schema/trace.schema.json";

/// nanoseconds on the monotonic clock. it's shared by every process on the machine, so a child can
/// report readings a parent's trace accepts, which `Instant` can't carry across a process.
pub fn monotonic_ns() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into the pointer, which points at a live local.
    // CLOCK_MONOTONIC exists on every platform Shikumi builds for, so it can't fail.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    debug_assert_eq!(status, 0, "CLOCK_MONOTONIC is always readable");
    u64::try_from(now.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(now.tv_nsec).unwrap_or(0)
}

/// milliseconds since the Unix epoch, for when a trace or a record started.
pub fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// which executor ran a unit. a backend never sees this; the trace does, so a profile can tell
/// the two apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum Executor {
    /// Shikumi ran the unit's program in its own sandbox and added the output by content.
    OwnedSandbox,
    /// the daemon built the unit's derivation in its sandbox.
    Derivation,
}

/// what a build did with one unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Outcome {
    /// an executor ran the unit and its output was added.
    Ran { run: Run, provenance: Provenance },
    /// the action index named an output the store still held, so nothing ran.
    Reused,
    /// an executor ran the unit and it failed.
    Failed { executor: Executor },
}

/// which executor ran a unit, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "executor", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Run {
    Derivation,
    OwnedSandbox {
        /// whether the unit's program ran as one process with its pair's: a metadata unit released
        /// when its codegen unit's process had written the metadata, or the codegen unit whose
        /// process that was. a pair that ran apart paid a second frontend pass.
        fused: bool,
        /// whether the unit's program started from an incremental session an earlier build left.
        /// a released metadata unit says no: its process is its codegen unit's, which says.
        seeded: bool,
    },
}

impl Run {
    pub fn executor(self) -> Executor {
        match self {
            Self::Derivation => Executor::Derivation,
            Self::OwnedSandbox { .. } => Executor::OwnedSandbox,
        }
    }
}

/// one line of a trace.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case")]
#[schemars(
    title = "Shikumi build trace line",
    transform = shikumi_contract::require_all_variant_properties
)]
pub enum Line {
    /// the first line, and only the first.
    Header(Header),
    /// one run of one step.
    Span(Span),
    /// what happened to one unit.
    Unit(UnitLine),
    /// what the whole build sent to the store, and what its kept incremental sessions took from
    /// their seeds, at most once, after the units: a session is kept after its unit's line, so no
    /// unit's line can say it.
    Build(BuildLine),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub schema_version: TraceVersion,
    /// when the trace started, in milliseconds since the Unix epoch.
    pub started_at_unix_ms: u64,
}

/// one run of a step. a step whose runs overlap, such as units compiling side by side, has a span
/// per run. it ends no earlier than it starts, which [`Span::new`] and reading one both check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "RawSpan", into = "RawSpan")]
pub struct Span {
    step: Step,
    unit: Option<Text>,
    start_ns: u64,
    end_ns: u64,
}

impl Span {
    pub fn new(
        step: Step,
        unit: Option<Text>,
        start_ns: u64,
        end_ns: u64,
    ) -> Result<Self, ContractError> {
        Self::try_from(RawSpan {
            step,
            unit,
            start_ns,
            end_ns,
        })
    }

    pub fn step(&self) -> Step {
        self.step
    }

    /// the unit the run was for; none for a step that serves the whole build, such as opening
    /// connections or one validity query over every unit.
    pub fn unit(&self) -> Option<&Text> {
        self.unit.as_ref()
    }

    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }

    pub fn end_ns(&self) -> u64 {
        self.end_ns
    }
}

/// a span as written, before its rule that it ends no earlier than it starts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
struct RawSpan {
    step: Step,
    /// the unit the run was for; null for a step that serves the whole build.
    #[serde(deserialize_with = "Option::deserialize")]
    unit: Option<Text>,
    /// when the run started, in nanoseconds after the trace started.
    start_ns: u64,
    /// when the run ended, in nanoseconds after the trace started.
    end_ns: u64,
}

impl TryFrom<RawSpan> for Span {
    type Error = ContractError;

    fn try_from(raw: RawSpan) -> Result<Self, Self::Error> {
        if raw.end_ns < raw.start_ns {
            return Err(ContractError::new(format!(
                "a {:?} span ends at {} ns, before it starts at {} ns",
                raw.step, raw.end_ns, raw.start_ns
            )));
        }
        Ok(Self {
            step: raw.step,
            unit: raw.unit,
            start_ns: raw.start_ns,
            end_ns: raw.end_ns,
        })
    }
}

impl From<Span> for RawSpan {
    fn from(span: Span) -> Self {
        Self {
            step: span.step,
            unit: span.unit,
            start_ns: span.start_ns,
            end_ns: span.end_ns,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnitLine {
    pub unit: Text,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = shikumi_contract::require_all_properties)]
pub struct BuildLine {
    /// NAR bytes of sources sent to the store.
    pub source_bytes_sent: u64,
    /// NAR bytes of unit outputs sent to the store, by re-addressing or adding them.
    pub output_bytes_sent: u64,
    /// the work products in the kept sessions that rustc took from their seeds rather than made
    /// again, which is what shows a seed was used, not only given; null for a build that keeps no
    /// sessions.
    #[serde(deserialize_with = "Option::deserialize")]
    pub reused: Option<u64>,
}

/// the published schema of one trace line.
pub fn line_schema() -> Schema {
    schemars::schema_for!(Line)
}

/// a trace's lines read back and checked against the rules that span lines: one header, first,
/// each unit's outcome at most once, and the build's line at most once.
pub fn read(text: &str) -> Result<Vec<Line>, ContractError> {
    let mut lines = Vec::new();
    let mut units = std::collections::HashSet::new();
    let mut build = false;
    for (number, line) in text.lines().enumerate() {
        let line: Line = serde_json::from_str(line)
            .map_err(|error| ContractError::new(format!("line {}: {error}", number + 1)))?;
        match (&line, number) {
            (Line::Header(_), 0) => {}
            (Line::Header(_), _) => {
                return Err(ContractError::new(format!(
                    "line {}: a trace has one header, on its first line",
                    number + 1
                )));
            }
            (_, 0) => {
                return Err(ContractError::new(
                    "line 1: a trace starts with its header".to_owned(),
                ));
            }
            (Line::Unit(unit), _) if !units.insert(unit.unit.as_str().to_owned()) => {
                return Err(ContractError::new(format!(
                    "line {}: unit {} has a second outcome",
                    number + 1,
                    unit.unit.as_str()
                )));
            }
            (Line::Build(_), _) if std::mem::replace(&mut build, true) => {
                return Err(ContractError::new(format!(
                    "line {}: a trace has one build line at most",
                    number + 1
                )));
            }
            _ => {}
        }
        lines.push(line);
    }
    if lines.is_empty() {
        return Err(ContractError::new(
            "a trace starts with its header".to_owned(),
        ));
    }
    Ok(lines)
}

/// a step that couldn't go into the trace: it ran before the trace started, which a span can't
/// say, so the step would vanish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceError(pub Step);

impl fmt::Display for TraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a {:?} step started before the trace did, so the trace can't place it",
            self.0
        )
    }
}

impl std::error::Error for TraceError {}

/// collects a build's spans and unit outcomes from any thread, against a start instant on the
/// monotonic clock. recording takes a lock for a push, so it costs a hot path little; nothing is
/// written until the build ends. a step that started before the trace is kept as an error rather
/// than clamped, since clamping it would hide exactly the bookkeeping a trace must not miss.
#[derive(Debug)]
pub struct Trace {
    start_ns: u64,
    started_at_unix_ms: u64,
    recorded: Mutex<Recorded>,
}

#[derive(Debug, Default)]
struct Recorded {
    spans: Vec<(Step, Option<UnitName>, u64, u64)>,
    units: Vec<(UnitName, Outcome)>,
    build: Option<BuildLine>,
    before_start: Option<Step>,
}

/// a unit's name as a trace records it: checked once, when the unit's handle is made, and shared
/// by every span recorded for it after, so recording one copies a pointer, not the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitName(Arc<Text>);

impl UnitName {
    pub fn new(name: impl Into<String>) -> Result<Self, ContractError> {
        Ok(Self(Arc::new(Text::new(name)?)))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for UnitName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// a finished trace: its header, spans and outcomes, ready to write or to bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct Finished {
    pub header: Header,
    pub spans: Vec<Span>,
    pub units: Vec<UnitLine>,
    /// none for a trace whose recorder had no whole build to say it of, such as an engine's own.
    pub build: Option<BuildLine>,
}

impl Trace {
    /// starts the trace now.
    pub fn start() -> Self {
        Self::starting_at(monotonic_ns())
    }

    /// starts the trace at a monotonic-clock reading taken earlier, such as the one a record's
    /// timer took.
    pub fn starting_at(start_ns: u64) -> Self {
        Self {
            start_ns,
            started_at_unix_ms: unix_ms(),
            recorded: Mutex::default(),
        }
    }

    fn recorded(&self) -> std::sync::MutexGuard<'_, Recorded> {
        self.recorded.lock().expect("no panic holds a trace's lock")
    }

    /// records one run of `step` between two monotonic-clock readings, for `unit` or for the
    /// whole build. readings can come from another process on this machine, since the clock is
    /// shared.
    pub fn record(&self, step: Step, unit: Option<&UnitName>, start_ns: u64, end_ns: u64) {
        let mut recorded = self.recorded();
        if start_ns < self.start_ns {
            recorded.before_start.get_or_insert(step);
            return;
        }
        recorded.spans.push((
            step,
            unit.cloned(),
            start_ns - self.start_ns,
            end_ns.max(start_ns) - self.start_ns,
        ));
    }

    /// times `run` as one run of `step` for the whole build.
    pub fn time<T>(&self, step: Step, run: impl FnOnce() -> T) -> T {
        let start = monotonic_ns();
        let value = run();
        self.record(step, None, start, monotonic_ns());
        value
    }

    /// times a future as one run of `step`, from its first poll to its completion, for `unit` or
    /// for the whole build.
    pub async fn time_async<T>(
        &self,
        step: Step,
        unit: Option<&UnitName>,
        run: impl Future<Output = T>,
    ) -> T {
        let start = monotonic_ns();
        let value = run.await;
        self.record(step, unit, start, monotonic_ns());
        value
    }

    /// records what happened to a unit.
    pub fn unit(&self, unit: &UnitName, outcome: Outcome) {
        self.recorded().units.push((unit.clone(), outcome));
    }

    /// records what the whole build sent and reused.
    pub fn build(&self, build: BuildLine) {
        self.recorded().build = Some(build);
    }

    /// the trace's lines, or the first step recorded as starting before it.
    pub fn finish(self) -> Result<Finished, TraceError> {
        let recorded = self
            .recorded
            .into_inner()
            .expect("no panic holds a trace's lock");
        if let Some(step) = recorded.before_start {
            return Err(TraceError(step));
        }
        let text = |name: UnitName| Arc::unwrap_or_clone(name.0);
        Ok(Finished {
            header: Header {
                schema_version: TraceVersion,
                started_at_unix_ms: self.started_at_unix_ms,
            },
            spans: recorded
                .spans
                .into_iter()
                .map(|(step, unit, start_ns, end_ns)| Span {
                    step,
                    unit: unit.map(text),
                    start_ns,
                    // recorded as no earlier than its start.
                    end_ns,
                })
                .collect(),
            units: recorded
                .units
                .into_iter()
                .map(|(unit, outcome)| UnitLine {
                    unit: text(unit),
                    outcome,
                })
                .collect(),
            build: recorded.build,
        })
    }
}

impl Finished {
    /// writes the trace as JSON lines: the header, the spans, the units, then the build's line.
    pub fn write(&self, out: &mut impl io::Write) -> io::Result<()> {
        let mut line = |line: &Line| {
            serde_json::to_writer(&mut *out, line).map_err(io::Error::from)?;
            out.write_all(b"\n")
        };
        line(&Line::Header(self.header.clone()))?;
        for span in &self.spans {
            line(&Line::Span(span.clone()))?;
        }
        for unit in &self.units {
            line(&Line::Unit(unit.clone()))?;
        }
        if let Some(build) = self.build {
            line(&Line::Build(build))?;
        }
        Ok(())
    }

    /// the wall time at least one span covers, in nanoseconds; the rest went to work no span
    /// names, such as scheduling and waiting.
    pub fn covered_ns(&self) -> u64 {
        let mut spans: Vec<(u64, u64)> =
            self.spans.iter().map(|s| (s.start_ns, s.end_ns)).collect();
        spans.sort_unstable();
        let (mut covered, mut reach) = (0, 0);
        for (start, end) in spans {
            let start = start.max(reach);
            if end > start {
                covered += end - start;
                reach = end;
            }
        }
        covered
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// one line of every kind, which the schema test walks: a kind added to [`Line`] without a
    /// line here leaves the schema with a kind this list lacks, and fails.
    fn one_of_each() -> Vec<Line> {
        let unit = Text::new("u0000").unwrap();
        vec![
            Line::Header(Header {
                schema_version: TraceVersion,
                started_at_unix_ms: 1,
            }),
            Line::Span(Span::new(Step::Compile, Some(unit.clone()), 1, 2).unwrap()),
            Line::Unit(UnitLine {
                unit,
                outcome: Outcome::Reused,
            }),
            Line::Build(BuildLine {
                source_bytes_sent: 1,
                output_bytes_sent: 2,
                reused: Some(3),
            }),
        ]
    }

    // the drift check proves the tracked file matches its generator, not that the generator
    // covers the definition: every kind of line the schema allows is one a trace writes, each
    // written line validates against it, and every step is in it.
    #[test]
    fn the_schema_has_every_kind_of_line_and_every_step() {
        let schema = serde_json::to_value(line_schema()).unwrap();
        let kinds: std::collections::BTreeSet<String> = schema["oneOf"]
            .as_array()
            .expect("the schema is one of the line kinds")
            .iter()
            .map(|variant| {
                variant["properties"]["kind"]["const"]
                    .as_str()
                    .expect("each line kind names itself")
                    .to_owned()
            })
            .collect();
        let written: std::collections::BTreeSet<String> = one_of_each()
            .iter()
            .map(|line| {
                let value = serde_json::to_value(line).unwrap();
                value["kind"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(kinds, written);
        let rendered = serde_json::to_string(&schema).unwrap();
        for step in Step::ALL {
            let name = serde_json::to_string(step).unwrap();
            assert!(rendered.contains(&name), "the schema has no step {name}");
        }
    }

    // the tracked schema is generated from [`Line`]; this fails when it drifts, and
    // `shikumi-bench schema --write .` from the repository's root regenerates it.
    #[test]
    fn the_tracked_schema_matches_the_type() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(SCHEMA_PATH);
        let tracked = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert!(
            tracked == shikumi_contract::render_json(&line_schema()),
            "{SCHEMA_PATH} is stale; run `shikumi-bench schema --write .` from the repository's root"
        );
    }

    #[test]
    fn a_finished_trace_reads_back_as_written() {
        let trace = Trace::starting_at(monotonic_ns());
        trace.time(Step::Connect, || ());
        let unit = UnitName::new("u0000").unwrap();
        trace.record(Step::Compile, Some(&unit), monotonic_ns(), monotonic_ns());
        trace.unit(
            &unit,
            Outcome::Ran {
                run: Run::OwnedSandbox {
                    fused: false,
                    seeded: false,
                },
                provenance: Provenance::Asserted,
            },
        );
        let lines = |trace: Trace| {
            let finished = trace.finish().unwrap();
            let mut bytes = Vec::new();
            finished.write(&mut bytes).unwrap();
            (
                read(std::str::from_utf8(&bytes).unwrap()).unwrap(),
                finished,
            )
        };
        let (written, finished) = lines(trace);
        assert_eq!(written.len(), 4);
        assert_eq!(written[0], Line::Header(finished.header.clone()));
        assert_eq!(written[2], Line::Span(finished.spans[1].clone()));
        // a build's line comes after its units, whatever was recorded first.
        let trace = Trace::start();
        let line = BuildLine {
            source_bytes_sent: 5,
            output_bytes_sent: 0,
            reused: None,
        };
        trace.build(line);
        trace.unit(&unit, Outcome::Reused);
        let (written, _) = lines(trace);
        assert_eq!(written.last(), Some(&Line::Build(line)));
    }

    #[test]
    fn a_trace_that_breaks_a_rule_is_refused() {
        let header =
            r#"{"kind":"header","schema_version":{"major":3,"minor":1},"started_at_unix_ms":1}"#;
        let build = r#"{"kind":"build","source_bytes_sent":1,"output_bytes_sent":0,"reused":null}"#;
        let span = |start: u64, end: u64| {
            format!(
                r#"{{"kind":"span","step":"compile","unit":null,"start_ns":{start},"end_ns":{end}}}"#
            )
        };
        let unit = r#"{"kind":"unit","unit":"a","outcome":{"kind":"reused"}}"#;
        let cases = [
            span(1, 2),
            format!("{header}\n{header}"),
            format!("{header}\n{}", span(5, 4)),
            format!("{header}\n{unit}\n{unit}"),
            r#"{"kind":"header","schema_version":1,"started_at_unix_ms":1}"#.to_owned(),
            r#"{"kind":"header","schema_version":{"major":3,"minor":2},"started_at_unix_ms":1}"#
                .to_owned(),
            format!("{header}\n{build}\n{build}"),
            format!(
                "{header}\n{}",
                r#"{"kind":"build","source_bytes_sent":1,"output_bytes_sent":0}"#
            ),
            format!(
                "{header}\n{}",
                r#"{"kind":"span","step":"compile","start_ns":1,"end_ns":2}"#
            ),
            format!(
                "{header}\n{}",
                r#"{"kind":"unit","unit":"","outcome":{"kind":"reused"}}"#
            ),
            String::new(),
        ];
        for case in cases {
            assert!(read(&case).is_err(), "accepted {case:?}");
        }
        assert!(read(&format!("{header}\n{}\n{unit}\n{build}", span(1, 2))).is_ok());
    }

    // an owned run says whether it was seeded, which no 2.x reader required, so a trace any 2.x
    // version wrote is refused by its version rather than read with a seeded run filled in. a 3.0
    // reader knows no build line, so a 3.0 trace is refused by its version too, rather than
    // read as a build that sent and reused nothing.
    #[test]
    fn a_trace_an_earlier_version_wrote_is_refused() {
        let unit = |run: &str| {
            format!(
                r#"{{"kind":"unit","unit":"a","outcome":{{"kind":"ran","run":{run},"provenance":"asserted"}}}}"#
            )
        };
        let trace = |major: u32, minor: u32, step: &str, run: &str| {
            format!(
                "{{\"kind\":\"header\",\
                 \"schema_version\":{{\"major\":{major},\"minor\":{minor}}},\
                 \"started_at_unix_ms\":1}}\n\
                 {{\"kind\":\"span\",\"step\":\"{step}\",\"unit\":null,\"start_ns\":1,\"end_ns\":2}}\n{}",
                unit(run)
            )
        };
        for (version, document) in [
            (
                "2.0",
                trace(
                    2,
                    0,
                    "connect",
                    r#"{"executor":"owned-sandbox","fused":false}"#,
                ),
            ),
            (
                "2.1",
                trace(
                    2,
                    1,
                    "client-configuration",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
            (
                "3.0",
                trace(
                    3,
                    0,
                    "client-configuration",
                    r#"{"executor":"owned-sandbox","fused":false,"seeded":true}"#,
                ),
            ),
        ] {
            let error = read(&document).expect_err(version).to_string();
            assert!(
                error.contains(&format!("{version} is not the supported version")),
                "{version}: {error}"
            );
        }
    }

    #[test]
    fn a_step_recorded_before_the_trace_started_is_refused() {
        let trace = Trace::starting_at(1_000);
        trace.record(Step::Readdress, None, 900, 1_100);
        assert_eq!(trace.finish(), Err(TraceError(Step::Readdress)));
    }
}
