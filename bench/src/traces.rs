//! the build trace versions the bench knows, which a record names, and the reader that takes the
//! ones it reads. it reads the trace crate's own major alone: every older trace names the build's
//! room for outputs, its adds and its adder, which this major's steps, resources and wake sources
//! can't read as anything, so an older campaign's traces are read by the bench of the commit that
//! measured them, while its records still read here.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use shikumi_contract::VersionNumbers;
use shikumi_trace::{Line, Unmounts};

use crate::record::{Mechanism, Record};

shikumi_contract::closed_set! {
    /// a released build trace version, named `major.minor` as its header has it.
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
        Thirteen = "13.0": "a unit's output goes to Shikumi's cache, nothing waits for an output's room, a build line says what it handed the cache, how it placed its executables and an owner's what it copied, and a generation written by files alone is a span of its own",
        ThirteenOne = "13.1": "as 13.0, with a unit's line saying why it ran again with a session of its own on disk",
        ThirteenTwo = "13.2": "as 13.1, with a wake from a thread Shikumi named saying where it named it",
        ThirteenThree = "13.3": "as 13.2, with a span saying whether its run was stopped part way",
        ThirteenFour = "13.4": "as 13.3, with a unit's line saying when its derivation gives different bytes from one build to the next",
        ThirteenFive = "13.5": "as 13.4, with the registry's keyed-copy steps, its staging, placing and registering of keyed copies, and its cache's upkeep",
        ThirteenSix = "13.6": "as 13.5, with a registry crate's unpack timed as a step of its own rather than as a compile",
        ThirteenSeven = "13.7": "as 13.6, with a build sent to disk as the machine's available memory neared its reserve, and a run stopped or given its session on disk for it, said in the build's memory and the unit's ran-out readings",
        ThirteenEight = "13.8": "as 13.7, with wait lines: each job, lock take, database retry, deliberate wait and long poll the build waited on, with where it came from, and a lock wait line read as a lock's wait",
        ThirteenNine = "13.9": "as 13.8, with a publish line for each session snapshot a build or an owner wrote, saying its run's seed and its write and sync, and a landing line for each batch, saying its names' sync and its commit",
    }
}

impl ReadVersion {
    /// the trace crate's own version.
    pub const CURRENT: Self = Self::ThirteenNine;

    /// whether the version's traces say each snapshot they published, in publish and landing
    /// lines.
    pub fn says_publishes(self) -> bool {
        self == Self::ThirteenNine
    }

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
            .filter(|version| version.reads())
    }

    /// whether the bench reads a trace of this version.
    pub fn reads(self) -> bool {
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
            | Self::TwelveFour
            | Self::TwelveFive
            | Self::TwelveSix => false,
            Self::Thirteen
            | Self::ThirteenOne
            | Self::ThirteenTwo
            | Self::ThirteenThree
            | Self::ThirteenFour
            | Self::ThirteenFive
            | Self::ThirteenSix
            | Self::ThirteenSeven
            | Self::ThirteenEight
            | Self::ThirteenNine => true,
        }
    }

    /// whether a build's worktree owner's trace counts the reuse of the sessions the build handed
    /// it.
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
            | Self::TwelveSix
            | Self::Thirteen
            | Self::ThirteenOne
            | Self::ThirteenTwo
            | Self::ThirteenThree
            | Self::ThirteenFour
            | Self::ThirteenFive
            | Self::ThirteenSix
            | Self::ThirteenSeven
            | Self::ThirteenEight
            | Self::ThirteenNine => true,
        }
    }

    /// whether a span says its runtime thread's scheduler counters.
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
            Self::TwelveFive
            | Self::TwelveSix
            | Self::Thirteen
            | Self::ThirteenOne
            | Self::ThirteenTwo
            | Self::ThirteenThree
            | Self::ThirteenFour
            | Self::ThirteenFive
            | Self::ThirteenSix
            | Self::ThirteenSeven
            | Self::ThirteenEight
            | Self::ThirteenNine => true,
        }
    }

    /// what the version's unmounts parts say.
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
            | Self::TwelveSix
            | Self::Thirteen
            | Self::ThirteenOne
            | Self::ThirteenTwo
            | Self::ThirteenThree
            | Self::ThirteenFour
            | Self::ThirteenFive
            | Self::ThirteenSix
            | Self::ThirteenSeven
            | Self::ThirteenEight
            | Self::ThirteenNine => Unmounts::Measured,
        }
    }
}

