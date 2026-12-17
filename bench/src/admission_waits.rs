//! `bar admission`: each timed Shikumi build's waits for admission on its critical path.
//!
//! each wait comes with what it waited behind, as [`crate::late::behind`] reads it from the build's
//! trace, and the machine's stall over it from the job's cores record. each is judged against the
//! queue's rules. the reading also adds up each row's waits and names each build's units set up
//! more than once.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;

use crate::cores::Sample;
use crate::late::{AdmissionWait, Behind, Holder, LineAt, Parts, Place, ShorterGrant};
use crate::record::{Record, Scenario, Stall};
use crate::{MS, ms};

/// the machine's stall over a wait: from the last of the cores record's samples at or before
/// the wait's start to the first at or after its end, so the stretch it covers holds the wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stalled {
    /// the samples' times, on the build's clock: nanoseconds after its trace started, the first
    /// before the trace's start below zero.
    pub from_ns: i64,
    pub to_ns: i64,
    /// each stall the samples both read. none where either has none.
    pub io: Option<Stall>,
    pub cpu: Option<Stall>,
    pub memory: Option<Stall>,
}

/// one wait for admission on a timed build's critical path, and what it waited behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waited {
    pub row: Scenario,
    pub candidate: String,
    pub round: u32,
    /// the build slots its build had: the most its units held at once.
    pub slots: u32,
    pub wait: AdmissionWait,
    pub behind: Behind,
    /// none where the cores record has no sample on one side of the wait.
    pub stalled: Option<Stalled>,
}

/// a timed Shikumi build's units set up under more than one admission, each with how many.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetUpAgain {
    pub row: Scenario,
    pub candidate: String,
    pub round: u32,
    pub units: Vec<(String, usize)>,
}

/// what `bar admission` reads of a job.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Job {
    pub waits: Vec<Waited>,
    /// every timed Shikumi build, with the units it set up more than once.
    pub builds: Vec<SetUpAgain>,
}

/// every timed Shikumi build's critical-path waits for admission among `records`, of 1 ms or more,
/// and its units set up more than once, from the traces the job kept in `traces`, beside
/// `samples`, its cores record's, in `records`' order, each build read on the pool.
pub fn read_job(records: &[Record], traces: &Path, samples: &[Sample]) -> Result<Job, String> {
    let read: Vec<Option<(Vec<Waited>, SetUpAgain)>> = records
        .par_iter()
        .map(|record| {
            let Some(kept) = crate::traces::kept(record, traces)? else {
                return Ok(None);
            };
            let started = kept.started_ns;
            let found = crate::late::admission(&kept.lines);
            let waits: Vec<AdmissionWait> = found
                .waits
                .into_iter()
                .filter(|wait| wait.to_ns - wait.from_ns >= MS)
                .collect();
            let behind = crate::late::behind(&kept.lines, &waits);
            let again = SetUpAgain {
                row: record.scenario(),
                candidate: kept.candidate.clone(),
                round: record.iteration(),
                units: crate::late::set_up_again(&kept.lines),
            };
            let waited = waits
                .into_iter()
                .zip(behind)
                .map(|(wait, behind)| Waited {
                    row: record.scenario(),
                    candidate: kept.candidate.clone(),
                    round: record.iteration(),
                    slots: found.slots,
                    stalled: stalled(samples, started, &wait),
                    wait,
                    behind,
                })
                .collect();
            Ok(Some((waited, again)))
        })
        .collect::<Result<_, String>>()?;
    let mut job = Job::default();
    for (waited, again) in read.into_iter().flatten() {
        job.waits.extend(waited);
        job.builds.push(again);
    }
    Ok(job)
}

