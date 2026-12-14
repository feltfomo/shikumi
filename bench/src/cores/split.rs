//! the time rule a measured job is held to: its wall split into the builds it times, the owner
//! waits after them, the lead builds their scenarios need first, and everything else, which mustn't
//! outgrow those three together.

use std::fmt;

use super::*;

/// what the time rule counts a job step's wall as, where it isn't the job's own cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measured {
    /// a build a record times.
    Timed,
    /// the wait after a timed Shikumi build for its ingest owner to finish what the build handed
    /// it: Shikumi's own work, which a user waits for, so it counts with the timed builds.
    OwnerWait,
    /// an untimed build a back-to-back scenario runs before its timed one. a lead, cold or warm, is
    /// part of what its row measures, so it counts with the timed builds.
    Lead,
}

/// a job's wall, from the command's start to the record's end, split by the time rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeSplit {
    pub job_ns: u64,
    pub timed_ns: u64,
    pub owner_wait_ns: u64,
    pub lead_ns: u64,
    /// the job's wall outside every timed build, owner wait and lead build.
    pub rest_ns: u64,
}

impl TimeSplit {
    /// `record`'s wall split by its job steps, each counted as [`crate::bar::measured`] names
    /// it. steps that overlap count once, and a step whose end never came runs to the record's
    /// end, as the reading's own table has it.
    pub fn of(record: &Record) -> Self {
        let (from, to) = (
            record.header.started_at_ns,
            record.end.at_ns.max(record.header.started_at_ns),
        );
        let mut timed = Vec::new();
        let mut owner_wait = Vec::new();
        let mut lead = Vec::new();
        for step in paired(record) {
            let kept = match crate::bar::measured(&step.name) {
                Some(Measured::Timed) => &mut timed,
                Some(Measured::OwnerWait) => &mut owner_wait,
                Some(Measured::Lead) => &mut lead,
                None => continue,
            };
            let (a, b) = (step.from_ns.clamp(from, to), step.to_ns.clamp(from, to));
            if a < b {
                kept.push((a, b));
            }
        }
        let all = [timed.as_slice(), owner_wait.as_slice(), lead.as_slice()].concat();
        let job_ns = to - from;
        let covered = crate::perf_data::covered_ns;
        Self {
            job_ns,
            timed_ns: covered(&timed),
            owner_wait_ns: covered(&owner_wait),
            lead_ns: covered(&lead),
            rest_ns: job_ns - covered(&all),
        }
    }

    /// the rule: everything else the job does is no more than its timed builds, owner waits and
    /// lead builds.
    pub fn holds(&self) -> bool {
        self.rest_ns <= self.timed_ns + self.owner_wait_ns + self.lead_ns
    }
}

/// a job's everything else, as [`TimeSplit`] counts it, split by the deepest job step over each
/// stretch of it, the earliest started where steps of one depth overlap; what no step covers is
/// `unmarked_ns`. the parts, in the order their steps first started, and `unmarked_ns` add up to
/// the split's `rest_ns`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestSplit {
    pub parts: Vec<(String, u64)>,
    pub unmarked_ns: u64,
}

impl RestSplit {
    pub fn of(record: &Record) -> Self {
        let (from, to) = (
            record.header.started_at_ns,
            record.end.at_ns.max(record.header.started_at_ns),
        );
        let clamped = |step: &JobStep| (step.from_ns.clamp(from, to), step.to_ns.clamp(from, to));
        let steps = paired(record);
        let (measured, others): (Vec<&JobStep>, Vec<&JobStep>) = steps
            .iter()
            .partition(|step| crate::bar::measured(&step.name).is_some());
        let measured: Vec<(u64, u64)> = measured.into_iter().map(clamped).collect();
        // every step's edges cut the job into stretches that each lie wholly inside or outside
        // every step, so each goes to one part.
        let mut edges: Vec<u64> = steps
            .iter()
            .flat_map(|step| {
                let (a, b) = clamped(step);
                [a, b]
            })
            .chain([from, to])
            .collect();
        edges.sort_unstable();
        edges.dedup();
        let mut parts: Vec<(String, u64)> = Vec::new();
        let mut at: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut unmarked_ns = 0;
        for stretch in edges.windows(2) {
            let (a, b) = (stretch[0], stretch[1]);
            let inside = |(x, y): (u64, u64)| x <= a && b <= y;
            if measured.iter().any(|&span| inside(span)) {
                continue;
            }
            let owner = others
                .iter()
                .filter(|step| inside(clamped(step)))
                .max_by_key(|step| (step.depth, std::cmp::Reverse(step.from_ns)));
            match owner {
                Some(step) => {
                    let index = *at.entry(step.name.as_str()).or_insert_with(|| {
                        parts.push((step.name.clone(), 0));
                        parts.len() - 1
                    });
                    parts[index].1 += b - a;
                }
                None => unmarked_ns += b - a,
            }
        }
        Self { parts, unmarked_ns }
    }
}

