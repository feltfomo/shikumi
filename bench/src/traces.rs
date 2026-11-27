//! the build trace versions the bench reads, and the reader that takes them. why it reads more
//! than the trace crate's own version is in docs/explanation/architecture.md, under "The
//! benchmark harness".

use serde::Deserialize;
use shikumi_contract::VersionNumbers;
use shikumi_trace::{Line, TraceVersion, Unmounts};

shikumi_contract::closed_set! {
    /// a build trace's version, named `major.minor` as its header has it.
    ReadVersion {
        Six = "6.0": "a unit waiting for its output's room keeps its unit-work place, no admission is named, and a build line's reuse count covers every session its build kept",
        Seven = "7.0": "a unit takes admission before its unit-work place, which it gives back to wait for its output's room, and a build line's reuse count covers every session its build kept",
        Eight = "8.0": "a build line counts the reuse of the sessions its build kept itself, and its owner's trace those the build handed over",
        Nine = "9.0": "as 8.0, and a unit's output waiting for the build's room is a span of the unit's, and its owner's trace has a span for each handed run it keeps or publishes",
        Ten = "10.0": "as 9.0, and a run's unmounts part says what it took down and the CPU it spent, and the slot choice that gave the run its slot, and a backend's work after the build returns is spans of the build's",
        Eleven = "11.0": "as 10.0, with a run's unmounts part saying what it took down and the CPU it spent alone",
        Twelve = "12.0": "as 11.0, with a wake line for each time the build's runtime thread parked and came back, saying whether it blocked, and for each input its adder took",
        TwelveOne = "12.1": "as 12.0, with each unpark's wake line saying what woke the runtime thread",
        TwelveTwo = "12.2": "as 12.1, with an unpark woken by a job of the blocking pool or the data-parallel pool naming the file and line that started the job",
        TwelveThree = "12.3": "as 12.2, with a lock wait line for each wait for a lock file's lock another holder had, naming the lock and when the wait began and ended",
        TwelveFour = "12.4": "as 12.3, with a step's queue for the build's write lock naming beside it the step that held the lock and when",
        TwelveFive = "12.5": "as 12.4, with a span timed on the build's runtime thread giving that thread's time on a CPU and its run delay at the span's start and end",
        TwelveSix = "12.6": "as 12.5, with a queue asked for or granted on the build's runtime thread giving that thread's counters at its ask or its grant",
    }
}

impl ReadVersion {
    /// the trace crate's own version.
    pub const CURRENT: Self = Self::TwelveSix;

    /// the version's major and minor numbers, as a header writes them, read from its name in the
    /// set.
    pub fn numbers(self) -> (u32, u32) {
        let (major, minor) = self
            .as_str()
            .split_once('.')
            .expect("a version in the set is named major.minor");
        (
            major.parse().expect("a version's major is a number"),
            minor.parse().expect("a version's minor is a number"),
        )
    }