/// each build's units set up more than once, a line a build.
pub fn render_set_up_again(builds: &[SetUpAgain]) -> String {
    let mut out = String::new();
    for build in builds {
        let units: Vec<String> = build
            .units
            .iter()
            .map(|(unit, setups)| format!("{unit} under {setups} admissions"))
            .collect();
        out.push_str(&format!(
            "setups, round {} {} {}: {}\n",
            build.round,
            build.row.name(),
            build.candidate,
            if units.is_empty() {
                "every unit set up under one admission at most".to_owned()
            } else {
                format!(
                    "{} set up more than once, each a defect: {}",
                    units.len(),
                    units.join(", ")
                )
            }
        ));
    }
    out
}

/// one row's critical-path waits for admission added up, over one round or, with no round, all of
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Total {
    pub row: Scenario,
    pub round: Option<u32>,
    pub waits: usize,
    pub waited_ns: u64,
    pub parts: Parts,
    /// the holders set up and shorter than a waiter over at least one of the waits, each hold
    /// once however many waits it was behind, and their setups summed.
    pub shorter_holders: usize,
    pub shorter_setup_ns: u64,
    /// how much of the waits every build slot was held by a unit at least as tall as the waiter.
    pub saturated_ns: u64,
    /// the waits judged against the queue's rules, as [`Judged`] counts them: each hold once
    /// however many waits it was behind, and each grant once for each wait it fell in, since it's
    /// judged against that wait's waiter.
    pub judged: Judged,
}

/// the holders of `behind` that were set up over its wait and shorter than its waiter, with their
/// setups.
fn shorter_set_up(behind: &Behind) -> impl Iterator<Item = (&Holder, u64)> {
    behind
        .holders
        .iter()
        .filter(|holder| holder.set_up_ns > 0)
        .filter(|holder| holder.height.zip(behind.height).is_some_and(|(h, w)| h < w))
        .filter_map(|holder| Some((holder, holder.setup_ns?)))
}

/// a wait, or a row's waits, judged against what the queue promises:
///
/// - no admission goes to a unit shorter than a waiter above the line while a lead place is free.
/// - no lead place goes to a unit at or below its line.
/// - no unit sets up twice.
///
/// each count has what the trace can't judge beside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Judged {
    /// admissions granted to a unit shorter than the waiter while a lead place was free.
    pub shorter_lead_free: usize,
    /// of those, the ones with the waiter strictly above the line: each a defect.
    pub shorter_waiter_above: usize,
    /// of those, the ones whose line the trace can't give.
    pub shorter_unjudged: usize,
    /// lead-place holds granted at or below their line: each a defect.
    pub lead_at_or_below: usize,
    /// lead-place holds whose line or height the trace can't give.
    pub lead_unjudged: usize,
    /// holds by a unit set up under more than one admission: each a defect.
    pub set_up_again: usize,
}

impl std::ops::AddAssign for Judged {
    fn add_assign(&mut self, other: Self) {
        self.shorter_lead_free += other.shorter_lead_free;
        self.shorter_waiter_above += other.shorter_waiter_above;
        self.shorter_unjudged += other.shorter_unjudged;
        self.lead_at_or_below += other.lead_at_or_below;
        self.lead_unjudged += other.lead_unjudged;
        self.set_up_again += other.set_up_again;
    }
}

/// what a shorter unit's grant with a lead place free says of the waiter, `behind`'s.
fn waiter_above(behind: &Behind, grant: &ShorterGrant) -> Option<bool> {
    behind.height.and_then(|tall| grant.waiter_above(tall))
}

/// what a holder's place says against its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgainstLine {
    /// an open place, which no line bounds.
    Open,
    /// a lead place, its holder at or below the line.
    AtOrBelow,
    /// a lead place, its holder above the line.
    Above,
    /// a lead place the trace can't place against the line.
    Unjudged,
}

fn lead_against_line(holder: &Holder) -> AgainstLine {
    match holder.place {
        Place::Open => AgainstLine::Open,
        Place::Lead(line) => match line.at_or_below(holder.height) {
            Some(true) => AgainstLine::AtOrBelow,
            Some(false) => AgainstLine::Above,
            None => AgainstLine::Unjudged,
        },
    }
}

