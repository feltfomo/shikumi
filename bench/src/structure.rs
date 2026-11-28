//! the structural reading of a job's Shikumi builds, from their kept traces, their leads' and
//! their owners': each of [`Check`]'s checks, and beside them where each timed build started
//! against its leads' owners and each build's owners' landing of its sessions' snapshots, timed
//! from the owners' own spans. each check reads only what a trace carries, and one a build's
//! traces give nothing to judge by is said as not observed for it, never passed.

use std::collections::BTreeSet;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::Line;

use crate::record::Record;

shikumi_contract::closed_set! {
    /// one structural check of a build. that a short-memory row's outputs landed on disk is what
    /// its build line's `short` says, of its run directories and the copies it handed the cache
    /// alike, which `seeded-under-reserve` reads: a handed copy's store path doesn't say where
    /// its bytes were.
    Check {
        NoOutputBytes = "no-output-bytes": "the build sent the store no NAR bytes of a unit output",
        NoCachedAdded = "no-cached-added": "no store path the build or its owner added is an output any build of the job handed Shikumi's cache",
        NoCachedHeld = "no-cached-held": "no store path the build's own hold named is an output any build of the job handed Shikumi's cache",
        NoCachedRooted = "no-cached-rooted": "no store path a generation write of the build or its owner rooted is an output any build of the job handed Shikumi's cache",
        LinkedWhereRunnable = "linked-where-runnable": "no executable was placed by copy where the memory root's filesystem runs programs",
        SeededUnderReserve = "seeded-under-reserve": "a short-memory row's build worked on disk as it started under the reserve, every unit it ran a tool for seeded from its session, and its sessions were in memory after it",
    }
}

/// what one check came to for one build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Held,
    /// what broke it, by name.
    Broken(String),
    /// the trace gives nothing to judge it by, and why.
    NotObserved(&'static str),
}

/// one kept build of a job, with each check's verdict at its place in [`Check::ALL`].
#[derive(Debug, Clone)]
pub struct Build {
    pub row: String,
    pub candidate: String,
    pub round: u32,
    pub verdicts: [Verdict; Check::ALL.len()],
    /// what the build's owners landed of its sessions' snapshots, where its traces say.
    pub snapshots: Option<Snapshots>,
    /// whether it started while the owner of a build that led to it was at work.
    pub beside: Beside,
}

/// whether a timed build started while the owner of one of the untimed builds that led to it
/// was at work, which is what a row that times a build beside an owner's copy is there to time:
/// each trace's start and its spans' ends are on the machine's monotonic clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beside {
    /// no build led to it, or none kept a trace.
    NoLeads,
    /// it started inside the window of the owner of the lead at this index, from that trace's
    /// start to its last span's end.
    Inside(usize),
    /// every lead's owner had ended its spans as it started, or kept no trace to say.
    NotObserved,
}

