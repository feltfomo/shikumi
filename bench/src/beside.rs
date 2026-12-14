//! `bar beside`: each timed Shikumi build's long steps on its critical path, and beside each what
//! else ran: every span of every other Shikumi process of the round that overlaps it, by process
//! and step, with the stretch none covers as its own remainder; each of the build's lock waits in
//! it, put on the holds of that lock that cover it; and the machine's stall on storage I/O over
//! it, from the bar's cores record. it also gives every checkpoint in the round's traces with the
//! timed builds it ran beside. a trace's times are put on the monotonic clock by its header's
//! start, which every process on the machine shares.

use std::collections::BTreeMap;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::{Line, LockLine, Span, Step, WaitKind, WaitLine};

use crate::record::{Record, Stall};

/// a lock wait shorter than this isn't listed: an uncontended take still costs its open and its
/// lock, tens of microseconds, and no holder is behind it.
pub const LOCK_WAIT_NS: u64 = 100_000;

/// one of a round's traces: the process a kept trace file's name says it is, and what it
/// recorded, its times offsets from `started_ns` on the monotonic clock.
#[derive(Debug, Clone)]
pub struct Traced {
    pub label: String,
    pub started_ns: u64,
    pub spans: Vec<Span>,
    pub lock_waits: Vec<WaitLine>,
    pub locks: Vec<LockLine>,
    /// whether its version writes a lock line for every lock its process held.
    pub records_holds: bool,
}

impl Traced {
    /// the trace `read`, as the process `label`.
    pub fn of(
        label: String,
        crate::traces::Read {
            version,
            started_ns,
            lines,
        }: &crate::traces::Read,
    ) -> Self {
        Self {
            label,
            started_ns: *started_ns,
            spans: crate::steps::spans(lines),
            lock_waits: lines
                .iter()
                .filter_map(Line::wait)
                .filter(|wait| wait.kind() == WaitKind::Lock)
                .cloned()
                .collect(),
            locks: lines
                .iter()
                .filter_map(|line| match line {
                    Line::Lock(lock) => Some(lock.clone()),
                    _ => None,
                })
                .collect(),
            records_holds: version.records_holds(),
        }
    }
}

/// the round and the process a kept trace's file name says: a build's trace, `.jsonl`, and its
/// owner's, `.jsonl.ingest`, for the timed build and for each lead (`-lead`, `-lead-1`) alike.
pub fn label(name: &str) -> Option<(u32, String)> {
    let (round, rest) = name.strip_prefix("round-")?.split_once('-')?;
    let round = round.parse().ok()?;
    match rest.strip_suffix(".jsonl.ingest") {
        Some(build) => Some((round, format!("{build}'s owner"))),
        None => Some((round, rest.strip_suffix(".jsonl")?.to_owned())),
    }
}

/// what the machine's stall over a long step reads as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallRead {
    /// no cores record was given.
    NotGiven,
    /// the record has no sample before and after the step with the machine's pressure in both.
    NotRead,
    Read(Stall),
}

/// a hold of a lock, by the process whose trace has it, on the monotonic clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub label: String,
    pub step: Option<Step>,
    /// the code that took it, as [`shikumi_trace::WakeSite::named`] names it.
    pub site: String,
    pub taken_ns: u64,
    /// none for a lock still held as its trace finished.
    pub released_ns: Option<u64>,
    /// how much of the wait it covers.
    pub over_ns: u64,
}

/// who held a lock over a wait for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holders {
    /// the holds of the round's traces that cover the wait, the most covering first.
    Held(Vec<Holder>),
    /// every trace of the round writes its holds, and none covers the wait.
    NoneInTheRound,
    /// no hold covers it, and a trace of the round is of a version that doesn't write holds.
    NotRecorded,
}

/// one of the build's lock waits in a long step, on the monotonic clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockWait {
    pub path: String,
    /// the code that waited, as [`shikumi_trace::WakeSite::named`] names it.
    pub site: String,
    pub from_ns: u64,
    pub to_ns: u64,
    pub holders: Holders,
}

