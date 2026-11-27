//! the structural reading of a job's Shikumi builds, from their kept traces and their owners':
//! whether each build kept its outputs off the store, as Shikumi's cache promises. each check
//! reads only what a trace carries, and one a build's traces give nothing to judge by is said as
//! not observed for it, never passed.

use std::collections::BTreeSet;
use std::path::Path;

use shikumi_parallel::rayon::prelude::*;
use shikumi_trace::Line;

use crate::record::Record;

shikumi_contract::closed_set! {
    /// one structural check of a build.
    Check {
        NoOutputBytes = "no-output-bytes": "the build sent the store no NAR bytes of a unit output",
        NoCachedAdded = "no-cached-added": "no store path the build or its owner added is an output any build of the job handed Shikumi's cache",
        NoCachedHeld = "no-cached-held": "no store path the build's own hold named is an output any build of the job handed Shikumi's cache",
        NoCachedRooted = "no-cached-rooted": "no store path a generation write of the build or its owner rooted is an output any build of the job handed Shikumi's cache",
        LinkedWhereRunnable = "linked-where-runnable": "no executable was placed by copy where the memory root's filesystem runs programs",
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
/// cache.
fn verdicts(read: &Read, cached: &BTreeSet<String>) -> [Verdict; Check::ALL.len()] {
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
    })
}

/// every Shikumi record of `records` whose trace the job kept in `traces`, checked with its
/// owner's trace beside it where the job kept one, in `records`' order. the traces are read on the
/// pool, and an output any of them handed the cache counts as cached for every build's check.
pub fn read_job(records: &[Record], traces: &Path) -> Result<Vec<Build>, String> {
    let kept: Vec<Option<(String, String, u32, Read)>> = records
        .par_iter()
        .map(|record| {
            let Some(kept) = crate::traces::kept(record, traces)? else {
                return Ok(None);
            };
            let mut read = Read::default();
            read.of(&kept.lines, false);
            let owner = std::path::PathBuf::from(format!("{}.ingest", kept.path.display()));
            if owner.exists() {
                let text = std::fs::read_to_string(&owner)
                    .map_err(|e| format!("reading {}: {e}", owner.display()))?;
                let (_, lines) =
                    crate::traces::read(&text).map_err(|e| format!("{}: {e}", owner.display()))?;
                read.of(&lines, true);
            }
            Ok(Some((
                record.scenario().name().to_owned(),
                kept.candidate,
                record.iteration(),
                read,
            )))
        })
        .collect::<Result<_, String>>()?;
    let kept: Vec<(String, String, u32, Read)> = kept.into_iter().flatten().collect();
    let cached: BTreeSet<String> = kept
        .iter()
        .flat_map(|(_, _, _, read)| read.handed.iter().cloned())
        .collect();
    Ok(kept
        .into_iter()
        .map(|(row, candidate, round, read)| Build {
            row,
            candidate,
            round,
            verdicts: verdicts(&read, &cached),
        })
        .collect())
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
        assert!(
            verdicts(&clean, &cached)
                .iter()
                .all(|verdict| *verdict == Verdict::Held)
        );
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
            verdicts(&noexec, &cached)[Check::LinkedWhereRunnable.index()],
            Verdict::Held
        );
        for unjudged in [read(0, none, None), read(0, none, Some(installed(3, None)))] {
            assert!(matches!(
                verdicts(&unjudged, &cached)[Check::LinkedWhereRunnable.index()],
                Verdict::NotObserved(_)
            ));
        }
        let lineless = verdicts(&Read::default(), &cached);
        for check in [Check::NoOutputBytes, Check::NoCachedHeld] {
            assert!(matches!(lineless[check.index()], Verdict::NotObserved(_)));
        }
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
            verdicts(&read, &cached)[Check::NoCachedRooted.index()],
            Verdict::Broken(_)
        ));
    }
}