/// a trace's window on the monotonic clock, from its start to its last span's end; none for a
/// trace without a header first.
fn window(lines: &[Line]) -> Option<(u64, u64)> {
    let Some(Line::Header(header)) = lines.first() else {
        return None;
    };
    let start = header.started_at_monotonic_ns;
    let last = lines
        .iter()
        .filter_map(|line| match line {
            Line::Span(span) => Some(span.end_ns()),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    Some((start, start + last))
}

/// an owner's landing of a build's sessions' snapshots in the cache's disk tier, from its trace:
/// each kept session is a span of its unit's, and each publish, which copies the session's
/// snapshot, a second span of the same unit's after every keep.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Snapshots {
    /// what the owner's line says it copied of snapshots and of outputs, in bytes.
    pub bytes: u64,
    pub output_bytes: u64,
    pub published: u32,
    /// each owner trace's window, from its first publish's start to its last one's end, summed
    /// over the build's owner traces, and the publishes summed, which run side by side, in
    /// nanoseconds.
    pub windows_ns: u64,
    pub summed_ns: u64,
}

impl Snapshots {
    /// what an owner's trace `lines` say it landed; none for a trace with no owner's line.
    fn of(lines: &[Line]) -> Option<Self> {
        let copied = lines.iter().find_map(|line| match line {
            Line::Build(build) => build.copied,
            _ => None,
        })?;
        // a unit's first span is its keep and its second, if it has one, its publish.
        let mut seen = std::collections::BTreeSet::new();
        let (mut first, mut last, mut summed, mut published) = (u64::MAX, 0, 0, 0);
        for line in lines {
            let Line::Span(span) = line else { continue };
            if span.step() != shikumi_trace::Step::IncrementalState {
                continue;
            }
            let Some(unit) = span.unit() else { continue };
            if seen.insert(unit.as_str().to_owned()) {
                continue;
            }
            published += 1;
            first = first.min(span.start_ns());
            last = last.max(span.end_ns());
            summed += span.end_ns() - span.start_ns();
        }
        Some(Self {
            bytes: copied.snapshot_bytes,
            output_bytes: copied.output_bytes,
            published,
            windows_ns: last.saturating_sub(first.min(last)),
            summed_ns: summed,
        })
    }

    fn add(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.output_bytes += other.output_bytes;
        self.published += other.published;
        self.windows_ns += other.windows_ns;
        self.summed_ns += other.summed_ns;
    }
}

impl Build {
    pub fn verdict(&self, check: Check) -> &Verdict {
        &self.verdicts[check.index()]
    }
}

/// what a build's trace, and its owner's where one was kept, say that the checks read.
#[derive(Debug, Default)]
struct Read {
    output_bytes_sent: Option<u64>,
    added: Vec<String>,
    held: Vec<String>,
    rooted: Vec<String>,
    handed: Vec<String>,
    installed: Option<shikumi_trace::Installed>,
    memory: Option<shikumi_trace::Memory>,
    /// whether each unit the build ran a tool for started from a session. a fused pair's
    /// metadata half runs no tool of its own and seeds through its partner, so it isn't one.
    seeded: Vec<bool>,
    snapshots: Option<Snapshots>,
    /// what the untimed builds that led to the build, kept as its leads, handed the cache.
    leads_handed: Vec<String>,
    /// when the build's trace started, on the monotonic clock.
    started_ns: Option<u64>,
    /// how many leads kept a trace, and each kept owner trace's window with its lead's index.
    leads: usize,
    lead_owners: Vec<(usize, (u64, u64))>,
}

impl Read {
    /// where the build's start fell against its leads' owners' windows.
    fn beside(&self) -> Beside {
        if self.leads == 0 {
            return Beside::NoLeads;
        }
        let Some(started) = self.started_ns else {
            return Beside::NotObserved;
        };
        self.lead_owners
            .iter()
            .find(|(_, (start, end))| (*start..=*end).contains(&started))
            .map_or(Beside::NotObserved, |(lead, _)| Beside::Inside(*lead))
    }
}

impl Read {
    /// adds what `lines`' build line says: a build's whole, or an owner's adds and roots, since an
    /// owner sends no output bytes of the build's, holds nothing of its walk's and places no
    /// executable.
    fn of(&mut self, lines: &[Line], owner: bool) {
        for line in lines {
            if let Line::Build(build) = line {
                self.added.extend(build.added.iter().cloned());
                self.rooted.extend(build.rooted.iter().cloned());
                if owner {
                    continue;
                }
                self.output_bytes_sent = Some(build.output_bytes_sent);
                self.held.clone_from(&build.held);
                self.handed = build
                    .handed
                    .as_ref()
                    .map(|handed| handed.paths().to_vec())
                    .unwrap_or_default();
                self.installed = build.installed;
                self.memory = build.memory;
            }
            if let (Line::Unit(unit), false) = (line, owner)
                && let shikumi_trace::Outcome::Ran { run, .. } = unit.outcome
                && unit.tool.is_some()
            {
                self.seeded.push(matches!(
                    run,
                    shikumi_trace::Run::OwnedSandbox { seeded: true, .. }
                ));
            }
        }
    }
}

/// held where none of `paths` is in `cached`, else broken naming how many are and the first.
fn cached_among(paths: &[String], cached: &BTreeSet<String>, what: &str) -> Verdict {
    let among: Vec<&String> = paths.iter().filter(|path| cached.contains(*path)).collect();
    match among.first() {
        None => Verdict::Held,
        Some(first) => Verdict::Broken(format!(
            "{} cached outputs {what}, {first} first",
            among.len()
        )),
    }
}

/// each check of one build's traces, `cached` being every output the job's builds handed the
/// cache, and `short`, for a short-memory row's build, whether its record says its sessions were
/// in memory after it.
fn verdicts(
    read: &Read,
    cached: &BTreeSet<String>,
    short: Option<bool>,
) -> [Verdict; Check::ALL.len()] {
    std::array::from_fn(|at| match Check::ALL[at] {
        Check::NoOutputBytes => match read.output_bytes_sent {
            None => Verdict::NotObserved("the trace has no build line"),
            Some(0) => Verdict::Held,
            Some(bytes) => Verdict::Broken(format!("{bytes} output bytes sent")),
        },
        Check::NoCachedAdded => cached_among(&read.added, cached, "added"),
        Check::NoCachedHeld => match read.output_bytes_sent {
            None => Verdict::NotObserved("the trace has no build line"),
            Some(_) => cached_among(&read.held, cached, "held"),
        },
        Check::NoCachedRooted => cached_among(&read.rooted, cached, "rooted"),
        Check::LinkedWhereRunnable => match read.installed {
            None => Verdict::NotObserved("the build placed no executables"),
            Some(installed) => match installed.memory_runs_programs {
                None => Verdict::NotObserved("the build read no memory root's mount"),
                Some(false) => Verdict::Held,
                Some(true) if installed.copied == 0 => Verdict::Held,
                Some(true) => Verdict::Broken(format!(
                    "{} executables copied where programs run",
                    installed.copied
                )),
            },
        },
        Check::SeededUnderReserve => match (short, read.memory, read.seeded.as_slice()) {
            (None, _, _) => Verdict::NotObserved("not a short-memory row"),
            (Some(_), None, _) => {
                Verdict::NotObserved("the trace says nothing of where the build worked")
            }
            (Some(_), Some(shikumi_trace::Memory::Short), []) => {
                Verdict::Broken("the build ran no unit to seed".to_owned())
            }
            (Some(in_memory), Some(shikumi_trace::Memory::Short), seeded) => {
                match seeded.iter().filter(|seeded| !**seeded).count() {
                    0 if in_memory => Verdict::Held,
                    0 => Verdict::Broken("its sessions were out of memory after it".to_owned()),
                    unseeded => Verdict::Broken(format!(
                        "{unseeded} of {} units ran unseeded",
                        seeded.len()
                    )),
                }
            }
            (Some(_), Some(memory), _) => Verdict::Broken(format!("the build worked as {memory}")),
        },
    })
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, checked with its
/// owners' traces and its leads' beside it where the job kept them, in `records`' order. the
/// traces are read on the pool, and an output any build of the job handed the cache, a lead
/// included, counts as cached for every build's check.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    let kept: Vec<Option<(&Record, String, Read)>> = records
        .par_iter()
        .map(|record| {
            let Some(kept) = crate::traces::kept(record, traces)? else {
                return Ok(None);
            };
            let read = read_build(&kept.path, &kept.lines)?;
            Ok(Some((record, kept.candidate, read)))
        })
        .collect::<Result<_, String>>()?;
    let kept: Vec<(&Record, String, Read)> = kept.into_iter().flatten().collect();
    let cached = cached_of(kept.iter().map(|(_, _, read)| read));
    Ok(kept
        .into_iter()
        .map(|(record, candidate, read)| {
            let short = record
                .memory_of_its_own()
                .map(|memory| memory.sessions_in_memory_after);
            Build {
                row: record.scenario().name(),
                candidate,
                round: record.iteration(),
                verdicts: verdicts(&read, &cached, short),
                beside: read.beside(),
                snapshots: read.snapshots,
            }
        })
        .collect())
}

/// what a build's kept trace at `path`, whose lines are `lines`, says with its owners' traces
/// beside it, and what its leads' kept traces say they handed the cache.
fn read_build(path: &Path, lines: &[Line]) -> Result<Read, String> {
    let read_at = |at: &Path| -> Result<Vec<Line>, String> {
        let text =
            std::fs::read_to_string(at).map_err(|e| format!("reading {}: {e}", at.display()))?;
        let (_, lines) =
            crate::traces::read(&text).map_err(|e| format!("{}: {e}", at.display()))?;
        Ok(lines)
    };
    let mut read = Read::default();
    read.of(lines, false);
    read.started_ns = window(lines).map(|(start, _)| start);
    for which in [
        shikumi_rust::OwnerTrace::Started,
        shikumi_rust::OwnerTrace::Waited,
    ] {
        let owner = which.of(path);
        if !owner.exists() {
            continue;
        }
        let lines = read_at(&owner)?;
        read.of(&lines, true);
        if let Some(landed) = Snapshots::of(&lines) {
            read.snapshots.get_or_insert_default().add(landed);
        }
    }
    let kept_at = path
        .to_str()
        .and_then(|path| path.strip_suffix(".jsonl"))
        .ok_or_else(|| format!("{} isn't a kept trace's name", path.display()))?;
    for index in 0.. {
        let lead = crate::bar::lead_kept_as(kept_at, index);
        if !lead.exists() {
            break;
        }
        read.leads = index + 1;
        for line in read_at(&lead)? {
            if let Line::Build(build) = line
                && let Some(handed) = build.handed
            {
                read.leads_handed.extend(handed.paths().iter().cloned());
            }
        }
        for which in [
            shikumi_rust::OwnerTrace::Started,
            shikumi_rust::OwnerTrace::Waited,
        ] {
            let owner = which.of(&lead);
            if owner.exists()
                && let Some(window) = window(&read_at(&owner)?)
            {
                read.lead_owners.push((index, window));
            }
        }
    }
    Ok(read)
}

/// every output the builds `reads` handed the cache.
fn cached_of<'a>(reads: impl Iterator<Item = &'a Read>) -> BTreeSet<String> {
    reads
        .flat_map(|read| read.handed.iter().chain(&read.leads_handed).cloned())
        .collect()
}