/// one long step on a build's critical path.
#[derive(Debug, Clone, PartialEq)]
pub struct Long {
    pub build: String,
    /// where the build's trace started on the monotonic clock, which its times are offsets from.
    pub started_ns: u64,
    pub step: Step,
    pub unit: Option<String>,
    /// the stretch, in the build's trace's time, from the step's start to where the path leaves
    /// it.
    pub from_ns: u64,
    pub to_ns: u64,
    /// each other process's step that overlapped it, by process, with the overlap, the most
    /// first.
    pub beside: Vec<(String, Step, u64)>,
    /// the stretch's time no other process's span covered.
    pub uncovered_ns: u64,
    pub lock_waits: Vec<LockWait>,
    pub stall: StallRead,
}

/// who of `traced` held the lock `wait` of `waiter` waited on, over the wait: each hold of the
/// same path that overlaps it on the monotonic clock. the hold the wait's own take began starts
/// as the wait ends, so it overlaps nothing of it.
fn holders_of(waiter: &Traced, wait: &WaitLine, traced: &[&Traced]) -> Holders {
    let path = wait.what().map(|what| what.as_str());
    let (from, to) = (
        waiter.started_ns + wait.began_ns(),
        waiter.started_ns + wait.ended_ns(),
    );
    let mut holders: Vec<Holder> = traced
        .iter()
        .flat_map(|holder| {
            holder
                .locks
                .iter()
                .filter(|lock| Some(lock.path().as_str()) == path)
                .filter_map(|lock| {
                    let taken_ns = holder.started_ns + lock.taken_ns();
                    let released_ns = lock.released_ns().map(|ns| holder.started_ns + ns);
                    let over_ns = released_ns
                        .map_or(to, |released| released.min(to))
                        .saturating_sub(taken_ns.max(from));
                    (over_ns > 0).then(|| Holder {
                        label: holder.label.clone(),
                        step: lock.step(),
                        site: shikumi_trace::WakeSite::named(lock.site()),
                        taken_ns,
                        released_ns,
                        over_ns,
                    })
                })
        })
        .collect();
    if holders.is_empty() {
        return if traced.iter().all(|traced| traced.records_holds) {
            Holders::NoneInTheRound
        } else {
            Holders::NotRecorded
        };
    }
    holders.sort_by(|a, b| {
        b.over_ns
            .cmp(&a.over_ns)
            .then_with(|| a.label.cmp(&b.label))
    });
    Holders::Held(holders)
}

/// the stretch of `[at, until)` the spans of `others` cover, by process and step, the most first,
/// and what of it none covers. a process runs many spans of one step at once, one a unit, so each
/// process and step counts the time its spans cover, not their sum.
fn beside_of(others: &[&Traced], (at, until): (u64, u64)) -> (Vec<(String, Step, u64)>, u64) {
    let mut beside: BTreeMap<(&str, Step), Vec<(u64, u64)>> = BTreeMap::new();
    let mut covered: Vec<(u64, u64)> = Vec::new();
    for other in others {
        for span in &other.spans {
            let (start, end) = (
                other.started_ns + span.start_ns(),
                other.started_ns + span.end_ns(),
            );
            let (lap_from, lap_to) = (start.max(at), end.min(until));
            if lap_to > lap_from {
                beside
                    .entry((&other.label, span.step()))
                    .or_default()
                    .push((lap_from, lap_to));
                covered.push((lap_from, lap_to));
            }
        }
    }
    let mut beside: Vec<(String, Step, u64)> = beside
        .into_iter()
        .map(|((label, step), laps)| {
            let covered = crate::perf_data::covered_ns(&laps);
            (label.to_owned(), step, covered)
        })
        .collect();
    beside.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    (
        beside,
        (until - at).saturating_sub(crate::perf_data::covered_ns(&covered)),
    )
}