/// reads a trace in a version the bench takes, as the trace crate reads its own, and says which
/// version it was.
pub fn read(text: &str) -> Result<(ReadVersion, Vec<Line>), String> {
    let (header, _) = text.split_once('\n').unwrap_or((text, ""));
    let header: serde_json::Value =
        serde_json::from_str(header).map_err(|error| format!("line 1: {error}"))?;
    let numbers = VersionNumbers::deserialize(&header["schema_version"])
        .map_err(|error| format!("line 1: {error}"))?;
    let version = ReadVersion::of(&numbers).ok_or_else(|| {
        let read: Vec<&str> = ReadVersion::ALL
            .iter()
            .filter(|version| version.reads())
            .map(|version| version.as_str())
            .collect();
        format!(
            "line 1: version {}.{} is not one the bench reads: {}",
            numbers.major,
            numbers.minor,
            read.join(", ")
        )
    })?;
    shikumi_trace::read_with(text, version.unmounts())
        .map(|lines| (version, lines))
        .map_err(|error| error.to_string())
}

/// the trace at `path`, read as [`read`] reads one, an error naming the file.
pub(crate) fn read_file(path: &Path) -> Result<(ReadVersion, Vec<Line>), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    read(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// a job's kept trace of one Shikumi build, read.
#[derive(Debug)]
pub(crate) struct Kept {
    pub(crate) path: PathBuf,
    pub(crate) candidate: String,
    pub(crate) version: ReadVersion,
    pub(crate) lines: Vec<Line>,
}

/// `record`'s trace as the job kept it in `traces`, or none for Cargo's record, one that built
/// nothing, or one whose trace the job didn't keep.
pub(crate) fn kept(record: &Record, traces: &Path) -> Result<Option<Kept>, String> {
    if record.candidate().mechanism == Mechanism::Cargo {
        return Ok(None);
    }
    let Some(built) = record.built() else {
        return Ok(None);
    };
    let candidate = crate::placement::candidate(built, record.placement());
    let path = PathBuf::from(format!(
        "{}.jsonl",
        crate::bar::kept_as(
            traces,
            false,
            record.iteration(),
            record.scenario(),
            &candidate
        )
    ));
    if !path.exists() {
        return Ok(None);
    }
    let (version, lines) = read_file(&path)?;
    Ok(Some(Kept {
        path,
        candidate,
        version,
        lines,
    }))
}

#[cfg(test)]
mod tests {
    use shikumi_trace::TraceVersion;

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
            .waits()
            .record_lock(std::path::Path::new("/state/ingest.lock"), now, now + 3);
        trace.added(["/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-added".to_owned()]);
        trace.build(shikumi_trace::BuildLine {
            memory: None,
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: Some(3),
            added: Vec::new(),
            handed: None,
            copied: None,
            installed: None,
            held: Vec::new(),
            rooted: Vec::new(),
        });
        let mut text = Vec::new();
        trace.finish().unwrap().write(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        let (lines, ended) = text.trim_end().rsplit_once('\n').unwrap();
        format!("{lines}\n{}\n{ended}\n", WAKES.join("\n"))
    }

    /// `text` with its header naming `major.minor`.
    fn versioned(text: &str, major: u32, minor: u32) -> String {
        let (header, rest) = text.split_once('\n').unwrap();
        let mut header: serde_json::Value = serde_json::from_str(header).unwrap();
        header["schema_version"] = serde_json::json!({ "major": major, "minor": minor });
        format!("{header}\n{rest}")
    }

    // the set's current version is the trace crate's: a trace bump fails here until the set
    // takes the new version.
    #[test]
    fn the_current_version_is_the_trace_crates() {
        assert_eq!(
            ReadVersion::CURRENT.numbers(),
            (TraceVersion::MAJOR, TraceVersion::MINOR)
        );
    }

    // a trace the trace crate writes reads back as the current version, with every line.
    #[test]
    fn a_written_trace_reads_as_the_current_version() {
        let text = written();
        let (version, lines) = read(&text).unwrap();
        assert_eq!(version, ReadVersion::CURRENT);
        assert_eq!(lines.len(), text.lines().count());
    }

    // a trace of any other version, the major before the trace crate's included, is refused
    // naming the set the bench reads.
    #[test]
    fn a_version_outside_the_set_is_refused_with_the_set_named() {
        let text = written();
        let set: Vec<&str> = ReadVersion::ALL
            .iter()
            .filter(|version| version.reads())
            .map(|version| version.as_str())
            .collect();
        for (major, minor) in [
            (TraceVersion::MAJOR - 1, 6),
            (TraceVersion::MAJOR, TraceVersion::MINOR + 1),
            (TraceVersion::MAJOR + 1, 0),
        ] {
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
}