/// each check's count of builds held, broken and not observed, then each broken build by row,
/// candidate and round with what broke it. what no trace carries is said once, at the top.
pub fn render(builds: &[Build]) -> String {
    let mut out = format!(
        "{} builds read. not in any trace: no output-wait step, which the trace contract this \
         bench reads doesn't have.\n",
        builds.len()
    );
    for &check in Check::ALL {
        let verdicts = || {
            builds
                .iter()
                .map(move |build| (build, build.verdict(check)))
        };
        let held = verdicts()
            .filter(|(_, verdict)| **verdict == Verdict::Held)
            .count();
        let broken: Vec<_> = verdicts()
            .filter_map(|(build, verdict)| match verdict {
                Verdict::Broken(why) => Some((build, why)),
                _ => None,
            })
            .collect();
        let unobserved = verdicts()
            .filter(|(_, verdict)| matches!(verdict, Verdict::NotObserved(_)))
            .count();
        out.push_str(&format!(
            "{check}: {held} held, {} broken, {unobserved} not observed ({})\n",
            broken.len(),
            check.meaning()
        ));
        for (build, why) in broken {
            out.push_str(&format!(
                "  {} {} round {}: {why}\n",
                build.row, build.candidate, build.round
            ));
        }
    }
    out.push_str("each build a lead led to, against its leads' owners at work as it started:\n");
    for build in builds {
        let said = match build.beside {
            Beside::NoLeads => continue,
            Beside::Inside(lead) => format!("inside lead {lead}'s owner's window"),
            Beside::NotObserved => {
                "not observed: every lead's owner was done, or kept no trace".to_owned()
            }
        };
        out.push_str(&format!(
            "  {} {} round {}: {said}\n",
            build.row, build.candidate, build.round
        ));
    }
    out.push_str(
        "the owners' landing of each build's snapshots, and of its outputs, from their traces:\n",
    );
    for build in builds {
        match &build.snapshots {
            Some(landed) => out.push_str(&format!(
                "  {} {} round {}: {} snapshot bytes in {} publishes over {:.3} s of windows, {:.3} \
                 s summed; {} output bytes\n",
                build.row,
                build.candidate,
                build.round,
                landed.bytes,
                landed.published,
                landed.windows_ns as f64 / 1e9,
                landed.summed_ns as f64 / 1e9,
                landed.output_bytes
            )),
            None => out.push_str(&format!(
                "  {} {} round {}: no owner's line in its traces\n",
                build.row, build.candidate, build.round
            )),
        }
    }
    out
}