/// every step on `build`'s critical path that the path stays on for `over_ns` or more, with what
/// of `others`, the round's other traces, ran beside it, and the build's lock waits in it put on
/// the holds of the round's traces, the build's own included. the stall is left unread.
pub fn of(build: (&str, &Traced), others: &[&Traced], over_ns: u64) -> Vec<Long> {
    let (name, traced) = build;
    let every: Vec<&Traced> = others.iter().copied().chain([traced]).collect();
    let mut longs: Vec<Long> = shikumi_trace::path(&traced.spans)
        .into_iter()
        .filter_map(|leg| {
            let span = &traced.spans[leg.span];
            let (from_ns, to_ns) = (span.start_ns(), leg.until_ns.max(span.start_ns()));
            (to_ns - from_ns >= over_ns).then(|| {
                let (at, until) = (traced.started_ns + from_ns, traced.started_ns + to_ns);
                let (beside, uncovered_ns) = beside_of(others, (at, until));
                let lock_waits = traced
                    .lock_waits
                    .iter()
                    .filter(|wait| {
                        wait.ended_ns() - wait.began_ns() >= LOCK_WAIT_NS
                            && wait.began_ns() < to_ns
                            && from_ns < wait.ended_ns()
                    })
                    .map(|wait| LockWait {
                        path: wait
                            .what()
                            .map_or_else(String::new, |what| what.to_string()),
                        site: shikumi_trace::WakeSite::named(wait.site()),
                        from_ns: traced.started_ns + wait.began_ns(),
                        to_ns: traced.started_ns + wait.ended_ns(),
                        holders: holders_of(traced, wait, &every),
                    })
                    .collect();
                Long {
                    build: name.to_owned(),
                    started_ns: traced.started_ns,
                    step: span.step(),
                    unit: span.unit().map(ToString::to_string),
                    from_ns,
                    to_ns,
                    beside,
                    uncovered_ns,
                    lock_waits,
                    stall: StallRead::NotGiven,
                }
            })
        })
        .collect();
    longs.sort_by_key(|long| long.from_ns);
    longs
}

/// a checkpoint of one of a round's traces, named by its process and on the monotonic clock,
/// with the timed builds of the round it overlapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkpoint {
    pub round: u32,
    pub checkpoint: crate::checkpoints::Checkpoint,
    /// each timed build it ran beside, with how long.
    pub beside: Vec<(String, u64)>,
}

/// every checkpoint of `traced`, round `round`'s traces, beside `builds`, the round's timed
/// builds, each named with where its trace starts and ends on the monotonic clock.
pub fn checkpoints(
    round: u32,
    traced: &[&Traced],
    builds: &[(String, u64, u64)],
) -> Vec<Checkpoint> {
    let mut found: Vec<Checkpoint> = traced
        .iter()
        .flat_map(|traced| {
            crate::checkpoints::among(&traced.label, &traced.spans, traced.started_ns)
        })
        .map(|checkpoint| Checkpoint {
            round,
            beside: builds
                .iter()
                .filter_map(|(build, start, end)| {
                    let over = checkpoint
                        .to_ns
                        .min(*end)
                        .saturating_sub(checkpoint.from_ns.max(*start));
                    (over > 0).then(|| (build.clone(), over))
                })
                .collect(),
            checkpoint,
        })
        .collect();
    found.sort_by_key(|checkpoint| checkpoint.checkpoint.from_ns);
    found
}

/// what [`read_job`] reads: every timed build's long steps, then every checkpoint of the job's
/// rounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Beside {
    pub longs: Vec<Long>,
    pub checkpoints: Vec<Checkpoint>,
}