/// `grant`, a shorter unit's with a lead place free, counted into `judged`.
fn judge_grant(judged: &mut Judged, behind: &Behind, grant: &ShorterGrant) {
    judged.shorter_lead_free += 1;
    match waiter_above(behind, grant) {
        Some(true) => judged.shorter_waiter_above += 1,
        Some(false) => {}
        None => judged.shorter_unjudged += 1,
    }
}

/// `holder`'s place and setups counted into `judged`.
fn judge_holder(judged: &mut Judged, holder: &Holder) {
    match lead_against_line(holder) {
        AgainstLine::AtOrBelow => judged.lead_at_or_below += 1,
        AgainstLine::Unjudged => judged.lead_unjudged += 1,
        AgainstLine::Above | AgainstLine::Open => {}
    }
    if holder.setups > 1 {
        judged.set_up_again += 1;
    }
}

fn judged(behind: &Behind) -> Judged {
    let mut judged = Judged::default();
    for grant in &behind.shorter_with_lead_free {
        judge_grant(&mut judged, behind, grant);
    }
    for holder in &behind.holders {
        judge_holder(&mut judged, holder);
    }
    judged
}

fn line_text(line: LineAt) -> String {
    match line {
        LineAt::Height(height) => format!("the line {height}"),
        LineAt::NoOpenHolder => "no open place held in the build".to_owned(),
        LineAt::Unrecorded => "an open place's holder with no height".to_owned(),
    }
}

/// each row's total over all its rounds, then each round's, rows in [`Scenario`]'s order. a hold
/// is its build's unit and grant, so a holder behind several waits counts once.
pub fn totals<'a>(waits: &'a [Waited]) -> Vec<Total> {
    // each hold counted so far, as its candidate, round, unit and grant: once among the shorter
    // holders' setups, and once judged.
    type Seen<'a> = HashSet<(&'a str, u32, &'a str, u64)>;
    #[derive(Default)]
    struct Counted<'a> {
        shorter: Seen<'a>,
        judged: Seen<'a>,
    }
    let mut totals: BTreeMap<(Scenario, Option<u32>), (Total, Counted<'_>)> = BTreeMap::new();
    for waited in waits {
        let behind = &waited.behind;
        let key = |holder: &'a Holder| {
            (
                waited.candidate.as_str(),
                waited.round,
                holder.unit.as_str(),
                holder.from_ns,
            )
        };
        for round in [None, Some(waited.round)] {
            let (total, seen) = totals.entry((waited.row, round)).or_insert_with(|| {
                let total = Total {
                    row: waited.row,
                    round,
                    waits: 0,
                    waited_ns: 0,
                    parts: Parts::default(),
                    shorter_holders: 0,
                    shorter_setup_ns: 0,
                    saturated_ns: 0,
                    judged: Judged::default(),
                };
                (total, Counted::default())
            });
            total.waits += 1;
            total.waited_ns += waited.wait.to_ns - waited.wait.from_ns;
            total.parts += behind.parts;
            total.saturated_ns += behind.saturated_ns;
            for (holder, setup_ns) in shorter_set_up(behind) {
                if seen.shorter.insert(key(holder)) {
                    total.shorter_holders += 1;
                    total.shorter_setup_ns += setup_ns;
                }
            }
            // a grant is judged against its waiter, so it counts once for each wait it fell in.
            for grant in &behind.shorter_with_lead_free {
                judge_grant(&mut total.judged, behind, grant);
            }
            for holder in &behind.holders {
                if seen.judged.insert(key(holder)) {
                    judge_holder(&mut total.judged, holder);
                }
            }
        }
    }
    totals.into_values().map(|(total, _)| total).collect()
}