/// whether every check held or went unobserved for every build.
pub fn held(builds: &[Build]) -> bool {
    builds.iter().all(|build| {
        build
            .verdicts
            .iter()
            .all(|verdict| !matches!(verdict, Verdict::Broken(_)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Paths<'a> = (&'a [&'a str], &'a [&'a str], &'a [&'a str]);

    fn read(
        sent: u64,
        (added, held, rooted): Paths<'_>,
        installed: Option<shikumi_trace::Installed>,
    ) -> Read {
        let owned = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect();
        Read {
            output_bytes_sent: Some(sent),
            added: owned(added),
            held: owned(held),
            rooted: owned(rooted),
            handed: Vec::new(),
            installed,
            memory: None,
            seeded: Vec::new(),
            snapshots: None,
            ..Read::default()
        }
    }

    fn installed(copied: u32, runs: Option<bool>) -> shikumi_trace::Installed {
        shikumi_trace::Installed {
            linked: 2,
            kept: 1,
            copied,
            memory_runs_programs: runs,
        }
    }

    // each check is broken by the one thing it guards and names it: output bytes sent, a cached
    // output among the adds, among what the build's own hold named, among what a generation
    // rooted, and a copy where the memory root runs programs.
    #[test]
    fn each_check_is_broken_by_what_it_guards_and_names_it() {
        let cached = BTreeSet::from(["/nix/store/a-cached".to_owned()]);
        let planted = verdicts(
            &read(
                7,
                (
                    &["/nix/store/b-root", "/nix/store/a-cached"],
                    &["/nix/store/c-input", "/nix/store/a-cached"],
                    &["/nix/store/a-cached"],
                ),
                Some(installed(3, Some(true))),
            ),
            &cached,
            None,
        );
        let at = |check: Check| &planted[check.index()];
        assert_eq!(
            at(Check::NoOutputBytes),
            &Verdict::Broken("7 output bytes sent".to_owned())
        );
        for (check, what) in [
            (Check::NoCachedAdded, "added"),
            (Check::NoCachedHeld, "held"),
            (Check::NoCachedRooted, "rooted"),
        ] {
            assert_eq!(
                at(check),
                &Verdict::Broken(format!(
                    "1 cached outputs {what}, /nix/store/a-cached first"
                ))
            );
        }
        assert_eq!(
            at(Check::LinkedWhereRunnable),
            &Verdict::Broken("3 executables copied where programs run".to_owned())
        );
        let clean = read(
            0,
            (
                &["/nix/store/b-root"],
                &["/nix/store/c-input"],
                &["/nix/store/d-store-homed"],
            ),
            Some(installed(0, Some(true))),
        );
        let clean = verdicts(&clean, &cached, None);
        for check in Check::ALL {
            let short = matches!(check, Check::SeededUnderReserve);
            assert_eq!(
                matches!(clean[check.index()], Verdict::Held),
                !short,
                "{check}: {:?}",
                clean[check.index()]
            );
        }
    }

    // a copy where the memory root runs no programs is what it's for, and a build that placed
    // nothing, or couldn't read the mount, gives the check nothing to judge: not observed, never
    // held. a trace with no build line gives the byte and hold checks nothing either.
    #[test]
    fn a_copy_where_programs_dont_run_holds_and_nothing_to_judge_is_unobserved() {
        let cached = BTreeSet::new();
        let none: Paths<'_> = (&[], &[], &[]);
        let noexec = read(0, none, Some(installed(3, Some(false))));
        assert_eq!(
            verdicts(&noexec, &cached, None)[Check::LinkedWhereRunnable.index()],
            Verdict::Held
        );
        for unjudged in [read(0, none, None), read(0, none, Some(installed(3, None)))] {
            assert!(matches!(
                verdicts(&unjudged, &cached, None)[Check::LinkedWhereRunnable.index()],
                Verdict::NotObserved(_)
            ));
        }
        let lineless = verdicts(&Read::default(), &cached, None);
        for check in [Check::NoOutputBytes, Check::NoCachedHeld] {
            assert!(matches!(lineless[check.index()], Verdict::NotObserved(_)));
        }
    }

    // a short-memory row's build holds only when it worked short of the reserve, every unit it
    // ran seeded, and its record says its sessions were in memory after it; an unseeded unit,
    // work in memory or sessions out of memory breaks it by name, and any other row's build
    // isn't judged.
    #[test]
    fn a_short_memory_build_holds_only_seeded_on_disk_with_its_sessions_in_memory() {
        let cached = BTreeSet::new();
        let short = |memory, seeded: &[bool]| Read {
            output_bytes_sent: Some(0),
            memory: Some(memory),
            seeded: seeded.to_vec(),
            ..Read::default()
        };
        let at = |read: &Read, in_memory: bool| {
            verdicts(read, &cached, Some(in_memory))[Check::SeededUnderReserve.index()].clone()
        };
        let held = short(shikumi_trace::Memory::Short, &[true, true]);
        assert_eq!(at(&held, true), Verdict::Held);
        assert_eq!(
            at(&held, false),
            Verdict::Broken("its sessions were out of memory after it".to_owned())
        );
        let unseeded = short(shikumi_trace::Memory::Short, &[true, false]);
        assert_eq!(
            at(&unseeded, true),
            Verdict::Broken("1 of 2 units ran unseeded".to_owned())
        );
        let in_memory = short(shikumi_trace::Memory::Used, &[true]);
        assert_eq!(
            at(&in_memory, true),
            Verdict::Broken("the build worked as used".to_owned())
        );
        assert!(matches!(
            verdicts(&held, &cached, None)[Check::SeededUnderReserve.index()],
            Verdict::NotObserved(_)
        ));
    }

    // a fused pair's metadata half runs no tool and never seeds on its own, so a build whose
    // every unit with a tool seeded holds, whatever its metadata halves say; one with a tool
    // that ran unseeded breaks it.
    #[test]
    fn only_a_unit_that_ran_a_tool_is_held_to_its_seed() {
        let unit = |name: &str, seeded: bool, tool: bool| {
            let tool = match tool {
                true => r#"{"start_ns":1,"end_ns":2}"#,
                false => "null",
            };
            let text = format!(
                r#"{{"kind":"unit","unit":"{name}","outcome":{{"kind":"ran","run":{{"executor":"owned-sandbox","fused":true,"seeded":{seeded}}},"provenance":"asserted"}},"tool":{tool},"parts":[],"holds":[],"ran_out":null}}"#
            );
            serde_json::from_str::<Line>(&text).unwrap()
        };
        let build = |memory: shikumi_trace::Memory| {
            Line::Build(shikumi_trace::BuildLine {
                source_bytes_sent: 0,
                output_bytes_sent: 0,
                reused: None,
                added: Vec::new(),
                held: Vec::new(),
                rooted: Vec::new(),
                handed: None,
                copied: None,
                installed: None,
                memory: Some(memory),
            })
        };
        let cached = BTreeSet::new();
        let checked = |lines: &[Line]| {
            let mut read = Read::default();
            read.of(lines, false);
            verdicts(&read, &cached, Some(true))[Check::SeededUnderReserve.index()].clone()
        };
        let short = build(shikumi_trace::Memory::Short);
        assert_eq!(
            checked(&[
                unit("a-codegen", true, true),
                unit("a-metadata", false, false),
                short.clone()
            ]),
            Verdict::Held
        );
        assert_eq!(
            checked(&[unit("a-codegen", false, true), short]),
            Verdict::Broken("1 of 1 units ran unseeded".to_owned())
        );
    }

    // an owner's publishes are each unit's second span, after its keep: their window runs from
    // the first publish's start to the last one's end, and the bytes are the owner's line's.
    #[test]
    fn an_owner_s_snapshot_landing_is_each_unit_s_second_span() {
        let span = |unit: &str, start: u64, end: u64| {
            let text = format!(
                r#"{{"kind":"span","step":"incremental-state","unit":"{unit}","start_ns":{start},"end_ns":{end},"released":[{{"kind":"start"}}],"runtime_thread":null}}"#
            );
            serde_json::from_str::<Line>(&text).unwrap()
        };
        let owner = Line::Build(shikumi_trace::BuildLine {
            source_bytes_sent: 0,
            output_bytes_sent: 0,
            reused: None,
            added: Vec::new(),
            held: Vec::new(),
            rooted: Vec::new(),
            handed: None,
            copied: Some(shikumi_trace::Copied {
                output_bytes: 40,
                snapshot_bytes: 90,
            }),
            installed: None,
            memory: None,
        });
        let lines = [
            span("a", 0, 10),
            span("b", 10, 20),
            span("a", 30, 70),
            span("b", 35, 50),
            owner,
        ];
        assert_eq!(
            Snapshots::of(&lines),
            Some(Snapshots {
                bytes: 90,
                output_bytes: 40,
                published: 2,
                windows_ns: 40,
                summed_ns: 55,
            })
        );
        assert_eq!(Snapshots::of(&lines[..4]), None);
    }

    // an owner's trace adds its adds and roots to its build's, and nothing else: an owner that
    // rooted a cached output breaks the build's rooting check, and its line's bytes aren't the
    // build's.
    #[test]
    fn an_owner_s_roots_count_with_its_build_s() {
        let line = |rooted: &[&str], sent: u64| {
            Line::Build(shikumi_trace::BuildLine {
                source_bytes_sent: 0,
                output_bytes_sent: sent,
                reused: None,
                added: Vec::new(),
                held: Vec::new(),
                rooted: rooted.iter().map(|path| (*path).to_owned()).collect(),
                handed: None,
                copied: None,
                installed: None,
                memory: None,
            })
        };
        let mut read = Read::default();
        read.of(&[line(&[], 0)], false);
        read.of(&[line(&["/nix/store/a-cached"], 9)], true);
        assert_eq!(read.output_bytes_sent, Some(0));
        let cached = BTreeSet::from(["/nix/store/a-cached".to_owned()]);
        assert!(matches!(
            verdicts(&read, &cached, None)[Check::NoCachedRooted.index()],
            Verdict::Broken(_)
        ));
    }

    // an output only a lead handed the cache is cached for the timed build it led to: a timed
    // build that adds, holds or roots it breaks each check, as one that adds an output its own
    // build handed would.
    #[test]
    fn an_output_a_lead_handed_is_cached_for_the_timed_build() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join(".runtime");
        std::fs::create_dir(&kept).unwrap();
        let path = kept.join("round-0-row-candidate.jsonl");
        let handed = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-handed";
        let build = |handed: Option<&str>, used: &[&str]| {
            let used: Vec<String> = used.iter().map(|path| (*path).to_owned()).collect();
            shikumi_trace::BuildLine {
                source_bytes_sent: 0,
                output_bytes_sent: 0,
                reused: None,
                added: used.clone(),
                held: used.clone(),
                rooted: used,
                handed: handed.and_then(|path| shikumi_trace::Handed::of([path.to_owned()])),
                copied: None,
                installed: None,
                memory: None,
            }
        };
        let trace = |line: shikumi_trace::BuildLine| {
            let trace = shikumi_trace::Trace::start();
            trace.build(line);
            let mut text = Vec::new();
            trace.finish().unwrap().write(&mut text).unwrap();
            String::from_utf8(text).unwrap()
        };
        std::fs::write(
            crate::bar::lead_kept_as(kept.join("round-0-row-candidate").to_str().unwrap(), 0),
            trace(build(Some(handed), &[])),
        )
        .unwrap();
        // the timed build's path is under a directory whose name has a dot, as `.runtime` does.
        let timed = [Line::Build(build(None, &[handed]))];
        let read = read_build(&path, &timed).unwrap();
        let cached = cached_of(std::iter::once(&read));
        let checked = verdicts(&read, &cached, None);
        for check in [
            Check::NoCachedAdded,
            Check::NoCachedHeld,
            Check::NoCachedRooted,
        ] {
            assert!(
                matches!(checked[check.index()], Verdict::Broken(_)),
                "{check} held for a timed build that used its lead's handed output"
            );
        }
    }

    // a timed build that started while its lead's owner still had spans to end is said to be
    // inside that owner's window, one that started after every lead's owner was done isn't
    // observed beside one, and a build no lead led to says nothing.
    #[test]
    fn a_timed_build_s_start_is_placed_against_its_leads_owners() {
        let trace = |start: u64, end: u64| {
            let trace = shikumi_trace::Trace::starting_at(start);
            let unit = shikumi_trace::UnitName::new("a").unwrap();
            trace.unit(&unit, shikumi_trace::Outcome::Reused);
            let mut chain = shikumi_trace::Chain::start();
            trace.step(
                &mut chain,
                shikumi_trace::Step::Build,
                Some(&unit),
                start,
                end,
            );
            trace.build(shikumi_trace::BuildLine {
                source_bytes_sent: 0,
                output_bytes_sent: 0,
                reused: None,
                added: Vec::new(),
                held: Vec::new(),
                rooted: Vec::new(),
                handed: None,
                copied: None,
                installed: None,
                memory: None,
            });
            let mut text = Vec::new();
            trace.finish().unwrap().write(&mut text).unwrap();
            String::from_utf8(text).unwrap()
        };
        let read_text = |text: &str| crate::traces::read(text).unwrap().1;
        let dir = tempfile::tempdir().unwrap();
        let kept_at = dir.path().join("round-0-row-candidate");
        let path = std::path::PathBuf::from(format!("{}.jsonl", kept_at.display()));
        let lead = crate::bar::lead_kept_as(kept_at.to_str().unwrap(), 0);
        std::fs::write(&lead, trace(1_000, 2_000)).unwrap();
        std::fs::write(
            shikumi_rust::OwnerTrace::Started.of(&lead),
            trace(1_500, 5_000),
        )
        .unwrap();
        let inside = read_build(&path, &read_text(&trace(3_000, 4_000))).unwrap();
        assert_eq!(inside.beside(), Beside::Inside(0));
        let after = read_build(&path, &read_text(&trace(6_000, 7_000))).unwrap();
        assert_eq!(after.beside(), Beside::NotObserved);
        let alone = dir.path().join("round-0-other-candidate.jsonl");
        let unled = read_build(&alone, &read_text(&trace(3_000, 4_000))).unwrap();
        assert_eq!(unled.beside(), Beside::NoLeads);
    }
}
