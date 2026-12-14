//! `bar seed-waits`: each timed Shikumi build's waits for its worktree's keep in flight, beside the
//! keep it waited for, from the owner traces of the untimed builds that led to it: how long the
//! keep ran, ending where against the wait, and its walk, hash, record and writeback, with the rest
//! of its span a remainder, and its stretch from hash to record split by what its writer did.

use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Line, Step};

use crate::record::{Record, Scenario};

/// a part of a session's keep, in the order a keep runs them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeepPart {
    Walk,
    Hash,
    /// its whole write: the steps the committer's timing splits it into, or, in a trace from
    /// before that split, its record step alone.
    Record,
    Writeback,
}

impl KeepPart {
    /// the part of a keep `step` is, if it's one; every step is named, so a new step fails to
    /// build here until it's placed.
    pub fn of(step: Step) -> Option<Self> {
        match step {
            Step::KeepWalk => Some(Self::Walk),
            Step::KeepHash => Some(Self::Hash),
            Step::KeepQueue
            | Step::KeepLock
            | Step::KeepGroup
            | Step::KeepRecord
            | Step::KeepCommit
            | Step::KeepCheckpoint
            | Step::KeepSync => Some(Self::Record),
            Step::KeepWriteback => Some(Self::Writeback),
            Step::State
            | Step::Connect
            | Step::ClientConfiguration
            | Step::Evaluation
            | Step::Planning
            | Step::SourceScan
            | Step::SourceAdd
            | Step::ValidityQuery
            | Step::KeyedStage
            | Step::KeyedPlace
            | Step::KeyedRegister
            | Step::EvaluationStore
            | Step::RealLocation
            | Step::TwinMirror
            | Step::Hold
            | Step::DrvSynthesis
            | Step::ReadsKey
            | Step::DrvWrite
            | Step::Build
            | Step::Readdress
            | Step::OutputAdd
            | Step::Rooting
            | Step::RootingFiles
            | Step::RunSetup
            | Step::ProcessStart
            | Step::SandboxSetup
            | Step::Compile
            | Step::Link
            | Step::Unpack
            | Step::IncrementalState
            | Step::SeedWait
            | Step::Checkpoint
            | Step::KeepMark
            | Step::SetAside
            | Step::Results
            | Step::OwnerStart
            | Step::DaemonRead
            | Step::ProjectModel
            | Step::CallerVariables
            | Step::Naming
            | Step::Install
            | Step::Substitution
            | Step::GarbageCollection
            | Step::CacheUpkeep
            | Step::MemorySweep
            | Step::Landing
            | Step::CacheSweep
            | Step::Eviction => None,
        }
    }
}

/// a keep a lead's owner made, on the timed build's clock: nanoseconds after its trace started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keep {
    pub from_ns: i64,
    pub to_ns: i64,
    /// its walk, hash, record and writeback, each its spans' summed length, in that order.
    pub parts_ns: [u64; 4],
    /// where its hash's work went over the pool's threads, where the trace says.
    pub hashing: Option<shikumi_trace::Spread>,
    /// from the end of its hash to the start of its write, where both were traced.
    pub queue: Option<Queue>,
    /// its write split as the committer timed it, where the trace records the split.
    pub write: Option<Write>,
    /// the other keeps its record's transaction wrote: those whose record span is its own.
    pub transaction: Vec<String>,
    /// the machine's stall over its record, where the job's cores record was given and sampled it.
    pub record_stalled: Option<crate::admission_waits::Stalled>,
}

/// a keep's write, from its queue's start to its WAL sync's end, split by where its time went:
/// waiting in the committer's queue, its transaction waiting for SQLite's write lock, the other
/// writes of its group, its rows, SQLite's commit, the checkpoint SQLite ran inside it, and the
/// WAL's sync, with what none covers a remainder; and the WAL's size in pages its commit's hook
/// read. a trace from before the sync, or the checkpoint, was timed apart has it inside the
/// commit, and no pages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Write {
    pub from_ns: i64,
    pub to_ns: i64,
    pub queue_ns: u64,
    pub lock_ns: u64,
    pub group_ns: u64,
    pub rows_ns: u64,
    pub commit_ns: u64,
    pub checkpoint_ns: u64,
    pub sync_ns: u64,
    pub remainder_ns: u64,
    pub wal_pages: Option<u32>,
}

/// a keep's stretch from its hash's end to its record's start, split by what its owner's writer
/// was doing: writing other keeps, each named, waiting for a lock or the state database, or
/// finishing an earlier transaction's writebacks, with what none covers a remainder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queue {
    pub from_ns: i64,
    pub to_ns: i64,
    /// the units whose keeps' writes ran inside the stretch, in the order they began there.
    pub ahead: Vec<String>,
    /// the stretch covered by those writes, each instant once however many shared it.
    pub ahead_write_ns: u64,
    /// the longest of those writes' steps that reached into the stretch.
    pub longest: Option<Longest>,
    /// the stretch covered by the owner's lock and database waits and not by a write.
    pub writer_waits_ns: u64,
    /// the stretch covered by none of those and by an earlier transaction's writebacks: from its
    /// record's end to the end of the last of its keeps' writebacks after it, which the writer
    /// starts before it takes the next transaction.
    pub earlier_writebacks_ns: u64,
    pub remainder_ns: u64,
}