    /// the version a trace's header names, if the bench reads it.
    fn of(numbers: &VersionNumbers) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|version| version.numbers() == (numbers.major, numbers.minor))
    }

    /// whether a build's worktree owner's trace counts the reuse of the sessions the build handed
    /// it. before 8.0 no build handed its sessions over, and an owner's count is never the
    /// build's.
    pub fn owner_has_reused(self) -> bool {
        match self {
            Self::Six | Self::Seven => false,
            Self::Eight
            | Self::Nine
            | Self::Ten
            | Self::Eleven
            | Self::Twelve
            | Self::TwelveOne
            | Self::TwelveTwo
            | Self::TwelveThree
            | Self::TwelveFour
            | Self::TwelveFive
            | Self::TwelveSix => true,
        }
    }

    /// whether a span says its runtime thread's scheduler counters: none did before 12.5, so a
    /// span of an older version that says none says nothing of where it was read.
    pub fn counts_scheduling(self) -> bool {
        match self {
            Self::Six
            | Self::Seven
            | Self::Eight
            | Self::Nine
            | Self::Ten
            | Self::Eleven
            | Self::Twelve
            | Self::TwelveOne
            | Self::TwelveTwo
            | Self::TwelveThree
            | Self::TwelveFour => false,
            Self::TwelveFive | Self::TwelveSix => true,
        }
    }

    /// what the version's unmounts parts say: no run measured what it took down before 10.0.
    pub fn unmounts(self) -> Unmounts {
        match self {
            Self::Six | Self::Seven | Self::Eight | Self::Nine => Unmounts::Unmeasured,
            Self::Ten
            | Self::Eleven
            | Self::Twelve
            | Self::TwelveOne
            | Self::TwelveTwo
            | Self::TwelveThree
            | Self::TwelveFour
            | Self::TwelveFive
            | Self::TwelveSix => Unmounts::Measured,
        }
    }

    /// whether the version's unmounts parts say what the slot choice weighed, which only 10.0's
    /// do, and which the bench reads in that version's shape and drops.
    fn slot_choice(self) -> bool {
        match self {
            Self::Ten => true,
            Self::Six
            | Self::Seven
            | Self::Eight
            | Self::Nine
            | Self::Eleven
            | Self::Twelve
            | Self::TwelveOne
            | Self::TwelveTwo
            | Self::TwelveThree
            | Self::TwelveFour
            | Self::TwelveFive
            | Self::TwelveSix => false,
        }
    }
}

/// reads a trace in a version the bench takes, as the trace crate reads its own, and says which
/// version it was.
pub fn read(text: &str) -> Result<(ReadVersion, Vec<Line>), String> {
    let (header, rest) = text.split_once('\n').unwrap_or((text, ""));
    let mut header: serde_json::Value =
        serde_json::from_str(header).map_err(|error| format!("line 1: {error}"))?;
    let numbers = VersionNumbers::deserialize(&header["schema_version"])
        .map_err(|error| format!("line 1: {error}"))?;
    let version = ReadVersion::of(&numbers).ok_or_else(|| {
        let read: Vec<&str> = ReadVersion::ALL
            .iter()
            .map(|version| version.as_str())
            .collect();
        format!(
            "line 1: version {}.{} is not one the bench reads: {}",
            numbers.major,
            numbers.minor,
            read.join(", ")
        )
    })?;
    // every version in the set writes lines the current one reads, as each one's entry in the set
    // says; where one means something else, the bench reads it as its version meant it. an older
    // one is given the current version's header, so every line goes through the trace crate's own
    // checks.
    let rest = if version.slot_choice() {
        without_slot_choice(rest)?
    } else {
        rest.to_owned()
    };
    let lines = if version == ReadVersion::CURRENT {
        shikumi_trace::read_with(text, version.unmounts())
    } else {
        header["schema_version"] =
            serde_json::to_value(TraceVersion).expect("a version always serializes");
        shikumi_trace::read_with(&format!("{header}\n{rest}"), version.unmounts())
    };
    lines
        .map(|lines| (version, lines))
        .map_err(|error| error.to_string())
}

/// a run's unmounts part as 10.0 wrote it: what it took down, the CPU it spent, and what the slot
/// choice weighed. no later version records the choice, so the bench reads it in this shape alone
/// and drops it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unmounted10 {
    entries: u64,
    cpu_ns: u64,
    #[serde(rename = "choice")]
    _choice: SlotPicks10,
}

/// the slot choice 10.0's unmounts parts record: the free slot the run took, and the one it would
/// have taken weighing a teardown, each by what a run there takes down and binds. it and its
/// differences are read for their shape alone, which their fields' names say.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotPicks10 {
    #[serde(rename = "chosen")]
    _chosen: Difference10,
    #[serde(rename = "weighted")]
    _weighted: Difference10,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Difference10 {
    #[serde(rename = "unmounts")]
    _unmounts: u64,
    #[serde(rename = "binds")]
    _binds: u64,
}

