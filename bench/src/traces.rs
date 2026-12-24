//! the build trace versions the bench knows, which a record names as the version of the trace it
//! read, and the reader that takes the ones it reads. docs/architecture/bench.md, under "Versions
//! it reads", says which traces and records of an older campaign the bench reads.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use shikumi_contract::VersionNumbers;
use shikumi_trace::{Line, TraceVersion, Unmounts};

use crate::record::{Mechanism, Record};
use shikumi_closed::ClosedSet;

shikumi_contract::closed_set! {
    /// a released build trace version, named `major.minor` as its header has it. a record may
    /// carry it as the one its trace was read at. [`ReadVersion::reads`] says which the bench
    /// reads.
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
        Fourteen = "14.0": "as 13.9, with a run's session worked on where its run is: no unit's line says its session ran out apart from its run, no build's memory reads bound, and no owner's line counts dropped sessions",
        FourteenOne = "14.1": "as 14.0, with a build run on a worker per core: each counters reading names the worker's thread, and each wake line carries its worker's counters",
        Fifteen = "15.0": "as 14.1, with each session kept where its run worked and recorded as it's kept: no publish or landing line, a seed linked from another worktree's session or adopted from a gone worktree's, and an owner's upkeep parts each a span of its own",
        FifteenOne = "15.1": "as 15.0, with each part of an owner's keep a span of its own, and a run's wait for its worktree's owner to finish keeping the session it seeds from",
        FifteenTwo = "15.2": "as 15.1, with a held wait line for each poll of a task on the build's runtime that held its worker past the late bound, naming its worker and its task, each run's mark of its keep in flight a span of its own, each span naming the thread its start was read on, and the build line saying its blocking pool's threads at its start and end",
        FifteenThree = "15.3": "as 15.2, with each unit's line saying the height its build's queue ordered its claims by",
        FifteenFour = "15.4": "as 15.3, with each held wait line saying its worker's page faults and its voluntary and involuntary switches over the poll, a wait line the outermost task its task ran within, each unit's line how its run started its task and each lookup of it, the build line the daemon processes that served it and when its handed records committed, a keep-hash span the work it spread over a pool's threads, a commit or checkpoint span the WAL's size in pages, and a checkpoint span the pages it copied",
        FifteenFive = "15.5": "as 15.4, with a lock line for each lock file the build held, from its take to its release, naming the code that took it and the step its task was in, and each lock wait line naming that code too",
        FifteenSix = "15.6": "as 15.5, with a registry run's keyed-stage span saying its work by kind over its files, and the evaluation store, the real-location question and the twin's mirror each a span of their own",
        FifteenSeven = "15.7": "as 15.6, with each busy wait line saying how long its poll's own work ran on its CPU, as its thread's readings bound it, and the read of the daemon processes that served the build a daemon-read span of its own, made only for a trace that's kept, and a keep's commit one keep-commit span with no keep-checkpoint beside it",
        FifteenEight = "15.8": "as 15.7, with each held wait line saying how long its poll ran on its CPU, as its worker's readings bound it",
        FifteenNine = "15.9": "as 15.8, with each unit's line saying what its run again on disk did, after its run in memory failed for want of room: placed what its tool finished, or ran the tool again",
        FifteenTen = "15.10": "as 15.9, with the build line telling the outputs the build handed the cache from those earlier builds had that it found still waiting to be landed",
        FifteenEleven = "15.11": "as 15.10, with a held wait line for each poll still under way past the late bound as the trace ended, ending there and saying the most its worker may have been waiting for a CPU then",
    }
}

impl ReadVersion {
    /// the trace crate's own version.
    pub const CURRENT: Self = Self::FifteenEleven;

    /// whether a trace of this version has a lock line for every lock its build held: one
    /// without any held none it recorded, where an older one says nothing either way.
    pub fn records_holds(self) -> bool {
        self.numbers() >= Self::FifteenFive.numbers()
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
        Self::find_by(Self::numbers, (numbers.major, numbers.minor))
            .filter(|version| version.reads())
    }

    /// whether the bench reads a trace of this version: the minors of the trace crate's own major
    /// that its reader takes, since every trace it reads goes through that crate's reader.
    pub fn reads(self) -> bool {
        let (major, minor) = self.numbers();
        major == TraceVersion::MAJOR
            && (TraceVersion::OLDEST_MINOR..=TraceVersion::MINOR).contains(&minor)
    }
}

/// a trace as the bench read it.
#[derive(Debug)]
pub struct Read {
    pub version: ReadVersion,
    /// when the trace started on the machine's monotonic clock, as its header says: what puts its
    /// times on another process's clock.
    pub started_ns: u64,
    pub lines: Vec<Line>,
}

impl Read {
    pub fn view(&self) -> Lines<'_> {
        Lines {
            started_ns: self.started_ns,
            lines: &self.lines,
        }
    }
}

/// a read trace's lines with where it started on the monotonic clock, as its readers take them.
#[derive(Debug, Clone, Copy)]
pub struct Lines<'a> {
    pub started_ns: u64,
    pub lines: &'a [Line],
}