/// one step of another keep's write, whole, and how much of it fell inside a keep's stretch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Longest {
    pub unit: String,
    pub step: Step,
    pub ns: u64,
    pub inside_ns: u64,
}

/// what an owner's trace says of its writer: each keep's record, as (unit, from, to), each
/// writeback, as (unit, from, to), and each lock or database wait, as (from, to), on the timed
/// build's clock.
#[derive(Debug, Default)]
struct Writer {
    records: Vec<(String, i64, i64)>,
    /// each span of each keep's write, its record's among them, with its step.
    writes: Vec<(String, Step, i64, i64)>,
    writebacks: Vec<(String, i64, i64)>,
    waits: Vec<(i64, i64)>,
    /// each transaction finishing: from a record's end to its unit's first writeback after it.
    finishing: Vec<(i64, i64)>,
}

impl Writer {
    /// readies what every keep's [`Writer::queue`] reads: the writes and waits in the order they
    /// began, and the transactions' finishing worked out once, each record's unit's writebacks
    /// found by its unit.
    fn finish(&mut self) {
        self.writes.sort_unstable_by_key(|&(_, _, a, _)| a);
        self.waits.sort_unstable();
        let mut written_back: std::collections::HashMap<&str, Vec<(i64, i64)>> =
            std::collections::HashMap::new();
        for (unit, a, b) in &self.writebacks {
            written_back
                .entry(unit.as_str())
                .or_default()
                .push((*a, *b));
        }
        for backs in written_back.values_mut() {
            backs.sort_unstable();
        }
        self.finishing = self
            .records
            .iter()
            .filter_map(|(kept, _, recorded)| {
                let backs = written_back.get(kept.as_str())?;
                let from = backs.partition_point(|&(a, _)| a < *recorded);
                let end = backs[from..].iter().map(|&(_, b)| b).min()?;
                Some((*recorded, end))
            })
            .collect();
    }

    /// the stretch from `from` to `to` of the keep of `unit`, split as [`Queue`] says.
    fn queue(&self, unit: &str, from: i64, to: i64) -> Queue {
        let clip = |a: i64, b: i64| (a.max(from), b.min(to));
        // the other keeps' whole writes, which their record steps sit inside where the committer's
        // timing split them: the stretch's time and its names both come from these.
        let begun = self.writes.partition_point(|&(_, _, a, _)| a < to);
        let others: Vec<&(String, Step, i64, i64)> = self.writes[..begun]
            .iter()
            .filter(|(kept, _, _, b)| kept != unit && *b > from)
            .collect();
        let mut began: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
        for (kept, _, a, _) in &others {
            let first = began.entry(kept.as_str()).or_insert(*a);
            *first = (*first).min(*a);
        }
        let mut ahead: Vec<(i64, &str)> = began.into_iter().map(|(kept, a)| (a, kept)).collect();
        ahead.sort_unstable();
        let longest = others
            .iter()
            .max_by_key(|(_, _, a, b)| b - a)
            .map(|(kept, step, a, b)| {
                let (inside_from, inside_to) = clip(*a, *b);
                Longest {
                    unit: kept.clone(),
                    step: *step,
                    ns: u64::try_from(b - a).unwrap_or(0),
                    inside_ns: u64::try_from(inside_to - inside_from).unwrap_or(0),
                }
            });
        let records: Vec<(i64, i64)> = others.iter().map(|(_, _, a, b)| clip(*a, *b)).collect();
        let waited = self.waits.partition_point(|&(a, _)| a < to);
        let waits: Vec<(i64, i64)> = self.waits[..waited]
            .iter()
            .filter(|(_, b)| *b > from)
            .map(|&(a, b)| clip(a, b))
            .collect();
        let finishing: Vec<(i64, i64)> = self
            .finishing
            .iter()
            .map(|&(a, b)| clip(a, b))
            .filter(|(a, b)| a < b)
            .collect();
        let ahead_write_ns = covered(&records);
        let both = covered(&records.iter().chain(&waits).copied().collect::<Vec<_>>());
        let all = covered(
            &records
                .iter()
                .chain(&waits)
                .chain(&finishing)
                .copied()
                .collect::<Vec<_>>(),
        );
        let span = u64::try_from(to - from).unwrap_or(0);
        Queue {
            from_ns: from,
            to_ns: to,
            ahead: ahead.into_iter().map(|(_, kept)| kept.to_owned()).collect(),
            ahead_write_ns,
            longest,
            writer_waits_ns: both - ahead_write_ns,
            earlier_writebacks_ns: all - both,
            remainder_ns: span.saturating_sub(all),
        }
    }
}