impl fmt::Display for RestSplit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "everything else, by the deepest job step over each stretch of it:"
        )?;
        for (name, ns) in &self.parts {
            writeln!(f, "  {:9.3} s  {name}", *ns as f64 / 1e9)?;
        }
        writeln!(f, "  {:9.3} s  in no step", self.unmarked_ns as f64 / 1e9)
    }
}

impl fmt::Display for TimeSplit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = |ns: u64| {
            format!(
                "{:.2} s ({:.1}%)",
                ns as f64 / 1e9,
                ns as f64 * 100.0 / self.job_ns.max(1) as f64
            )
        };
        write!(
            f,
            "time rule: the job {:.2} s, timed builds {}, owner waits {}, lead builds {}, \
             everything else {}: {}",
            self.job_ns as f64 / 1e9,
            part(self.timed_ns),
            part(self.owner_wait_ns),
            part(self.lead_ns),
            part(self.rest_ns),
            if self.holds() {
                "everything else is within the timed builds, owner waits and lead builds"
            } else {
                "everything else is more than the timed builds, owner waits and lead builds, which \
                 the rule refuses"
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cores::fixtures::*;

    /// a 2.1 s job with one back-to-back build, its lead build from 100 to 400 ms, its timed
    /// build from 500 ms to `timed_to_ms` and its owner wait for `owner_ms` after, inside the
    /// build's step and a round, and a clean after.
    fn planted(timed_to_ms: u64, owner_ms: u64) -> TimeSplit {
        let mut plan = Plan::new(21);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 1);
        let build = "round 0 build back-to-back-hub-edit cargo";
        for line in [
            mark(0, Edge::Start, "round 0"),
            mark(50, Edge::Start, build),
            mark(100, Edge::Start, &format!("{build}: lead build")),
            mark(400, Edge::End, &format!("{build}: lead build")),
            mark(400, Edge::Start, &format!("{build}: timed edit")),
            mark(500, Edge::End, &format!("{build}: timed edit")),
            mark(500, Edge::Start, &format!("{build}: timed build")),
            mark(timed_to_ms, Edge::End, &format!("{build}: timed build")),
            mark(timed_to_ms, Edge::Start, &format!("{build}: owner wait")),
            mark(
                timed_to_ms + owner_ms,
                Edge::End,
                &format!("{build}: owner wait"),
            ),
            mark(timed_to_ms + owner_ms, Edge::End, build),
            mark(timed_to_ms + owner_ms, Edge::Start, "round 0 clean"),
            mark(2000, Edge::End, "round 0 clean"),
            mark(2000, Edge::End, "round 0"),
        ] {
            plan.line(line);
        }
        TimeSplit::of(&plan.record())
    }

    // a job's everything else comes back by the deepest step over each stretch: in a 2.1 s job,
    // a build from 50 to 1000 ms whose lead, timed build and owner wait take 100 to 400 and 500 to
    // 1000, and a clean from 1000 to 1900 whose store delete, 1100 to 1800, sweeps the store's
    // links from 1200 to 1700, inside a round to 2000. the round's own 150 ms, the build's 150
    // outside its measured parts, the clean's 200, the delete's 200 outside its sweep, the
    // sweep's 500 and the 100 after the round add up to the job's 1300 ms of everything else.
    #[test]
    fn a_job_s_everything_else_is_split_by_its_deepest_step() {
        let mut plan = Plan::new(21);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 1);
        let build = "round 0 build cold cargo";
        let delete = "clean: store delete";
        for line in [
            mark(0, Edge::Start, "round 0"),
            mark(50, Edge::Start, build),
            mark(100, Edge::Start, &format!("{build}: lead build")),
            mark(400, Edge::End, &format!("{build}: lead build")),
            mark(500, Edge::Start, &format!("{build}: timed build")),
            mark(900, Edge::End, &format!("{build}: timed build")),
            mark(900, Edge::Start, &format!("{build}: owner wait")),
            mark(1000, Edge::End, &format!("{build}: owner wait")),
            mark(1000, Edge::End, build),
            mark(1000, Edge::Start, "round 0 clean"),
            mark(1100, Edge::Start, delete),
            mark(1200, Edge::Start, &format!("{delete}: links")),
            mark(1700, Edge::End, &format!("{delete}: links")),
            mark(1800, Edge::End, delete),
            mark(1900, Edge::End, "round 0 clean"),
            mark(2000, Edge::End, "round 0"),
        ] {
            plan.line(line);
        }
        let record = plan.record();
        let rest = RestSplit::of(&record);
        assert_eq!(
            rest,
            RestSplit {
                parts: vec![
                    ("round 0".to_owned(), 150 * MS),
                    (build.to_owned(), 150 * MS),
                    ("round 0 clean".to_owned(), 200 * MS),
                    (delete.to_owned(), 200 * MS),
                    (format!("{delete}: links"), 500 * MS),
                ],
                unmarked_ns: 100 * MS,
            }
        );
        let sum: u64 = rest.parts.iter().map(|(_, ns)| ns).sum::<u64>() + rest.unmarked_ns;
        assert_eq!(sum, TimeSplit::of(&record).rest_ns);
        let shown = rest.to_string();
        assert!(
            shown.contains("      0.500 s  clean: store delete: links\n")
                && shown.ends_with("      0.100 s  in no step\n"),
            "{shown}"
        );
    }

    // a job whose wall outside its timed builds, owner waits and lead builds outgrows all three
    // fails the rule, by the split it prints; one whose rest stays under them passes.
    #[test]
    fn a_job_whose_untimed_part_outgrows_its_timed_builds_fails_the_rule() {
        let slow = planted(900, 100);
        assert_eq!(
            slow,
            TimeSplit {
                job_ns: 2100 * MS,
                timed_ns: 400 * MS,
                owner_wait_ns: 100 * MS,
                lead_ns: 300 * MS,
                rest_ns: 1300 * MS,
            }
        );
        assert!(!slow.holds());
        assert_eq!(
            slow.to_string(),
            "time rule: the job 2.10 s, timed builds 0.40 s (19.0%), owner waits 0.10 s (4.8%), \
             lead builds 0.30 s (14.3%), everything else 1.30 s (61.9%): everything else is more \
             than the timed builds, owner waits and lead builds, which the rule refuses"
        );
        let fast = planted(1600, 100);
        assert_eq!((fast.timed_ns, fast.rest_ns), (1100 * MS, 600 * MS));
        assert!(fast.holds(), "{fast}");
    }

    // the owner wait after a timed build is Shikumi's own work, so it counts with the timed build:
    // a job whose rest is more than its timed builds alone, but within them and its owner wait,
    // passes.
    #[test]
    fn a_job_s_owner_wait_counts_with_its_timed_builds() {
        let split = planted(900, 700);
        assert_eq!(
            (split.timed_ns, split.owner_wait_ns, split.rest_ns),
            (400 * MS, 700 * MS, 700 * MS)
        );
        assert!(split.rest_ns > split.timed_ns);
        assert!(split.holds(), "{split}");
    }

    // a row's lead build, cold or warm, is part of what the row measures: a cold lead that takes
    // longer than the timed build after it leaves a job whose rest outgrows the timed build and
    // its owner wait, and that job passes, while a rest past the lead as well is still refused.
    #[test]
    fn a_cold_lead_counts_with_the_timed_builds_it_leads() {
        let cold_lead = planted(700, 100);
        assert_eq!(
            (
                cold_lead.timed_ns,
                cold_lead.owner_wait_ns,
                cold_lead.lead_ns,
                cold_lead.rest_ns
            ),
            (200 * MS, 100 * MS, 300 * MS, 1500 * MS)
        );
        assert!(!cold_lead.holds(), "{cold_lead}");
        let within = planted(1200, 100);
        assert_eq!(
            (within.timed_ns, within.lead_ns, within.rest_ns),
            (700 * MS, 300 * MS, 1000 * MS)
        );
        assert!(within.rest_ns > within.timed_ns + within.owner_wait_ns);
        assert!(within.holds(), "{within}");
    }

    // a timed build marked twice over the same wall, as overlapping steps, counts its wall once.
    #[test]
    fn overlapping_timed_builds_count_their_wall_once() {
        let mut plan = Plan::new(21);
        plan.process(process(COMMAND, 1, ME, 0), 0, None, 0, |_| 1);
        for line in [
            mark(0, Edge::Start, "round 0 build cold a: timed build"),
            mark(200, Edge::Start, "round 0 build cold b: timed build"),
            mark(1000, Edge::End, "round 0 build cold a: timed build"),
            mark(1200, Edge::End, "round 0 build cold b: timed build"),
        ] {
            plan.line(line);
        }
        let split = TimeSplit::of(&plan.record());
        assert_eq!((split.timed_ns, split.rest_ns), (1200 * MS, 900 * MS));
    }
}