/// reads a trace in a version the bench takes, as the trace crate reads its own, and says which
/// version it was and where it started.
pub fn read(text: &str) -> Result<Read, String> {
    let (header, _) = text.split_once('\n').unwrap_or((text, ""));
    let header: serde_json::Value =
        serde_json::from_str(header).map_err(|error| format!("line 1: {error}"))?;
    let numbers = VersionNumbers::deserialize(&header["schema_version"])
        .map_err(|error| format!("line 1: {error}"))?;
    let started_ns = header["started_at_monotonic_ns"]
        .as_u64()
        .ok_or_else(|| "line 1: no header says where the trace started".to_owned())?;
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
    shikumi_trace::read_with(text, Unmounts::Measured)
        .map(|lines| Read {
            version,
            started_ns,
            lines,
        })
        .map_err(|error| error.to_string())
}

/// the trace at `path`, read as [`read`] reads one, an error naming the file.
pub(crate) fn read_file(path: &Path) -> Result<Read, String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    read(&text).map_err(|e| format!("{}: {e}", path.display()))
}

/// where the job kept `record`'s trace in `traces`, kept or not, with the candidate it names.
/// none for Cargo's record or one that built nothing.
fn kept_as(record: &Record, traces: &Path) -> Option<(PathBuf, String)> {
    if record.candidate().mechanism == Mechanism::Cargo {
        return None;
    }
    let candidate = crate::placement::candidate(record.built()?, record.placement());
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
    Some((path, candidate))
}

/// where the job kept `record`'s trace in `traces`, if it kept one, with the candidate it names.
pub(crate) fn kept_path(record: &Record, traces: &Path) -> Option<(PathBuf, String)> {
    kept_as(record, traces).filter(|(path, _)| path.exists())
}

/// a job's kept trace of one Shikumi build, read.
#[derive(Debug)]
pub(crate) struct Kept {
    pub(crate) path: PathBuf,
    pub(crate) candidate: String,
    /// where the trace started on the monotonic clock, as its header says.
    pub(crate) started_ns: u64,
    pub(crate) lines: Vec<Line>,
}

impl Kept {
    pub(crate) fn view(&self) -> Lines<'_> {
        Lines {
            started_ns: self.started_ns,
            lines: &self.lines,
        }
    }
}

/// `record`'s trace as the job kept it in `traces`, or none for Cargo's record, one that built
/// nothing, or one whose trace the job didn't keep.
pub(crate) fn kept(record: &Record, traces: &Path) -> Result<Option<Kept>, String> {
    let Some((path, candidate)) = kept_as(record, traces) else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }
    let Read {
        started_ns, lines, ..
    } = read_file(&path)?;
    Ok(Some(Kept {
        path,
        candidate,
        started_ns,
        lines,
    }))
}

impl Kept {
    /// the build the kept trace is of, as the readers name one: its round, its row and its
    /// candidate.
    pub(crate) fn build(&self, record: &Record) -> String {
        format!(
            "round {} {} {}",
            record.iteration(),
            record.scenario().name(),
            self.candidate
        )
    }
}

/// what `each` makes of every record in `records` whose trace the job kept in `traces`, each
/// record read on the pool, everything it gives in `records`' order. a record whose trace wasn't
/// kept gives nothing.
pub(crate) fn each_kept<R, T, I>(
    records: &[R],
    traces: &Path,
    each: impl Fn(&Record, Kept) -> Result<I, String> + Sync,
) -> Result<Vec<T>, String>
where
    R: std::borrow::Borrow<Record> + Sync,
    T: Send,
    I: IntoIterator<Item = T> + Send,
{
    use shikumi_parallel::rayon::prelude::*;
    let read: Vec<Option<I>> = records
        .par_iter()
        .map(|record| record.borrow())
        .map(|record| match kept(record, traces)? {
            Some(kept) => each(record, kept).map(Some),
            None => Ok(None),
        })
        .collect::<Result<_, String>>()?;
    Ok(read.into_iter().flatten().flatten().collect())
}

/// `lines`, a test's trace whose first line is its header, written as the trace crate writes
/// each line and read back as the bench reads a kept trace.
#[cfg(test)]
pub(crate) fn read_lines(lines: &[Line]) -> Read {
    let text: String = lines
        .iter()
        .map(|line| serde_json::to_string(line).expect("a line serializes") + "\n")
        .collect();
    read(&text).unwrap_or_else(|error| panic!("the test's trace doesn't read back: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a park of a worker and the unpark that ended it, as a build's hooks write them.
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
        trace.waits().record_lock(
            std::path::Path::new("/state/ingest.lock"),
            None,
            now,
            now + 3,
        );
        trace.added(["/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-added".to_owned()]);
        trace.build(shikumi_trace::BuildLine {
            reused: Some(3),
            ..shikumi_trace::BuildLine::default()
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

    // a trace the trace crate writes reads back as the current version, with every line and the
    // start its header names.
    #[test]
    fn a_written_trace_reads_as_the_current_version() {
        let text = written();
        let read = read(&text).unwrap();
        assert_eq!(read.version, ReadVersion::CURRENT);
        assert_eq!(read.lines.len(), text.lines().count());
        let Some(Line::Header(header)) = read.lines.first() else {
            panic!("the trace reads without its header first: {:?}", read.lines);
        };
        assert_eq!(read.started_ns, header.started_at_monotonic_ns);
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
            (TraceVersion::MAJOR - 2, 99),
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