/// a wait's parts as a line's words, in [`Parts`]' order, the remainder last.
fn parts_text(parts: &Parts) -> String {
    format!(
        "set up and shorter {:.3} ms, set up and as tall or taller {:.3} ms, set up with a height \
         unrecorded {:.3} ms, waiting for a place or setting up {:.3} ms, in a slot {:.3} ms, a \
         lead place free with the line unread {:.3} ms, a place free until another unit was \
         granted one {:.3} ms, remainder (a place it could take free) {:.3} ms",
        ms(parts.shorter_set_up_ns),
        ms(parts.taller_set_up_ns),
        ms(parts.unknown_set_up_ns),
        ms(parts.setting_up_ns),
        ms(parts.in_slot_ns),
        ms(parts.line_unread_ns),
        ms(parts.handed_on_ns),
        ms(parts.remainder_ns)
    )
}

pub fn render_totals(totals: &[Total]) -> String {
    let mut out = String::new();
    for total in totals {
        let parts = &total.parts;
        out.push_str(&format!(
            "total {}, {}: {} waits for admission on the critical path, {:.3} ms in all; split: \
             {}; {} shorter holders set up over them, each hold once, their setups {:.3} ms in \
             all; every slot held by a unit at least as tall for {:.3} ms of them; {}\n",
            total.row.name(),
            total
                .round
                .map_or("all rounds".to_owned(), |round| format!("round {round}")),
            total.waits,
            ms(total.waited_ns),
            parts_text(parts),
            total.shorter_holders,
            ms(total.shorter_setup_ns),
            ms(total.saturated_ns),
            judged_text(&total.judged)
        ));
    }
    out
}

/// `judged` as a line's clause.
fn judged_text(judged: &Judged) -> String {
    format!(
        "against the queue's rules: {} admissions granted to a shorter unit with a lead place \
         free, {} of them with the waiter above the line and {} not judged; {} lead places held \
         at or below the line they were granted against, {} not judged; {} holds by a unit set up \
         more than once",
        judged.shorter_lead_free,
        judged.shorter_waiter_above,
        judged.shorter_unjudged,
        judged.lead_at_or_below,
        judged.lead_unjudged,
        judged.set_up_again
    )
}

/// the machine's stall over `wait` of the build whose trace started at `started` on the monotonic
/// clock, from `samples`, which are in the order they were taken.
fn stalled(samples: &[Sample], started: u64, wait: &AdmissionWait) -> Option<Stalled> {
    stalled_over(samples, started, wait.from_ns, wait.to_ns)
}

/// the machine's stall from `from_ns` to `to_ns` of a build whose trace started at `started` on
/// the monotonic clock, from `samples`, which are in the order they were taken.
pub(crate) fn stalled_over(
    samples: &[Sample],
    started: u64,
    from_ns: u64,
    to_ns: u64,
) -> Option<Stalled> {
    let (from, to) = (started + from_ns, started + to_ns);
    let (before, after) = crate::cores::around(samples, |sample| sample.at_ns, (from, to))?;
    let (before, after) = (&samples[before], &samples[after]);
    let since = |later: Option<Stall>, earlier: Option<Stall>| Some(later?.since(earlier?));
    let on_clock = |at: u64| i64::try_from(at).unwrap_or(i64::MAX) - started as i64;
    Some(Stalled {
        from_ns: on_clock(before.at_ns),
        to_ns: on_clock(after.at_ns),
        io: since(after.io_pressure, before.io_pressure),
        cpu: since(after.cpu_pressure, before.cpu_pressure),
        memory: since(
            after.memory.as_ref().and_then(|memory| memory.pressure),
            before.memory.as_ref().and_then(|memory| memory.pressure),
        ),
    })
}