/// every timed Shikumi build's long steps in `records`, from the traces the job kept in `traces`,
/// each beside the round's other traces there, with the stall from `cores`, the bar's cores
/// record, where one is given; and every checkpoint of the rounds' traces. each trace is read
/// once, on the pool.
pub fn read_job(
    records: &[Record],
    traces: &Path,
    over_ns: u64,
    cores: Option<&Path>,
) -> Result<Beside, String> {
    let cores = cores
        .map(|path| {
            std::fs::read_to_string(path)
                .map_err(|e| format!("reading {}: {e}", path.display()))
                .and_then(|text| crate::cores::read(&text))
        })
        .transpose()?;
    let names: Vec<(String, u32, String)> = std::fs::read_dir(traces)
        .map_err(|e| format!("reading {}: {e}", traces.display()))?
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_str()?.to_owned();
            let (round, label) = label(&name)?;
            Some((name, round, label))
        })
        .collect();
    let read: BTreeMap<String, (u32, Traced)> = names
        .into_par_iter()
        .map(|(name, round, label)| {
            let read = crate::traces::read_file(&traces.join(&name))?;
            Ok((name, (round, Traced::of(label, &read))))
        })
        .collect::<Result<_, String>>()?;
    let timed: Vec<(u32, String, String)> = records
        .iter()
        .filter_map(|record| {
            let (path, candidate) = crate::traces::kept_path(record, traces)?;
            let name = path.file_name()?.to_str()?.to_owned();
            read.contains_key(&name).then(|| {
                let build = format!(
                    "round {} {} {candidate}",
                    record.iteration(),
                    record.scenario().name(),
                );
                (record.iteration(), name, build)
            })
        })
        .collect();
    let longs: Vec<Vec<Long>> = timed
        .par_iter()
        .map(|(round, own, build)| {
            let traced = &read[own].1;
            let others: Vec<&Traced> = read
                .iter()
                .filter(|(name, (of, _))| of == round && *name != own)
                .map(|(_, (_, traced))| traced)
                .collect();
            let mut longs = of((build, traced), &others, over_ns);
            for long in &mut longs {
                long.stall = cores.as_ref().map_or(StallRead::NotGiven, |cores| {
                    let stretch = (long.started_ns + long.from_ns, long.started_ns + long.to_ns);
                    crate::cores::machine_stall(cores, stretch)
                        .map_or(StallRead::NotRead, StallRead::Read)
                });
            }
            longs
        })
        .collect();
    let rounds: std::collections::BTreeSet<u32> = read.values().map(|(round, _)| *round).collect();
    let checkpoints = rounds
        .into_iter()
        .flat_map(|round| {
            let traced: Vec<&Traced> = read
                .values()
                .filter(|(of, _)| *of == round)
                .map(|(_, traced)| traced)
                .collect();
            let builds: Vec<(String, u64, u64)> = timed
                .iter()
                .filter(|(of, _, _)| *of == round)
                .map(|(_, own, build)| {
                    let traced = &read[own].1;
                    let end = traced.spans.iter().map(Span::end_ns).max().unwrap_or(0);
                    (build.clone(), traced.started_ns, traced.started_ns + end)
                })
                .collect();
            checkpoints(round, &traced, &builds)
        })
        .collect();
    Ok(Beside {
        longs: longs.into_iter().flatten().collect(),
        checkpoints,
    })
}

/// a monotonic-clock reading as milliseconds from `started_ns`, signed, since a hold can start
/// before the build that waits on it.
fn from(started_ns: u64, at_ns: u64) -> f64 {
    (at_ns as f64 - started_ns as f64) / 1e6
}