/// what a keep's owner trace says beyond its parts' lengths: its owner, by its place among the
/// owners read, its hash's end, its whole write's span and its record step's, and its write's
/// split, where the trace has one.
#[derive(Debug, Default)]
struct Ends {
    owner: usize,
    hashed: Option<i64>,
    write: Option<(i64, i64)>,
    record: Option<(i64, i64)>,
    split: Option<Write>,
}

/// how long `stretches` cover, each instant once.
fn covered(stretches: &[(i64, i64)]) -> u64 {
    crate::perf_data::merged(stretches)
        .iter()
        .map(|&(a, b)| u64::try_from(b - a).unwrap_or(0))
        .sum()
}

/// one `seed-wait` of a timed build, and the keep of its unit it waited for, where a lead's owner
/// traced one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    pub row: Scenario,
    pub candidate: String,
    pub round: u32,
    pub unit: String,
    pub from_ns: u64,
    pub to_ns: u64,
    pub keep: Option<Keep>,
}

/// every timed Shikumi build's seed waits among `records`, from the traces the job kept in
/// `traces`, in `records`' order, each build read on the pool.
pub fn read_job(
    records: &[Record],
    traces: &Path,
    samples: Option<&[crate::cores::Sample]>,
) -> Result<Vec<Waited>, String> {
    let read: Vec<Vec<Waited>> = records
        .par_iter()
        .map(|record| {
            // the path alone: the waits read the trace themselves.
            let Some((path, candidate)) = crate::traces::kept_path(record, traces) else {
                return Ok(Vec::new());
            };
            waits_of(
                &path,
                (record.scenario(), candidate, record.iteration()),
                samples,
            )
        })
        .collect::<Result<_, String>>()?;
    Ok(read.into_iter().flatten().collect())
}

/// each wait as a line.
pub fn render(waits: &[Waited]) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let signed_ms = |ns: i64| ns as f64 / 1e6;
    let mut out = String::new();
    for wait in waits {
        out.push_str(&format!(
            "round {} {} {}, {}: waited {:.3} ms, from {:.3} to {:.3} ms; ",
            wait.round,
            wait.row.name(),
            wait.candidate,
            wait.unit,
            ms(wait.to_ns.saturating_sub(wait.from_ns)),
            ms(wait.from_ns),
            ms(wait.to_ns)
        ));
        let Some(keep) = &wait.keep else {
            out.push_str("no lead's owner traced a keep of it\n");
            continue;
        };
        let ran = keep.to_ns - keep.from_ns;
        let after = keep.to_ns - wait.to_ns as i64;
        let [walk, hash, record, writeback] = keep.parts_ns;
        let parts: u64 = keep.parts_ns.iter().sum();
        let remainder = u64::try_from(ran).unwrap_or(0).saturating_sub(parts);
        out.push_str(&format!(
            "the lead's keep of it ran {:.3} ms, from {:.3} to {:.3} ms, ending {:.3} ms {} the \
             wait: walk {:.3}, hash {:.3}, record {:.3}, writeback {:.3} ms, remainder {:.3} ms\n",
            signed_ms(ran),
            signed_ms(keep.from_ns),
            signed_ms(keep.to_ns),
            signed_ms(after.abs()),
            if after < 0 { "before" } else { "after" },
            ms(walk),
            ms(hash),
            ms(record),
            ms(writeback),
            ms(remainder)
        ));
        if let Some(hashing) = &keep.hashing {
            let work = hashing.reading_ns + hashing.computing_ns;
            let threads = match (hashing.on_cpu_ns, hashing.run_delay_ns) {
                (Some(on_cpu), Some(run_delay)) => {
                    // the counters are read around each whole file, its open and its digest's
                    // finish too, which the clocks around its reads and digests leave out: where
                    // they run past the clocked work, the time off a CPU can't be read from them.
                    let counted = on_cpu + run_delay;
                    let off = match work.checked_sub(counted) {
                        Some(off) => format!("off a CPU otherwise {:.3} ms", ms(off)),
                        None => format!(
                            "off a CPU not measured: the counters run {:.3} ms past the clocked \
                             reading and digesting",
                            ms(counted - work)
                        ),
                    };
                    format!(
                        "; of it on a CPU {:.3} ms, waiting for one {:.3} ms, {off}",
                        ms(on_cpu),
                        ms(run_delay)
                    )
                }
                _ => "; its threads' time on and waiting for a CPU unread".to_owned(),
            };
            out.push_str(&format!(
                "  its hash, {:.3} ms: {} files, {} bytes, over the pool's threads {:.3} ms of work, \
                 reading {:.3} ms and digesting {:.3} ms{threads}\n",
                ms(keep.parts_ns[KeepPart::Hash as usize]),
                hashing.items,
                hashing.bytes,
                ms(work),
                ms(hashing.reading_ns),
                ms(hashing.computing_ns)
            ));
        }
        if let Some(queue) = &keep.queue {
            let longest = queue.longest.as_ref().map_or(String::new(), |longest| {
                format!(
                    ", the longest {}'s {} of {:.3} ms, {:.3} ms of it here",
                    longest.unit,
                    longest.step.as_str(),
                    ms(longest.ns),
                    ms(longest.inside_ns)
                )
            });
            out.push_str(&format!(
                "  from its hash's end to its record's start, {:.3} ms: other keeps' writes {:.3} \
                 ms, {} of them ({}){longest}; the writer's lock and database waits {:.3} ms; \
                 earlier transactions' writebacks {:.3} ms; remainder {:.3} ms\n",
                signed_ms(queue.to_ns - queue.from_ns),
                ms(queue.ahead_write_ns),
                queue.ahead.len(),
                queue.ahead.join(", "),
                ms(queue.writer_waits_ns),
                ms(queue.earlier_writebacks_ns),
                ms(queue.remainder_ns)
            ));
        }
        let stall = keep
            .record_stalled
            .map_or("the machine's stall unread".to_owned(), |s| {
                let pair = |stall: Option<crate::record::Stall>| {
                    crate::record::Stall::shown(stall, crate::record::StallUnit::Milliseconds)
                };
                format!(
                    "the machine's stall over the samples around it, some/full ms: I/O {}, CPU {}, \
                 memory {}",
                    pair(s.io),
                    pair(s.cpu),
                    pair(s.memory)
                )
            });
        if let Some(write) = &keep.write {
            let pages = write
                .wal_pages
                .map_or_else(|| "unread".to_owned(), |pages| pages.to_string());
            out.push_str(&format!(
                "  its write, {:.3} ms from {:.3} to {:.3} ms: the committer's queue {:.3} ms, the \
                 write lock {:.3} ms, its group's other writes {:.3} ms, the rows {:.3} ms, the \
                 commit {:.3} ms, the checkpoint inside it {:.3} ms with the WAL at {pages} \
                 pages, the WAL's sync {:.3} ms; remainder {:.3} ms\n",
                signed_ms(write.to_ns - write.from_ns),
                signed_ms(write.from_ns),
                signed_ms(write.to_ns),
                ms(write.queue_ns),
                ms(write.lock_ns),
                ms(write.group_ns),
                ms(write.rows_ns),
                ms(write.commit_ns),
                ms(write.checkpoint_ns),
                ms(write.sync_ns),
                ms(write.remainder_ns)
            ));
        }
        out.push_str(&format!(
            "  its record's transaction wrote {} other keeps; {stall}\n",
            keep.transaction.len()
        ));
    }
    out
}