/// `rest`, a 10.0 trace's lines after its header, with each unmounts part's record read in 10.0's
/// shape and given in the current one, which has no slot choice; a record in any other shape is
/// refused with its line.
fn without_slot_choice(rest: &str) -> Result<String, String> {
    let mut out = String::with_capacity(rest.len());
    for (at, text) in rest.lines().enumerate() {
        let at = at + 2;
        let mut line: serde_json::Value =
            serde_json::from_str(text).map_err(|error| format!("line {at}: {error}"))?;
        if let Some(parts) = line.get_mut("parts").and_then(|parts| parts.as_array_mut()) {
            for part in parts {
                let Some(unmounted) = part.get_mut("unmounted") else {
                    continue;
                };
                let Unmounted10 {
                    entries, cpu_ns, ..
                } = Unmounted10::deserialize(&*unmounted)
                    .map_err(|error| format!("line {at}: {error}"))?;
                *unmounted = serde_json::to_value(shikumi_trace::Unmounted { entries, cpu_ns })
                    .expect("an unmounts record always serializes");
            }
        }
        out.push_str(&line.to_string());
        out.push('\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// a park of the runtime thread and the unpark that ended it, as a build's hooks write them.
    const WAKES: [&str; 2] = [
        r#"{"kind":"wake","source":"park","at_ns":1,"by":null,"site":null}"#,
        r#"{"kind":"wake","source":"woke","at_ns":2,"by":"blocking","site":{"file":"crates/a/src/lib.rs","line":3}}"#,
    ];

    /// a whole trace of a build that finished, with one run's unmounts and binds, one lock wait
    /// and one park, as the trace crate writes it.
    fn written() -> String {
        let trace = shikumi_trace::Trace::start();
        let unit = shikumi_trace::UnitName::new("a").unwrap();
        trace.unit(&unit, shikumi_trace::Outcome::Reused);
        let now = shikumi_trace::monotonic_ns();
        trace.unmounts(
            &unit,
            now,
            now + 1,
            shikumi_trace::Unmounted {
                entries: 2,
                cpu_ns: 1,
            },
        );
        trace.part(&unit, shikumi_trace::SetupPart::Binds, now + 1, now + 2);
        let mut chain = shikumi_trace::Chain::start();
        chain.queued(shikumi_trace::Resource::BuildSlot, now, now + 1);
        trace.step(
            &mut chain,
            shikumi_trace::Step::Build,
            Some(&unit),
            now + 1,
            now + 2,
        );
        trace
            .lock_waits()
            .record(std::path::Path::new("/state/ingest.lock"), now, now + 3);
        trace.added(["/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-added".to_owned()]);
        trace.build(shikumi_trace::BuildLine {
            memory: None,
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: Some(3),
            added: Vec::new(),
            pending: None,
        });
        let mut text = Vec::new();
        trace.finish().unwrap().write(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        let (lines, ended) = text.trim_end().rsplit_once('\n').unwrap();
        format!("{lines}\n{}\n{ended}\n", WAKES.join("\n"))
    }

    /// what a version's wake lines say: none before 12.0, what woke an unpark from 12.1, and
    /// where a pool's job that woke one was started from 12.2.
    fn wakes(version: ReadVersion) -> (bool, bool, bool) {
        match version {
            ReadVersion::Six
            | ReadVersion::Seven
            | ReadVersion::Eight
            | ReadVersion::Nine
            | ReadVersion::Ten
            | ReadVersion::Eleven => (false, false, false),
            ReadVersion::Twelve => (true, false, false),
            ReadVersion::TwelveOne => (true, true, false),
            ReadVersion::TwelveTwo
            | ReadVersion::TwelveThree
            | ReadVersion::TwelveFour
            | ReadVersion::TwelveFive
            | ReadVersion::TwelveSix => (true, true, true),
        }
    }

    /// whether a version's traces have lock wait lines, which none did before 12.3.
    fn lock_waits(version: ReadVersion) -> bool {
        match version {
            ReadVersion::Six
            | ReadVersion::Seven
            | ReadVersion::Eight
            | ReadVersion::Nine
            | ReadVersion::Ten
            | ReadVersion::Eleven
            | ReadVersion::Twelve
            | ReadVersion::TwelveOne
            | ReadVersion::TwelveTwo => false,
            ReadVersion::TwelveThree
            | ReadVersion::TwelveFour
            | ReadVersion::TwelveFive
            | ReadVersion::TwelveSix => true,
        }
    }

    /// the fields a queue gained in 12.6: the runtime thread's counters at its ask and its grant.
    const QUEUE_READINGS: [&str; 2] = ["asked_runtime_thread", "granted_runtime_thread"];

    /// each queue release of a span line, for its readings' shape.
    fn queues(line: &mut serde_json::Value) -> impl Iterator<Item = &mut serde_json::Value> {
        line.get_mut("released")
            .and_then(|released| released.as_array_mut())
            .into_iter()
            .flatten()
            .filter(|release| release["kind"] == "queued")
    }

    /// `text` with its header naming `major.minor`.
    fn versioned(text: &str, major: u32, minor: u32) -> String {
        let (header, rest) = text.split_once('\n').unwrap();
        let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
        header["schema_version"] = serde_json::json!({ "major": major, "minor": minor });
        format!("{header}\n{rest}")
    }

    // the set's current version is the trace crate's: a trace bump fails here until the set
    // takes the new version, and says what an older trace's lines mean beside it.
    #[test]
    fn the_current_version_is_the_trace_crates() {
        assert_eq!(
            ReadVersion::CURRENT.numbers(),
            (TraceVersion::MAJOR, TraceVersion::MINOR)
        );
    }

    // a commit releases the trace version it carries, and a job pairs candidates from different
    // commits, so every major from the oldest the bench reads to the trace crate's own stays in
    // the set: dropping one between them fails here.
    #[test]
    fn every_released_version_stays_in_the_set() {
        let majors: BTreeSet<u32> = ReadVersion::ALL
            .iter()
            .map(|version| version.numbers().0)
            .collect();
        let oldest = *majors.first().expect("the set reads a version");
        for major in oldest..=TraceVersion::MAJOR {
            assert!(
                majors.contains(&major),
                "trace {major}.0 lies between the oldest version the bench reads and the current one, and isn't read"
            );
        }
    }

    /// `text`'s lines in the shape a trace of `version` wrote them, its unmounts parts as
    /// [`ReadVersion::unmounts`] says, its wake lines as [`wakes`] does and its lock waits as
    /// [`lock_waits`] does, before 12.3 its unit lines' empty fields left out, and before 12.6 its
    /// queues' readings.
    fn shaped(text: &str, version: ReadVersion) -> Vec<serde_json::Value> {
        let (woke, woken_by, sited) = wakes(version);
        text.lines()
            .filter(|line| woke || !line.contains(r#""kind":"wake""#))
            .filter(|line| lock_waits(version) || !line.contains(r#""kind":"lock-wait""#))
            .map(|line| {
                let mut line: serde_json::Value = serde_json::from_str(line).unwrap();
                if line["kind"] == "unit" && version != ReadVersion::CURRENT {
                    let unit = line.as_object_mut().unwrap();
                    for (field, empty) in UNIT_EMPTIES {
                        if unit.get(*field) == Some(&empty()) {
                            unit.remove(*field);
                        }
                    }
                    for part in unit
                        .get_mut("parts")
                        .and_then(|p| p.as_array_mut())
                        .into_iter()
                        .flatten()
                    {
                        let part = part.as_object_mut().unwrap();
                        if part.get("unmounted") == Some(&serde_json::Value::Null) {
                            part.remove("unmounted");
                        }
                    }
                }
                if let Some(parts) = line.get_mut("parts").and_then(|p| p.as_array_mut()) {
                    for part in parts.iter_mut().filter(|part| part["part"] == "unmounts") {
                        if version.unmounts() == Unmounts::Unmeasured {
                            part.as_object_mut().unwrap().remove("unmounted");
                        } else if version.slot_choice() {
                            part["unmounted"]["choice"] = serde_json::json!({
                                "chosen": {"unmounts": 2, "binds": 1},
                                "weighted": {"unmounts": 0, "binds": 4},
                            });
                        }
                    }
                }
                if version.numbers() < (12, 6) {
                    for queue in queues(&mut line) {
                        let queue = queue.as_object_mut().unwrap();
                        for field in QUEUE_READINGS {
                            queue.remove(field);
                        }
                    }
                }
                if line["kind"] == "wake" && !woken_by {
                    line.as_object_mut().unwrap().remove("by");
                }
                if line["kind"] == "wake" && !sited {
                    line.as_object_mut().unwrap().remove("site");
                }
                line
            })
            .collect()
    }

    type Empty = fn() -> serde_json::Value;

    /// a unit line's fields that a trace before 12.3 left out when null or empty, each with its
    /// empty value.
    const UNIT_EMPTIES: &[(&str, Empty)] = &[
        ("tool", || serde_json::Value::Null),
        ("parts", || serde_json::json!([])),
        ("holds", || serde_json::json!([])),
        ("ran_out", || serde_json::Value::Null),
    ];

    /// what the bench reads of a trace in `version`'s shape: its lines as written, less what no
    /// later version records.
    /// a wake line from before unparks said what woke them, or where a pool's job that woke one
    /// was started, reads as saying nothing, as does an unmounts part from before it was measured
    /// and a queue from before it read the runtime thread's counters.
    fn as_read(mut shape: Vec<serde_json::Value>, version: ReadVersion) -> Vec<serde_json::Value> {
        for line in shape.iter_mut().filter(|line| line["kind"] == "wake") {
            let line = line.as_object_mut().unwrap();
            for field in ["by", "site"] {
                line.entry(field).or_insert(serde_json::Value::Null);
            }
        }
        for line in shape.iter_mut().filter(|line| line["kind"] == "unit") {
            let line = line.as_object_mut().unwrap();
            for (field, empty) in UNIT_EMPTIES {
                line.entry(*field).or_insert_with(empty);
            }
            for part in line["parts"].as_array_mut().unwrap() {
                let part = part.as_object_mut().unwrap();
                part.entry("unmounted").or_insert(serde_json::Value::Null);
            }
        }
        for line in &mut shape {
            for queue in queues(line) {
                let queue = queue.as_object_mut().unwrap();
                for field in QUEUE_READINGS {
                    queue.entry(field).or_insert(serde_json::Value::Null);
                }
            }
        }
        if version.slot_choice() {
            for line in &mut shape {
                if let Some(parts) = line.get_mut("parts").and_then(|p| p.as_array_mut()) {
                    for part in parts.iter_mut().filter(|part| part["part"] == "unmounts") {
                        part["unmounted"].as_object_mut().unwrap().remove("choice");
                    }
                }
            }
        }
        shape
    }

    // each version the bench reads is read and named from a trace in that version's shape, and
    // reads as the lines that trace wrote.
    #[test]
    fn every_version_the_bench_reads_is_read_and_named() {
        let text = written();
        for &version in ReadVersion::ALL {
            let (major, minor) = version.numbers();
            let shape = shaped(&text, version);
            let older: Vec<String> = shape.iter().map(|line| line.to_string()).collect();
            let (read, lines) = read(&versioned(&older.join("\n"), major, minor))
                .unwrap_or_else(|error| panic!("a {version} trace isn't read: {error}"));
            assert_eq!(read, version);
            let lines: Vec<serde_json::Value> = lines
                .iter()
                .map(|line| serde_json::to_value(line).unwrap())
                .collect();
            assert_eq!(
                lines[1..],
                as_read(shape, version)[1..],
                "a {version} trace reads as the lines it wrote"
            );
        }
    }

    #[test]
    fn a_version_outside_the_set_is_refused_with_the_set_named() {
        let text = written();
        let set: Vec<&str> = ReadVersion::ALL
            .iter()
            .map(|version| version.as_str())
            .collect();
        // the major before the oldest the set reads, a later minor of each version it reads,
        // and the major after the trace crate's own.
        let oldest = ReadVersion::ALL
            .iter()
            .map(|version| version.numbers().0)
            .min()
            .expect("the set reads a version");
        let refused = [
            (oldest - 1, 0),
            (oldest - 1, 9),
            (TraceVersion::MAJOR + 1, 0),
        ]
        .into_iter()
        .chain(ReadVersion::ALL.iter().map(|version| {
            let (major, minor) = version.numbers();
            (major, minor + 1)
        }))
        .filter(|&(major, minor)| ReadVersion::of(&VersionNumbers { major, minor }).is_none());
        for (major, minor) in refused {
            let refused = read(&versioned(&text, major, minor)).unwrap_err();
            assert_eq!(
                refused,
                format!(
                    "line 1: version {major}.{minor} is not one the bench reads: {}",
                    set.join(", ")
                )
            );
        }
    }

    // a 9.0 trace's header and one unit's line from a real build of the bench's workspace fixture.
    // no run's unmounts part said what it took down before 10.0, so this one says nothing of it.
    const REAL_9_0: &str = include_str!("traces/unit-9.0.jsonl");

    // a 10.0 trace's header and one unit's line from a real build: w7's after, c10qxwb8, the
    // before of the job that pairs it with 11.0. its unmounts part says what the slot choice
    // weighed, which 11.0's don't.
    const REAL_10_0: &str = include_str!("traces/unit-10.0.jsonl");

    // a job's two candidates can write different versions, so the bench reads each as its own
    // version wrote it: a real 10.0 unit line, slot choice and all, beside an 11.0 trace without
    // one. a 10.0 part's choice in any other shape is refused.
    #[test]
    fn a_job_reads_both_its_candidates_traces_each_by_its_own_version() {
        let (version, lines) = read(REAL_10_0).unwrap();
        assert_eq!(version, ReadVersion::Ten);
        let Line::Unit(unit) = &lines[1] else {
            panic!("{:?} isn't a unit's line", lines[1]);
        };
        let unmounted = unit
            .parts
            .iter()
            .find(|part| part.part() == shikumi_trace::SetupPart::Unmounts)
            .and_then(shikumi_trace::Part::unmounted)
            .expect("a 10.0 unmounts part says what it took down");
        assert_eq!(
            (unmounted.entries, unmounted.cpu_ns),
            (0, 741),
            "{unmounted:?}"
        );
        let (version, _) = read(&written()).unwrap();
        assert_eq!(version, ReadVersion::CURRENT);
        let loose = REAL_10_0.replace(r#""weighted":{"#, r#""weighted":{"extra":1,"#);
        assert!(
            read(&loose).unwrap_err().contains("unknown field `extra`"),
            "a 10.0 slot choice with a field of its own was read"
        );
    }

    #[test]
    fn a_real_older_unmounts_part_reads_with_no_measure() {
        let (version, lines) = read(REAL_9_0).unwrap();
        assert_eq!(version, ReadVersion::Nine);
        let Line::Unit(unit) = &lines[1] else {
            panic!("{:?} isn't a unit's line", lines[1]);
        };
        let unmounts: Vec<_> = unit
            .parts
            .iter()
            .filter(|part| part.part() == shikumi_trace::SetupPart::Unmounts)
            .collect();
        assert_eq!(unmounts.len(), 1);
        assert_eq!(unmounts[0].unmounted(), None);
        let written: serde_json::Value =
            serde_json::from_str(REAL_9_0.lines().nth(1).unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(&lines[1]).unwrap(),
            as_read(vec![written], ReadVersion::Nine)[0]
        );
    }

    // an older trace still goes through every check the trace crate makes of its own.
    #[test]
    fn an_older_trace_is_held_to_the_trace_crates_checks() {
        let older: Vec<String> = shaped(&written(), ReadVersion::Six)
            .iter()
            .map(|line| line.to_string())
            .collect();
        let text = versioned(&older.join("\n"), 6, 0);
        let ended = text.lines().last().unwrap();
        let refused = read(&format!("{text}\n{ended}\n")).unwrap_err();
        assert!(
            refused.contains("a trace has one build or failed line at most"),
            "an older trace that ended twice was read: {refused}"
        );
    }
}