/// each long step with what ran beside it, its remainder, its lock waits and its stall, then
/// every checkpoint with the timed builds it ran beside.
pub fn render(beside: &Beside) -> String {
    let ms = |ns: u64| ns as f64 / 1e6;
    let mut out = format!(
        "each timed build's steps on its critical path over the threshold, its times in ms from \
         its trace's start; beside each, every other process's span over it by process and step, \
         then the time none covers; each of its lock waits of {:.1} ms or more, on the holds that \
         cover it; and the machine's stall on storage I/O over it:\n",
        ms(LOCK_WAIT_NS)
    );
    for long in &beside.longs {
        out.push_str(&format!(
            "{}, {}{}: {:.3} ms, from {:.3} to {:.3} ms\n",
            long.build,
            long.step.as_str(),
            long.unit
                .as_ref()
                .map(|unit| format!(" of {unit}"))
                .unwrap_or_default(),
            ms(long.to_ns - long.from_ns),
            ms(long.from_ns),
            ms(long.to_ns),
        ));
        out.push_str(&match long.stall {
            StallRead::Read(stall) => format!(
                "  the machine's I/O stall over it: some {:.3} ms, full {:.3} ms\n",
                stall.some_us as f64 / 1e3,
                stall.full_us as f64 / 1e3
            ),
            StallRead::NotRead => "  the machine's I/O stall over it: not read, no sample with \
                                   the machine's pressure on both sides of it\n"
                .to_owned(),
            StallRead::NotGiven => {
                "  the machine's I/O stall over it: not read, no cores record given\n".to_owned()
            }
        });
        for (label, step, ns) in &long.beside {
            out.push_str(&format!(
                "  {:>10.3} ms  {label} {}\n",
                ms(*ns),
                step.as_str()
            ));
        }
        out.push_str(&format!(
            "  {:>10.3} ms  covered by no other process's span\n",
            ms(long.uncovered_ns)
        ));
        for wait in &long.lock_waits {
            out.push_str(&format!(
                "  lock wait on {}, from {}, {:.3} ms, from {:.3} to {:.3} ms:\n",
                wait.path,
                wait.site,
                ms(wait.to_ns - wait.from_ns),
                from(long.started_ns, wait.from_ns),
                from(long.started_ns, wait.to_ns),
            ));
            match &wait.holders {
                Holders::Held(holders) => {
                    for holder in holders {
                        out.push_str(&format!(
                            "    {:>10.3} ms  held by {}, under {}, taken at {}, from {:.3} to {}\n",
                            ms(holder.over_ns),
                            holder.label,
                            holder
                                .step
                                .map_or("no step of its task", |step| step.as_str()),
                            holder.site,
                            from(long.started_ns, holder.taken_ns),
                            holder.released_ns.map_or_else(
                                || "its trace's end, still held".to_owned(),
                                |released| format!("{:.3} ms", from(long.started_ns, released))
                            ),
                        ));
                    }
                }
                Holders::NoneInTheRound => out.push_str("    no holder in the round's traces\n"),
                Holders::NotRecorded => out.push_str(
                    "    its holder not recorded in these traces: a trace of the round is of a \
                     version that writes no holds\n",
                ),
            }
        }
    }
    out.push_str(
        "\nevery checkpoint of the rounds' traces, with the timed builds it ran beside:\n",
    );
    for checkpoint in &beside.checkpoints {
        let pages = checkpoint.checkpoint.pages();
        let builds = if checkpoint.beside.is_empty() {
            "beside no timed build".to_owned()
        } else {
            checkpoint
                .beside
                .iter()
                .map(|(build, ns)| format!("beside {build} for {:.3} ms", ms(*ns)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "round {}, {}: checkpoint {:.3} ms, {pages}; {builds}\n",
            checkpoint.round,
            checkpoint.checkpoint.build,
            ms(checkpoint.checkpoint.to_ns - checkpoint.checkpoint.from_ns),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use shikumi_contract::Text;
    use shikumi_trace::{LockLine, WakeSite};

    use super::*;

    const MS: u64 = 1_000_000;

    fn span(step: Step, (from, to): (u64, u64), released: serde_json::Value) -> Span {
        Span::new(
            step,
            None,
            from * MS,
            to * MS,
            serde_json::from_value(released).unwrap(),
        )
        .unwrap()
    }

    fn traced(label: &str, started_ms: u64, spans: Vec<Span>) -> Traced {
        Traced {
            label: label.to_owned(),
            started_ns: started_ms * MS,
            spans,
            lock_waits: Vec::new(),
            locks: Vec::new(),
            records_holds: true,
        }
    }

    fn at(line: u32) -> WakeSite {
        WakeSite {
            file: "crates/engine/src/ingest.rs".into(),
            line: std::num::NonZeroU32::new(line).unwrap(),
        }
    }

    // a long step comes back with each other process's step over it, by process and step, the
    // time none covers as its remainder, and a checkpoint with the timed build it ran beside.
    #[test]
    fn a_long_step_comes_back_with_what_ran_beside_it() {
        let build = traced(
            "edit-beside-owner-copy-c",
            1000,
            vec![
                span(
                    Step::Planning,
                    (0, 10),
                    serde_json::json!([{"kind": "start"}]),
                ),
                span(
                    Step::State,
                    (10, 60),
                    serde_json::json!([{"kind": "after", "span": 0}]),
                ),
            ],
        );
        let owner = traced(
            "edit-beside-owner-copy-c's owner",
            1000,
            vec![
                span(
                    Step::Checkpoint,
                    (20, 40),
                    serde_json::json!([{"kind": "start"}]),
                )
                .with_detail(shikumi_trace::SpanDetail {
                    wal_pages: Some(3934),
                    copied_pages: Some(3934),
                    ..shikumi_trace::SpanDetail::default()
                }),
            ],
        );
        let lead_owner = traced(
            "edit-beside-owner-copy-c-lead-1's owner",
            1030,
            vec![span(
                Step::Landing,
                (0, 20),
                serde_json::json!([{"kind": "start"}]),
            )],
        );
        let longs = of(
            ("round 0 edit-beside-owner-copy c", &build),
            &[&owner, &lead_owner],
            20 * MS,
        );
        assert_eq!(
            longs,
            [Long {
                build: "round 0 edit-beside-owner-copy c".to_owned(),
                started_ns: 1000 * MS,
                step: Step::State,
                unit: None,
                from_ns: 10 * MS,
                to_ns: 60 * MS,
                beside: vec![
                    (
                        "edit-beside-owner-copy-c's owner".to_owned(),
                        Step::Checkpoint,
                        20 * MS
                    ),
                    (
                        "edit-beside-owner-copy-c-lead-1's owner".to_owned(),
                        Step::Landing,
                        20 * MS
                    ),
                ],
                uncovered_ns: 20 * MS,
                lock_waits: Vec::new(),
                stall: StallRead::NotGiven,
            }]
        );
        let found = checkpoints(
            0,
            &[&build, &owner, &lead_owner],
            &[(
                "round 0 edit-beside-owner-copy c".to_owned(),
                1000 * MS,
                1060 * MS,
            )],
        );
        let rendered = render(&Beside {
            longs,
            checkpoints: found,
        });
        assert!(
            rendered.contains("20.000 ms  edit-beside-owner-copy-c's owner checkpoint")
                && rendered.contains("20.000 ms  covered by no other process's span")
                && rendered.contains(
                    "round 0, edit-beside-owner-copy-c's owner: checkpoint 20.000 ms, the WAL at \
                     3934 pages, 3934 copied; beside round 0 edit-beside-owner-copy c for 20.000 ms"
                ),
            "{rendered}"
        );
    }

    // a lock wait comes back on the hold of its path that covers it, by process, step and site. a
    // wait no hold covers has no holder in a round where every trace writes holds, and an
    // unrecorded holder where one doesn't. the hold the wait's own take began is no holder of it.
    #[test]
    fn a_lock_wait_comes_back_on_the_hold_that_covers_it() {
        let wait = |path: &str, (from, to): (u64, u64)| {
            WaitLine::new(
                WaitKind::Lock,
                Some(at(190)),
                Some(Text::new(path).unwrap()),
                (from * MS, from * MS, to * MS),
            )
            .unwrap()
        };
        let mut build = traced(
            "no-op-after-cold-c",
            1000,
            vec![
                span(
                    Step::Planning,
                    (0, 10),
                    serde_json::json!([{"kind": "start"}]),
                ),
                span(
                    Step::State,
                    (10, 60),
                    serde_json::json!([{"kind": "after", "span": 0}]),
                ),
            ],
        );
        build.lock_waits = vec![
            wait("/roots/lock", (15, 35)),
            wait("/ingest/lock", (40, 50)),
        ];
        build.locks = vec![
            LockLine::new(
                Text::new("/roots/lock").unwrap(),
                (Some(at(190)), Some(1), Some(Step::State)),
                35 * MS,
                Some(36 * MS),
            )
            .unwrap(),
        ];
        let mut lead_owner = traced(
            "no-op-after-cold-c-lead's owner",
            1005,
            vec![span(
                Step::Rooting,
                (0, 30),
                serde_json::json!([{"kind": "start"}]),
            )],
        );
        lead_owner.locks = vec![
            LockLine::new(
                Text::new("/roots/lock").unwrap(),
                (Some(at(371)), Some(1), Some(Step::Rooting)),
                0,
                Some(30 * MS),
            )
            .unwrap(),
        ];
        let longs = of(
            ("round 0 no-op-after-cold c", &build),
            &[&lead_owner],
            20 * MS,
        );
        let [long] = longs.as_slice() else {
            panic!("one long step: {longs:?}");
        };
        assert_eq!(
            long.lock_waits,
            [
                LockWait {
                    path: "/roots/lock".to_owned(),
                    site: "crates/engine/src/ingest.rs:190".to_owned(),
                    from_ns: 1015 * MS,
                    to_ns: 1035 * MS,
                    holders: Holders::Held(vec![Holder {
                        label: "no-op-after-cold-c-lead's owner".to_owned(),
                        step: Some(Step::Rooting),
                        site: "crates/engine/src/ingest.rs:371".to_owned(),
                        taken_ns: 1005 * MS,
                        released_ns: Some(1035 * MS),
                        over_ns: 20 * MS,
                    }]),
                },
                LockWait {
                    path: "/ingest/lock".to_owned(),
                    site: "crates/engine/src/ingest.rs:190".to_owned(),
                    from_ns: 1040 * MS,
                    to_ns: 1050 * MS,
                    holders: Holders::NoneInTheRound,
                },
            ]
        );
        let rendered = render(&Beside {
            longs: longs.clone(),
            checkpoints: Vec::new(),
        });
        assert!(
            rendered.contains(
                "20.000 ms  held by no-op-after-cold-c-lead's owner, under rooting, taken at \
                 crates/engine/src/ingest.rs:371, from 5.000 to 35.000 ms"
            ) && rendered.contains("no holder in the round's traces"),
            "{rendered}"
        );
        lead_owner.records_holds = false;
        lead_owner.locks.clear();
        let longs = of(
            ("round 0 no-op-after-cold c", &build),
            &[&lead_owner],
            20 * MS,
        );
        assert!(
            longs[0]
                .lock_waits
                .iter()
                .all(|wait| wait.holders == Holders::NotRecorded),
            "{longs:?}"
        );
    }

    // an owner keeping three units' sessions at once has three spans of one step over the same
    // stretch: beside a 10 ms step they cover its 10 ms, not 30.
    #[test]
    fn a_process_s_overlapping_spans_of_one_step_cover_the_step_once() {
        let build = traced(
            "edit-after-cold-c",
            0,
            vec![span(
                Step::Connect,
                (0, 10),
                serde_json::json!([{"kind": "start"}]),
            )],
        );
        let keeping = |unit: &str| {
            Span::new(
                Step::KeepHash,
                Some(Text::new(unit).unwrap()),
                0,
                20 * MS,
                vec![shikumi_trace::Release::Start],
            )
            .unwrap()
        };
        let owner = traced(
            "edit-after-cold-c-lead's owner",
            0,
            vec![keeping("a"), keeping("b"), keeping("c")],
        );
        let longs = of(("round 0 edit-after-cold c", &build), &[&owner], 5 * MS);
        assert_eq!(
            longs[0].beside,
            [(
                "edit-after-cold-c-lead's owner".to_owned(),
                Step::KeepHash,
                10 * MS
            )]
        );
    }

    // the names a bar keeps a round's traces under, as check runs' traces directories list them,
    // come back as one process each: the timed build, its owner, each lead and each lead's owner.
    #[test]
    fn a_kept_trace_s_name_says_its_round_and_its_process() {
        let names = [
            "round-0-edit-beside-owner-copy-16xc+pw.jsonl",
            "round-0-edit-beside-owner-copy-16xc+pw.jsonl.ingest",
            "round-0-edit-beside-owner-copy-16xc+pw-lead.jsonl",
            "round-0-edit-beside-owner-copy-16xc+pw-lead.jsonl.ingest",
            "round-0-edit-beside-owner-copy-16xc+pw-lead-1.jsonl",
            "round-12-edit-beside-owner-copy-16xc+pw-lead-1.jsonl.ingest",
        ];
        let labels: Vec<(u32, String)> = names.iter().filter_map(|name| label(name)).collect();
        assert_eq!(
            labels,
            [
                (0, "edit-beside-owner-copy-16xc+pw".to_owned()),
                (0, "edit-beside-owner-copy-16xc+pw's owner".to_owned()),
                (0, "edit-beside-owner-copy-16xc+pw-lead".to_owned()),
                (0, "edit-beside-owner-copy-16xc+pw-lead's owner".to_owned()),
                (0, "edit-beside-owner-copy-16xc+pw-lead-1".to_owned()),
                (
                    12,
                    "edit-beside-owner-copy-16xc+pw-lead-1's owner".to_owned()
                ),
            ]
        );
        for other in [
            "round-0-cold-cargo.stderr",
            "round-0-added.txt",
            "round-0-cold-c.edits.txt",
        ] {
            assert_eq!(label(other), None, "{other}");
        }
    }
}