/// the seed waits of the timed build whose kept trace is `kept`, of `row`, `candidate` and `round`.
fn waits_of(
    kept: &Path,
    (row, candidate, round): (Scenario, String, u32),
    samples: Option<&[crate::cores::Sample]>,
) -> Result<Vec<Waited>, String> {
    let crate::traces::Read {
        started_ns: start,
        lines,
        ..
    } = crate::traces::read_file(kept)?;
    let kept_at = kept
        .to_str()
        .and_then(|path| path.strip_suffix(".jsonl"))
        .ok_or_else(|| format!("{} isn't a kept trace's name", kept.display()))?;
    // every keep the leads' owners traced, by unit, on the timed build's clock, with the owner it's
    // in and its hash's end and record's start; and each owner's writer.
    let mut keeps: Vec<(String, Keep)> = Vec::new();
    // each unit's keeps by their place in `keeps`, in the order they were found, so a part's
    // keep is found among its own unit's alone.
    let mut keeps_of: std::collections::HashMap<String, Vec<usize>> =
        std::collections::HashMap::new();
    let mut ends: Vec<Ends> = Vec::new();
    let mut writers: Vec<Writer> = Vec::new();
    for index in 0.. {
        let lead = crate::bar::lead_kept_as(kept_at, index);
        if !lead.exists() {
            break;
        }
        for which in [
            shikumi_rust::OwnerTrace::Started,
            shikumi_rust::OwnerTrace::Waited,
        ] {
            let owner = which.of(&lead);
            if !owner.exists() {
                continue;
            }
            let owned = crate::traces::read_file(&owner)?;
            let shift = i128::from(owned.started_ns) - i128::from(start);
            let owned = owned.lines;
            let on_ours = |ns: u64| i64::try_from(i128::from(ns) + shift).unwrap_or(i64::MAX);
            let index = writers.len();
            let mut writer = Writer::default();
            for wait in owned.iter().filter_map(Line::wait) {
                if matches!(
                    wait.kind(),
                    shikumi_trace::WaitKind::Lock | shikumi_trace::WaitKind::Database
                ) {
                    writer
                        .waits
                        .push((on_ours(wait.began_ns()), on_ours(wait.ended_ns())));
                }
            }
            for span in crate::steps::spans(&owned) {
                let Some(unit) = span.unit() else { continue };
                let unit = unit.to_string();
                let (from, to) = (on_ours(span.start_ns()), on_ours(span.end_ns()));
                if span.step() == Step::IncrementalState {
                    keeps_of.entry(unit.clone()).or_default().push(keeps.len());
                    keeps.push((
                        unit,
                        Keep {
                            from_ns: from,
                            to_ns: to,
                            parts_ns: [0; 4],
                            hashing: None,
                            queue: None,
                            write: None,
                            transaction: Vec::new(),
                            record_stalled: None,
                        },
                    ));
                    ends.push(Ends {
                        owner: index,
                        ..Ends::default()
                    });
                } else if let Some(part) = KeepPart::of(span.step())
                    && let Some(at) = keeps_of.get(&unit).and_then(|ats| {
                        ats.iter()
                            .rev()
                            .copied()
                            .find(|&at| keeps[at].1.from_ns <= from)
                    })
                {
                    let length = span.end_ns().saturating_sub(span.start_ns());
                    keeps[at].1.parts_ns[part as usize] += length;
                    let end = &mut ends[at];
                    if part == KeepPart::Record {
                        let write = end.write.get_or_insert((from, to));
                        *write = (write.0.min(from), write.1.max(to));
                        writer.writes.push((unit.clone(), span.step(), from, to));
                    }
                    let split = || Write::default();
                    match span.step() {
                        Step::KeepHash => {
                            end.hashed = Some(to);
                            keeps[at].1.hashing = span.spread();
                        }
                        Step::KeepRecord => {
                            end.record.get_or_insert((from, to));
                            if let Some(split) = &mut end.split {
                                split.rows_ns += length;
                            }
                            writer.records.push((unit, from, to));
                        }
                        Step::KeepQueue => end.split.get_or_insert_with(split).queue_ns += length,
                        Step::KeepLock => end.split.get_or_insert_with(split).lock_ns += length,
                        Step::KeepGroup => end.split.get_or_insert_with(split).group_ns += length,
                        Step::KeepSync => end.split.get_or_insert_with(split).sync_ns += length,
                        Step::KeepCommit => {
                            let split = end.split.get_or_insert_with(split);
                            split.commit_ns += length;
                            split.wal_pages = split.wal_pages.or(span.wal_pages());
                        }
                        Step::KeepCheckpoint => {
                            let split = end.split.get_or_insert_with(split);
                            split.checkpoint_ns += length;
                            split.wal_pages = split.wal_pages.or(span.wal_pages());
                        }
                        Step::KeepWriteback => writer.writebacks.push((unit, from, to)),
                        _ => {}
                    }
                }
            }
            writer.finish();
            writers.push(writer);
        }
    }
    for ((unit, keep), end) in keeps.iter_mut().zip(ends) {
        let (Some((write_from, write_to)), Some((record_from, record_to))) =
            (end.write, end.record)
        else {
            continue;
        };
        if let Some(from) = end.hashed {
            keep.queue = Some(writers[end.owner].queue(unit, from, write_from));
        }
        keep.write = end.split.map(|split| {
            let parts = split.queue_ns + split.lock_ns + split.group_ns + split.rows_ns;
            let span = u64::try_from(write_to - write_from).unwrap_or(0);
            Write {
                from_ns: write_from,
                to_ns: write_to,
                remainder_ns: span
                    .saturating_sub(parts + split.commit_ns + split.checkpoint_ns + split.sync_ns),
                ..split
            }
        });
        let owner = end.owner;
        keep.transaction = writers[owner]
            .records
            .iter()
            .filter(|(kept, a, b)| kept != unit && *a == record_from && *b == record_to)
            .map(|(kept, _, _)| kept.clone())
            .collect();
        keep.record_stalled = samples.and_then(|samples| {
            crate::admission_waits::stalled_over(
                samples,
                start,
                u64::try_from(record_from).ok()?,
                u64::try_from(record_to).ok()?,
            )
        });
    }
    let mut by_unit: std::collections::HashMap<&str, Vec<&Keep>> = std::collections::HashMap::new();
    for (kept, keep) in &keeps {
        by_unit.entry(kept.as_str()).or_default().push(keep);
    }
    Ok(crate::steps::spans(&lines)
        .iter()
        .filter(|span| span.step() == Step::SeedWait)
        .filter_map(|span| Some((span.unit()?.to_string(), span.start_ns(), span.end_ns())))
        .map(|(unit, from_ns, to_ns)| {
            // the keep it waited for: of its unit, the one ending nearest the wait's end.
            let keep = by_unit
                .get(unit.as_str())
                .into_iter()
                .flatten()
                .min_by_key(|keep| (keep.to_ns - to_ns as i64).unsigned_abs())
                .map(|keep| (*keep).clone());
            Waited {
                row,
                candidate: candidate.clone(),
                round,
                unit,
                from_ns,
                to_ns,
                keep,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1_000_000;

    /// a trace whose clock starts at `start_ns`, with `lines` after its header.
    fn trace(start_ns: u64, lines: &[Line]) -> String {
        crate::trace_text::trace(start_ns, lines)
    }

    fn span(step: &str, unit: &str, start: u64, end: u64) -> Line {
        let step = Step::named(step).expect("a step the trace names");
        crate::trace_text::started(step, Some(unit), (start, end))
    }

    /// a's keep-hash span from 10 to 20 ms, its three files' 12 KiB spread over 12 ms reading and
    /// 6 ms computing, 10 ms of it on a CPU and `run_delay_ns` waiting for one.
    fn hashed(run_delay_ns: u64) -> Line {
        let spread = shikumi_trace::Spread {
            items: 3,
            bytes: 12288,
            reading_ns: 12 * MS,
            computing_ns: 6 * MS,
            on_cpu_ns: Some(10 * MS),
            run_delay_ns: Some(run_delay_ns),
        };
        let detail = shikumi_trace::SpanDetail {
            spread: Some(spread),
            ..shikumi_trace::SpanDetail::default()
        };
        detailed("keep-hash", (10 * MS, 20 * MS), detail)
    }

    /// [`span`] of `unit` a, saying `detail` beyond its times.
    fn detailed(step: &str, (start, end): (u64, u64), detail: shikumi_trace::SpanDetail) -> Line {
        let step = Step::named(step).expect("a step the trace names");
        let span = crate::trace_text::span(
            step,
            Some("a"),
            (start, end),
            vec![shikumi_trace::Release::Start],
        );
        Line::Span(span.with_detail(detail))
    }

    // a keep's stretch from its hash's end, at 20 ms, to its record's start, at 60 ms, is split by
    // its writer: b's and c's records cover 20 to 45 ms, each instant once, a lock wait and a
    // database wait cover 45 to 55 ms past them, and 55 to 60 ms is the remainder.
    #[test]
    fn a_keep_s_queue_is_split_by_what_its_writer_did() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        let wait = |on: &str, from: u64, to: u64| {
            let kind = shikumi_trace::WaitKind::named(on).expect("a wait the trace names");
            let times = (from * MS, from * MS, to * MS);
            crate::trace_text::waited(kind, None, Some("/state/ingest.lock"), None, times)
        };
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "a", 0, 80 * MS),
                    span("keep-hash", "a", 10 * MS, 20 * MS),
                    span("incremental-state", "b", 0, 40 * MS),
                    span("keep-record", "b", 20 * MS, 35 * MS),
                    span("incremental-state", "c", 0, 50 * MS),
                    span("keep-record", "c", 30 * MS, 45 * MS),
                    span("keep-record", "a", 60 * MS, 70 * MS),
                    span("incremental-state", "d", 0, 75 * MS),
                    span("keep-record", "d", 60 * MS, 70 * MS),
                    wait("lock", 45, 55),
                    wait("database", 50, 52),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        assert_eq!(
            waits[0].keep.as_ref().map(|keep| keep.transaction.clone()),
            Some(vec!["d".to_owned()]),
            "a's record's transaction"
        );
        let queue = waits[0].keep.as_ref().and_then(|keep| keep.queue.clone());
        assert_eq!(
            queue,
            Some(Queue {
                from_ns: 20 * MS as i64,
                to_ns: 60 * MS as i64,
                ahead: vec!["b".to_owned(), "c".to_owned()],
                ahead_write_ns: 25 * MS,
                // b's and c's records are each 15 ms, all of it inside; the later of equals.
                longest: Some(Longest {
                    unit: "c".to_owned(),
                    step: Step::KeepRecord,
                    ns: 15 * MS,
                    inside_ns: 15 * MS,
                }),
                writer_waits_ns: 10 * MS,
                earlier_writebacks_ns: 0,
                remainder_ns: 5 * MS,
            })
        );
    }

    // b's whole write covers a's stretch from its hash's end, at 20 ms, to its record's start, at
    // 60 ms, from 21 to 55 ms, with no record of b's inside it but its commit's 32 ms: the stretch
    // names b, and its commit as the longest of b's steps there, as the rest of the stretch's time
    // is counted from b's write.
    #[test]
    fn a_keep_s_queue_names_the_writes_its_time_comes_from() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "b", 0, 56 * MS),
                    span("keep-queue", "b", 21 * MS, 22 * MS),
                    span("keep-record", "b", 19 * MS, 20 * MS),
                    span("keep-commit", "b", 23 * MS, 55 * MS),
                    span("keep-writeback", "b", 55 * MS, 56 * MS),
                    span("incremental-state", "a", 0, 80 * MS),
                    span("keep-hash", "a", 10 * MS, 20 * MS),
                    span("keep-record", "a", 60 * MS, 70 * MS),
                    span("keep-writeback", "a", 70 * MS, 71 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let rendered = render(&waits);
        assert!(
            rendered.contains("other keeps' writes 33.000 ms, 1 of them (b), the longest b's keep-commit of 32.000 ms, 32.000 ms of it here;"),
            "{rendered}"
        );
    }

    // the writer recorded b at 20 to 22 ms and finished b's transaction with b's writeback at 60 to
    // 61 ms, so a's stretch from its hash's end, at 25 ms, to its record's start, at 70 ms, waited
    // 36 ms behind that transaction's writebacks, 25 to 61 ms, and 61 to 70 ms is the remainder.
    #[test]
    fn a_keep_s_queue_places_an_earlier_transaction_s_writebacks() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "b", 0, 61 * MS),
                    span("keep-record", "b", 20 * MS, 22 * MS),
                    span("keep-writeback", "b", 60 * MS, 61 * MS),
                    span("incremental-state", "a", 0, 80 * MS),
                    span("keep-hash", "a", 10 * MS, 25 * MS),
                    span("keep-record", "a", 70 * MS, 75 * MS),
                    span("keep-writeback", "a", 75 * MS, 80 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let queue = waits[0].keep.as_ref().and_then(|keep| keep.queue.clone());
        assert_eq!(
            queue,
            Some(Queue {
                from_ns: 25 * MS as i64,
                to_ns: 70 * MS as i64,
                ahead: Vec::new(),
                ahead_write_ns: 0,
                longest: None,
                writer_waits_ns: 0,
                earlier_writebacks_ns: 36 * MS,
                remainder_ns: 9 * MS,
            })
        );
    }

    // a keep's write, from its queue's start at 20 ms to its commit's end at 70 ms, splits into the
    // committer's queue, 5 ms, the wait for the write lock, 20 ms, its group's other writes, 3 and
    // 2 ms around its rows of 4 ms, and the commit, 10 ms, with the 6 ms nothing covers its
    // remainder; the whole write is its record part.
    #[test]
    fn a_keep_s_write_is_split_as_the_committer_timed_it() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "a", 0, 80 * MS),
                    span("keep-hash", "a", 10 * MS, 20 * MS),
                    span("keep-queue", "a", 20 * MS, 25 * MS),
                    span("keep-lock", "a", 25 * MS, 45 * MS),
                    span("keep-group", "a", 45 * MS, 48 * MS),
                    span("keep-record", "a", 48 * MS, 52 * MS),
                    span("keep-group", "a", 52 * MS, 54 * MS),
                    span("keep-commit", "a", 60 * MS, 70 * MS),
                    span("keep-writeback", "a", 70 * MS, 71 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let keep = waits[0].keep.as_ref().unwrap();
        assert_eq!(keep.parts_ns, [0, 10 * MS, 44 * MS, MS]);
        assert_eq!(
            keep.write,
            Some(Write {
                from_ns: 20 * MS as i64,
                to_ns: 70 * MS as i64,
                queue_ns: 5 * MS,
                lock_ns: 20 * MS,
                group_ns: 5 * MS,
                rows_ns: 4 * MS,
                commit_ns: 10 * MS,
                checkpoint_ns: 0,
                sync_ns: 0,
                remainder_ns: 6 * MS,
                wal_pages: None,
            })
        );
        assert_eq!(
            keep.queue.as_ref().map(|queue| queue.to_ns),
            Some(20 * MS as i64)
        );
    }

    // a keep's 10 ms hash spread over the pool: 3 files of 4096 bytes, 12 ms of the threads' time
    // reading and 6 ms digesting, 10 ms of it on a CPU and 2 ms waiting for one, so 6 ms off a
    // CPU otherwise, as a read that faults its pages in waits.
    #[test]
    fn a_keep_s_hash_is_split_by_its_threads_work() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        let hash = hashed(2 * MS);
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "a", 0, 80 * MS),
                    hash,
                    span("keep-record", "a", 30 * MS, 40 * MS),
                    span("keep-writeback", "a", 45 * MS, 46 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let rendered = render(&waits);
        assert!(
            rendered.contains(
                "  its hash, 10.000 ms: 3 files, 12288 bytes, over the pool's threads 18.000 ms of \
                 work, reading 12.000 ms and digesting 6.000 ms; of it on a CPU 10.000 ms, waiting \
                 for one 2.000 ms, off a CPU otherwise 6.000 ms"
            ),
            "{rendered}"
        );
    }

    // a hash whose threads' counters, which also cover each file's open and its digest's finish,
    // read 10 ms on a CPU and 10 ms waiting for one over 18 ms of clocked reading and digesting:
    // the 2 ms past the clocks is named, and no negative time off a CPU is printed, since the
    // clocks don't cover all the counters do.
    #[test]
    fn a_hash_whose_counters_run_past_its_clocked_work_prints_no_negative_part() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        let hash = hashed(10 * MS);
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "a", 0, 80 * MS),
                    hash,
                    span("keep-record", "a", 30 * MS, 40 * MS),
                    span("keep-writeback", "a", 45 * MS, 46 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let rendered = render(&waits);
        assert!(
            rendered.contains(
                "; of it on a CPU 10.000 ms, waiting for one 10.000 ms, off a CPU not measured: \
                 the counters run 2.000 ms past the clocked reading and digesting"
            ),
            "{rendered}"
        );
        assert!(!rendered.contains("otherwise -"), "{rendered}");
    }

    // a keep whose commit is 10 ms and whose WAL sync after it is 5 ms: the write ends with the
    // sync, and the sync is its own part.
    #[test]
    fn a_keep_s_sync_is_its_own_part_of_its_write() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "a", 0, 80 * MS),
                    span("keep-hash", "a", 10 * MS, 20 * MS),
                    span("keep-queue", "a", 20 * MS, 25 * MS),
                    span("keep-record", "a", 25 * MS, 30 * MS),
                    span("keep-commit", "a", 30 * MS, 40 * MS),
                    span("keep-sync", "a", 40 * MS, 45 * MS),
                    span("keep-writeback", "a", 45 * MS, 46 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let rendered = render(&waits);
        assert!(
            rendered.contains(
                "its write, 25.000 ms from 20.000 to 45.000 ms: the committer's queue 5.000 ms, the \
                 write lock 0.000 ms, its group's other writes 0.000 ms, the rows 5.000 ms, the \
                 commit 10.000 ms, the checkpoint inside it 0.000 ms with the WAL at unread \
                 pages, the WAL's sync 5.000 ms; remainder 0.000 ms"
            ),
            "{rendered}"
        );
    }

    // a keep's commit that ran SQLite's checkpoint at its WAL hook: 4 ms of frames, a 30 ms
    // checkpoint and 1 ms after it, the WAL at 1200 pages, each its own part of the write.
    #[test]
    fn a_checkpoint_inside_a_keep_s_commit_is_its_own_part_with_the_wal_s_pages() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(1000 * MS, &[span("seed-wait", "a", 5 * MS, 80 * MS)]),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        let paged = |step: &str, start: u64, end: u64| {
            let detail = shikumi_trace::SpanDetail {
                wal_pages: Some(1200),
                ..shikumi_trace::SpanDetail::default()
            };
            detailed(step, (start, end), detail)
        };
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                1000 * MS,
                &[
                    span("incremental-state", "a", 0, 80 * MS),
                    span("keep-hash", "a", 10 * MS, 20 * MS),
                    span("keep-queue", "a", 20 * MS, 25 * MS),
                    span("keep-record", "a", 25 * MS, 30 * MS),
                    paged("keep-commit", 30 * MS, 34 * MS),
                    paged("keep-checkpoint", 34 * MS, 64 * MS),
                    paged("keep-commit", 64 * MS, 65 * MS),
                    span("keep-writeback", "a", 65 * MS, 66 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        let rendered = render(&waits);
        assert!(
            rendered.contains(
                "the rows 5.000 ms, the commit 5.000 ms, the checkpoint inside it 30.000 ms with \
                 the WAL at 1200 pages, the WAL's sync 0.000 ms; remainder 0.000 ms"
            ),
            "{rendered}"
        );
    }

    // a timed build's wait for a unit's keep is set beside the lead owner's keep of that unit, on
    // the timed build's clock: the keep's length, where it ended against the wait, its four parts,
    // and the rest of its span a remainder. a wait whose unit no lead's owner kept says so.
    #[test]
    fn a_seed_wait_is_set_beside_the_lead_s_keep_of_its_unit() {
        let directory = tempfile::tempdir().unwrap();
        let kept = directory.path().join("round-0-edit-after-cold-c.jsonl");
        std::fs::write(
            &kept,
            trace(
                1000 * MS,
                &[
                    span("seed-wait", "a", 70 * MS, 410 * MS),
                    span("seed-wait", "b", 70 * MS, 80 * MS),
                ],
            ),
        )
        .unwrap();
        let lead = directory
            .path()
            .join("round-0-edit-after-cold-c-lead.jsonl");
        std::fs::write(&lead, trace(900 * MS, &[])).unwrap();
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(
                920 * MS,
                &[
                    span("incremental-state", "a", 30 * MS, 490 * MS),
                    span("keep-walk", "a", 30 * MS, 31 * MS),
                    span("keep-hash", "a", 31 * MS, 38 * MS),
                    span("keep-record", "a", 49 * MS, 489 * MS),
                    span("keep-writeback", "a", 489 * MS, 490 * MS),
                ],
            ),
        )
        .unwrap();
        let waits = waits_of(&kept, (Scenario::EditAfterCold, "c".to_owned(), 0), None).unwrap();
        assert_eq!(
            waits[0].keep,
            Some(Keep {
                from_ns: -50 * MS as i64,
                to_ns: 410 * MS as i64,
                parts_ns: [MS, 7 * MS, 440 * MS, MS],
                queue: Some(Queue {
                    from_ns: -42 * MS as i64,
                    to_ns: -31 * MS as i64,
                    ahead: Vec::new(),
                    ahead_write_ns: 0,
                    longest: None,
                    writer_waits_ns: 0,
                    earlier_writebacks_ns: 0,
                    remainder_ns: 11 * MS,
                }),
                hashing: None,
                write: None,
                transaction: Vec::new(),
                record_stalled: None,
            })
        );
        let rendered = render(&waits);
        assert!(
            rendered.contains(
                "round 0 edit-after-cold c, a: waited 340.000 ms, from 70.000 to 410.000 ms; the \
                 lead's keep of it ran 460.000 ms, from -50.000 to 410.000 ms, ending 0.000 ms \
                 after the wait: walk 1.000, hash 7.000, record 440.000, writeback 1.000 ms, \
                 remainder 11.000 ms"
            ) && rendered.contains(
                "round 0 edit-after-cold c, b: waited 10.000 ms, from 70.000 to 80.000 ms; no \
                 lead's owner traced a keep of it"
            ),
            "{rendered}"
        );
    }
}