/// each wait, what it waited behind, and the stall beside it.
pub fn render(waits: &[Waited]) -> String {
    let height = |height: Option<u32>| height.map_or("unrecorded".to_owned(), |h| h.to_string());
    // a unit's height against the waiter's, where both were recorded.
    let against = |unit: Option<u32>, waiter: Option<u32>| match (unit, waiter) {
        (Some(unit), Some(waiter)) if unit < waiter => ", shorter than the waiter",
        (Some(unit), Some(waiter)) if unit > waiter => ", taller than the waiter",
        (Some(_), Some(_)) => ", as tall as the waiter",
        _ => "",
    };
    let stall = |stall: Option<Stall>| Stall::shown(stall, crate::record::StallUnit::Milliseconds);
    let mut out = String::new();
    for waited in waits {
        let (wait, behind) = (&waited.wait, &waited.behind);
        out.push_str(&format!(
            "round {} {} {}, {} (height {}): waited {:.3} ms for admission, from {:.3} to {:.3} ms{}, \
             {} slots\n",
            waited.round,
            waited.row.name(),
            waited.candidate,
            wait.unit.as_deref().unwrap_or("the build's own step"),
            height(behind.height),
            ms(wait.to_ns - wait.from_ns),
            ms(wait.from_ns),
            ms(wait.to_ns),
            behind
                .asked_ns
                .map_or(String::new(), |at| format!(", asked at {:.3} ms", ms(at))),
            waited.slots
        ));
        match &waited.stalled {
            Some(stalled) => out.push_str(&format!(
                "  the machine's stall over the samples from {:.1} to {:.1} ms, some/full in ms: \
                 I/O {}, CPU {}, memory {}\n",
                stalled.from_ns as f64 / 1e6,
                stalled.to_ns as f64 / 1e6,
                stall(stalled.io),
                stall(stalled.cpu),
                stall(stalled.memory)
            )),
            None => out.push_str("  no cores sample on one side of the wait\n"),
        }
        let length = wait.to_ns - wait.from_ns;
        let slot_ns = u64::from(waited.slots) * length;
        out.push_str(&format!(
            "  build slots over it: {:.3} slot-ms busy, {:.3} slot-ms free\n",
            ms(slot_ns.saturating_sub(wait.free_slot_ns)),
            ms(wait.free_slot_ns)
        ));
        let parts = &behind.parts;
        out.push_str(&format!(
            "  the wait split by what it waited behind, of {} open places and as many lead \
             places, each instant shared among the holders of the places it could take: {}\n",
            behind.bound,
            parts_text(parts),
        ));
        let shorter: Vec<u64> = shorter_set_up(behind).map(|(_, setup)| setup).collect();
        out.push_str(&format!(
            "  {} shorter holders set up over it, their setups {:.3} ms in all\n",
            shorter.len(),
            ms(shorter.iter().sum())
        ));
        out.push_str(&format!(
            "  {} held an admission over it, each with its time over the wait waiting for its \
             place, setting up, set up and waiting for a slot, and in a slot, then its whole \
             setup:\n",
            behind.holders.len()
        ));
        for holder in &behind.holders {
            let placed = holder
                .placed_ns
                .map_or("and gave it back without a place".to_owned(), |at| {
                    format!("its place at {:.3} ms", ms(at))
                });
            let place = match holder.place {
                Place::Open => "an open place".to_owned(),
                Place::Lead(line) => format!("a lead place against {}", line_text(line)),
            };
            out.push_str(&format!(
                "    {} (height {}{}, {place}): from {:.3} to {:.3} ms, {placed}; {:.3}, {:.3}, \
                 {:.3}, {:.3} ms; setup {}\n",
                holder.unit,
                height(holder.height),
                against(holder.height, behind.height),
                ms(holder.from_ns),
                ms(holder.to_ns),
                ms(holder.unplaced_ns),
                ms(holder.setting_up_ns),
                ms(holder.set_up_ns),
                ms(holder.in_slot_ns),
                holder
                    .setup_ns
                    .map_or("unasked".to_owned(), |ns| format!("{:.3} ms", ms(ns)))
            ));
        }
        out.push_str(&format!("  {}\n", judged_text(&judged(behind))));
        for grant in &behind.shorter_with_lead_free {
            let above = match waiter_above(behind, grant) {
                Some(true) => "the waiter above it, a defect",
                Some(false) => "the waiter at or below it",
                None => "not judged",
            };
            out.push_str(&format!(
                "    granted to {} (height {}) at {:.3} ms with a lead place free, against {}: {above}\n",
                grant.unit,
                grant.height,
                ms(grant.granted_ns),
                line_text(grant.line)
            ));
        }
        for holder in &behind.holders {
            if lead_against_line(holder) == AgainstLine::AtOrBelow {
                out.push_str(&format!(
                    "    {}'s lead place, granted at {:.3} ms at or below its line: a defect\n",
                    holder.unit,
                    ms(holder.from_ns)
                ));
            }
            if holder.setups > 1 {
                out.push_str(&format!(
                    "    {} set up under {} admissions: a defect\n",
                    holder.unit, holder.setups
                ));
            }
        }
        let shorter: Vec<String> = behind
            .shorter_slots
            .iter()
            .map(|(unit, at)| format!("{unit} at {:.3} ms", ms(*at)))
            .collect();
        out.push_str(&format!(
            "  {} build slots granted to units shorter than the waiter while it waited{}{}; its \
             slot {} after its admission; every slot held by a unit at least as tall for {:.3} \
             ms of it\n",
            shorter.len(),
            if shorter.is_empty() { "" } else { ": " },
            shorter.join(", "),
            behind
                .to_slot_ns
                .map_or("never granted".to_owned(), |ns| format!("{:.3} ms", ms(ns))),
            ms(behind.saturated_ns)
        ));
        out.push_str(&format!(
            "  {} granted to another unit while it waited:\n",
            behind.granted.len()
        ));
        for granted in &behind.granted {
            let asked = match (granted.asked_ns, behind.asked_ns) {
                (Some(at), Some(waiter)) if at > waiter => {
                    format!("asked at {:.3} ms, after the waiter", ms(at))
                }
                (Some(at), Some(_)) => format!("asked at {:.3} ms, before the waiter", ms(at)),
                (Some(at), None) => format!("asked at {:.3} ms", ms(at)),
                (None, _) => "its ask unrecorded".to_owned(),
            };
            out.push_str(&format!(
                "    {} (height {}{}): {asked}, granted at {:.3} ms\n",
                granted.unit,
                height(granted.height),
                against(granted.height, behind.height),
                ms(granted.granted_ns)
            ));
        }
        out.push_str(&format!(
            "  {} given back while it waited, each from the slot that let its holder take one to \
             the admission granted next:\n",
            behind.turnovers.len()
        ));
        for turn in &behind.turnovers {
            let freed = turn
                .slot_freed
                .as_ref()
                .map_or("no slot given back before it".to_owned(), |(unit, at)| {
                    format!("{unit}'s slot given back at {:.3} ms", ms(*at))
                });
            let next = turn
                .next
                .as_ref()
                .map_or("none granted after it".to_owned(), |(unit, at)| {
                    format!("granted to {unit} at {:.3} ms", ms(*at))
                });
            let took = match (&turn.slot_freed, &turn.next) {
                (Some((_, freed)), Some((_, next))) => {
                    format!(", {:.3} ms in all", ms(next.saturating_sub(*freed)))
                }
                _ => String::new(),
            };
            out.push_str(&format!(
                "    {freed}; {}'s admission given back at {:.3} ms; {next}{took}\n",
                turn.gave_back,
                ms(turn.gave_back_ns)
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    // a wait from 60 to 180 ms of a build whose trace started at 50 ms is read from the last
    // sample at or before it, at 100 ms, to the first at or after it, at 300 ms, on the build's
    // clock 50 to 250 ms. a stall one sample lacks is unread, and a wait past the last sample has
    // none.
    #[test]
    fn a_wait_s_stall_is_read_over_the_samples_around_it() {
        let stall = |us| {
            Some(Stall {
                some_us: us,
                full_us: us / 2,
            })
        };
        let sample = |at, io| Sample {
            at_ns: crate::ms_ns(at),
            io_pressure: io,
            cpu_pressure: stall(at),
            ..Sample::default()
        };
        let samples = [
            sample(0, stall(0)),
            sample(100, stall(1_000)),
            sample(200, stall(5_000)),
            sample(300, stall(9_000)),
        ];
        let wait = |from, to| AdmissionWait {
            unit: None,
            from_ns: crate::ms_ns(from),
            to_ns: crate::ms_ns(to),
            free_ns: 0,
            longest_free_ns: 0,
            free_slot_ns: 0,
            fewest_held: 0,
        };
        assert_eq!(
            stalled(&samples, crate::ms_ns(50), &wait(60, 180)),
            Some(Stalled {
                from_ns: crate::ms_ns(50) as i64,
                to_ns: crate::ms_ns(250) as i64,
                io: stall(8_000),
                cpu: stall(200),
                memory: None,
            })
        );
        let mut unread = samples.clone();
        unread[3].io_pressure = None;
        assert_eq!(
            stalled(&unread, crate::ms_ns(50), &wait(60, 180))
                .unwrap()
                .io,
            None
        );
        assert_eq!(stalled(&samples, crate::ms_ns(50), &wait(60, 300)), None);
    }

    // one holder 2 tall, set up with a 3 ms setup, sits behind two waiters 5 tall in round 0, so
    // its setup counts once in the row's total however many waits list it. a taller holder set up
    // over both counts none, and round 1's holder of the same name is another hold.
    #[test]
    fn a_shorter_holder_behind_two_waits_counts_its_setup_once() {
        let holder = |unit: &str, height, from| Holder {
            unit: unit.to_owned(),
            height: Some(height),
            from_ns: crate::ms_ns(from),
            to_ns: crate::ms_ns(from + 100),
            placed_ns: Some(crate::ms_ns(from)),
            unplaced_ns: 0,
            setting_up_ns: 0,
            set_up_ns: crate::ms_ns(10),
            in_slot_ns: 0,
            setup_ns: Some(crate::ms_ns(3)),
            place: Place::Open,
            setups: 1,
        };
        let waited = |round, unit: &str, from, holders: Vec<Holder>| Waited {
            row: Scenario::ColdNearReserve,
            candidate: "shikumi".to_owned(),
            round,
            slots: 2,
            wait: AdmissionWait {
                unit: Some(unit.to_owned()),
                from_ns: crate::ms_ns(from),
                to_ns: crate::ms_ns(from + 20),
                free_ns: 0,
                longest_free_ns: 0,
                free_slot_ns: 0,
                fewest_held: 0,
            },
            behind: Behind {
                height: Some(5),
                bound: 2,
                parts: Parts {
                    shorter_set_up_ns: crate::ms_ns(10),
                    taller_set_up_ns: crate::ms_ns(10),
                    ..Parts::default()
                },
                holders,
                ..Behind::default()
            },
            stalled: None,
        };
        let waits = [
            waited(
                0,
                "a",
                10,
                vec![holder("short", 2, 0), holder("tall", 9, 0)],
            ),
            waited(
                0,
                "b",
                40,
                vec![holder("short", 2, 0), holder("tall", 9, 0)],
            ),
            waited(1, "a", 10, vec![holder("short", 2, 0)]),
        ];
        let totals = totals(&waits);
        let all = &totals[0];
        assert_eq!((all.row, all.round), (Scenario::ColdNearReserve, None));
        assert_eq!((all.waits, all.waited_ns), (3, crate::ms_ns(60)));
        assert_eq!(all.parts.shorter_set_up_ns, crate::ms_ns(30));
        assert_eq!(all.parts.taller_set_up_ns, crate::ms_ns(30));
        assert_eq!(
            (all.shorter_holders, all.shorter_setup_ns),
            (2, crate::ms_ns(6))
        );
        let round = &totals[1];
        assert_eq!(round.round, Some(0));
        assert_eq!((round.waits, round.waited_ns), (2, crate::ms_ns(40)));
        assert_eq!(
            (round.shorter_holders, round.shorter_setup_ns),
            (1, crate::ms_ns(3))
        );
        assert_eq!(totals[2].round, Some(1));
        assert_eq!(totals.len(), 3);
    }

    // two waits of one round, 10 tall, sit behind the same holds. a lead place granted at its
    // line, one whose line the trace can't give, and a unit set up twice are each counted once in
    // the round's total and named a defect under each wait. a grant to a shorter unit with a lead
    // place free and the waiter above its line is counted for each wait it fell in. one with the
    // waiter at its line is no defect.
    #[test]
    fn each_wait_names_what_breaks_the_queue_s_rules_and_the_total_counts_it() {
        let holder = |unit: &str, height, place, setups| Holder {
            unit: unit.to_owned(),
            height: Some(height),
            from_ns: 0,
            to_ns: crate::ms_ns(100),
            placed_ns: Some(0),
            unplaced_ns: 0,
            setting_up_ns: 0,
            set_up_ns: crate::ms_ns(10),
            in_slot_ns: 0,
            setup_ns: Some(crate::ms_ns(1)),
            place,
            setups,
        };
        let grant = |unit: &str, at, line| ShorterGrant {
            unit: unit.to_owned(),
            height: 4,
            granted_ns: crate::ms_ns(at),
            line,
        };
        let waited = |unit: &str, from| Waited {
            row: Scenario::Cold,
            candidate: "shikumi".to_owned(),
            round: 0,
            slots: 2,
            wait: AdmissionWait {
                unit: Some(unit.to_owned()),
                from_ns: crate::ms_ns(from),
                to_ns: crate::ms_ns(from + 20),
                free_ns: 0,
                longest_free_ns: 0,
                free_slot_ns: 0,
                fewest_held: 0,
            },
            behind: Behind {
                height: Some(10),
                bound: 2,
                holders: vec![
                    holder("at-line", 3, Place::Lead(LineAt::Height(3)), 1),
                    holder("unlined", 30, Place::Lead(LineAt::NoOpenHolder), 1),
                    holder("twice", 30, Place::Open, 2),
                    holder("fine", 30, Place::Lead(LineAt::Height(3)), 1),
                ],
                shorter_with_lead_free: vec![
                    grant("short", from + 5, LineAt::Height(3)),
                    grant("level", from + 6, LineAt::Height(10)),
                ],
                ..Behind::default()
            },
            stalled: None,
        };
        let waits = [waited("a", 10), waited("b", 40)];
        let report = render(&waits);
        for named in [
            "at-line's lead place, granted at 0.000 ms at or below its line: a defect",
            "twice set up under 2 admissions: a defect",
            "granted to short (height 4) at 15.000 ms with a lead place free, against the line 3: \
             the waiter above it, a defect",
            "granted to level (height 4) at 16.000 ms with a lead place free, against the line 10: \
             the waiter at or below it",
        ] {
            assert!(report.contains(named), "{named} missing from:\n{report}");
        }
        assert!(!report.contains("fine's lead place"), "{report}");
        let total = &totals(&waits)[0];
        assert_eq!(
            total.judged,
            Judged {
                shorter_lead_free: 4,
                shorter_waiter_above: 2,
                shorter_unjudged: 0,
                lead_at_or_below: 1,
                lead_unjudged: 1,
                set_up_again: 1,
            }
        );
    }

    // a build that set up a unit twice is named with it. one that set up none twice says so.
    #[test]
    fn a_build_s_units_set_up_more_than_once_are_named() {
        let build = |units: Vec<(String, usize)>| SetUpAgain {
            row: Scenario::Cold,
            candidate: "shikumi".to_owned(),
            round: 0,
            units,
        };
        let report = render_set_up_again(&[build(Vec::new()), build(vec![("d".to_owned(), 2)])]);
        assert_eq!(
            report,
            "setups, round 0 cold shikumi: every unit set up under one admission at most\n\
             setups, round 0 cold shikumi: 1 set up more than once, each a defect: d under 2 \
             admissions\n"
        );
    }
}
