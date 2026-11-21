//! the build trace versions the bench reads, and the reader that takes them. why it reads more
//! than the trace crate's own version is in docs/explanation/architecture.md, under "The
//! benchmark harness".

use serde::Deserialize;
use shikumi_contract::VersionNumbers;
use shikumi_trace::{Line, TraceVersion};

shikumi_contract::closed_set! {
    /// a build trace's version, named `major.minor` as its header has it.
    ReadVersion {
        Six = "6.0": "a unit waiting for its output's room keeps its unit-work place, no admission is named, and a build line's reuse count covers every session its build kept",
        Seven = "7.0": "a unit takes admission before its unit-work place, which it gives back to wait for its output's room, and a build line's reuse count covers every session its build kept",
        Eight = "8.0": "a build line counts the reuse of the sessions its build kept itself, and its owner's trace those the build handed over",
        Nine = "9.0": "as 8.0, and a unit's output waiting for the build's room is a span of the unit's, and its owner's trace has a span for each handed run it keeps or publishes",
    }
}

impl ReadVersion {
    /// the trace crate's own version.
    pub const CURRENT: Self = Self::Nine;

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
            Self::Eight | Self::Nine => true,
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
    let lines = if version == ReadVersion::CURRENT {
        shikumi_trace::read(text)
    } else {
        header["schema_version"] =
            serde_json::to_value(TraceVersion).expect("a version always serializes");
        shikumi_trace::read(&format!("{header}\n{rest}"))
    };
    lines
        .map(|lines| (version, lines))
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// a whole trace of a build that finished, as the trace crate writes it.
    fn written() -> String {
        let trace = shikumi_trace::Trace::start();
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
        String::from_utf8(text).unwrap()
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

    // each version the bench reads is read and named, and reads as the current one's lines, as
    // its declaration says.
    #[test]
    fn every_version_the_bench_reads_is_read_and_named() {
        let text = written();
        let current = shikumi_trace::read(&text).unwrap();
        for &version in ReadVersion::ALL {
            let (major, minor) = version.numbers();
            let (read, lines) = read(&versioned(&text, major, minor)).unwrap();
            assert_eq!(read, version);
            assert_eq!(lines, current, "a {version} trace reads as the current one");
        }
    }

    #[test]
    fn a_version_outside_the_set_is_refused_with_the_set_named() {
        let text = written();
        let set: Vec<&str> = ReadVersion::ALL
            .iter()
            .map(|version| version.as_str())
            .collect();
        for (major, minor) in [(5, 0), (5, 9), (6, 1), (7, 1), (8, 1), (9, 1), (10, 0)] {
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

    // an older trace still goes through every check the trace crate makes of its own.
    #[test]
    fn an_older_trace_is_held_to_the_trace_crates_checks() {
        let text = versioned(&written(), 6, 0);
        let ended = text.lines().last().unwrap();
        let refused = read(&format!("{text}{ended}\n")).unwrap_err();
        assert!(
            refused.contains("a trace has one build or failed line at most"),
            "an older trace that ended twice was read: {refused}"
        );
    }
}
