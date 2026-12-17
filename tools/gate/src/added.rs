//! the list of what a gate run added, for a run that frees what it added. it holds one store path
//! a line, in a file of the run's own under the checkout's `.runtime/`, written red or green.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::keep::{self, Tools};

/// where each run's list is, under the checkout's root, a file named for the run.
pub(crate) const RUNS: &str = ".runtime/gate/runs";

/// how many runs' lists are kept, the newest. a run that frees its store paths does it once its
/// gate ends, so a list is read long before this many later gates have run, and the directory
/// stays this size however many gates the checkout sees.
pub(crate) const KEPT: usize = 16;

/// a gate run's name: the second it started and its process, so no two runs share one, and a
/// later run's list never takes an earlier one's place.
pub(crate) fn run_name(started: SystemTime, process: u32) -> String {
    let seconds = started
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    format!("{seconds}-{process}")
}

/// where run `run`'s list is, under `root`.
pub(crate) fn list(root: &Path, run: &str) -> PathBuf {
    root.join(RUNS).join(run)
}

/// the runs whose lists `runs` holds, oldest first. a run's name is the second it started, then
/// its process.
fn runs_in(runs: &Path) -> std::io::Result<Vec<(u64, u32, PathBuf)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(runs)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((seconds, process)) = name.split_once('-') else {
            continue;
        };
        if let (Ok(seconds), Ok(process), true) = (
            seconds.parse(),
            process.parse(),
            entry.file_type()?.is_file(),
        ) {
            found.push((seconds, process, entry.path()));
        }
    }
    found.sort_unstable();
    Ok(found)
}

/// removes every list in `runs` but the [`KEPT`] newest.
fn keep_newest(runs: &Path) -> std::io::Result<()> {
    remove_older(&runs_in(runs)?)
}

/// removes every list of `found`, oldest first as [`runs_in`] gives them, but the [`KEPT`] newest.
/// a list already gone counts as removed, since another gate in the checkout may have removed it
/// after both listed it.
fn remove_older(found: &[(u64, u32, PathBuf)]) -> std::io::Result<()> {
    for (_, _, path) in &found[..found.len().saturating_sub(KEPT)] {
        match std::fs::remove_file(path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            removed => removed?,
        }
    }
    Ok(())
}

/// paths a query names at once, which keeps each argument list well under the kernel's limit
/// whatever the run built.
const BATCH: usize = 500;

/// writes run `run`'s [`list`] under `root`, and says what it wrote. the list names:
///
/// - the entry `entry` runs from;
/// - each derivation in `built`, which the run's internal-json stream started a build of;
/// - every output those derivations name;
/// - every derivation under `checks` that needs one of `built`.
///
/// a path a build was refused, or failed before writing, isn't in the store. the list's reader
/// finds that for itself. a part `write` can't name is left out and said, and the list is written
/// anyway. the list holds store paths alone, which is all its reader takes, so what's missing is
/// in the line it returns.
pub(crate) fn write(
    tools: &Tools,
    root: &Path,
    run: &str,
    built: &BTreeSet<String>,
    checks: &[String],
    entry: &Path,
) -> Result<String, String> {
    let mut unnamed = Vec::new();
    let mut named = |what: &str, part: Result<Vec<String>, String>| {
        part.unwrap_or_else(|error| {
            unnamed.push(format!("its {what} ({error})"));
            Vec::new()
        })
    };
    let entry = named("entry", entry_of(tools, entry));
    let outputs = named("outputs", query(tools, "--outputs", built.iter()));
    let evaluated = named(
        "evaluated derivations",
        evaluated(tools, built, checks).map(|paths| paths.into_iter().collect()),
    );
    let listed: BTreeSet<&str> = entry
        .iter()
        .chain(built)
        .chain(&outputs)
        .chain(&evaluated)
        .map(String::as_str)
        .collect();
    let text: String = listed.iter().map(|path| format!("{path}\n")).collect();
    let at = list(root, run);
    crate::write_whole(&at, &text).map_err(|error| format!("writing {}: {error}", at.display()))?;
    keep_newest(&root.join(RUNS))
        .map_err(|error| format!("letting go of the oldest runs' lists: {error}"))?;
    let missing = if unnamed.is_empty() {
        String::new()
    } else {
        format!(
            "; it couldn't name {}, which the list leaves out",
            unnamed.join(", ")
        )
    };
    Ok(format!(
        "gate: its entry, {} built derivation(s), their {} output(s) and {} evaluated \
         derivation(s) that need them are named in {}, for a run that frees what it added{missing}",
        built.len(),
        outputs.len(),
        evaluated.len(),
        at.display()
    ))
}

/// the gate's own entry, as the store path holding `program` and the derivation that built it.
/// `nix run .#gate` builds it before the gate starts, so no build of the gate's names it. it's
/// named whether or not this run built it, since the gate can't tell when the store registered it.
/// so the list's reader can rely on it naming the entry, and not on the entry being new to the
/// store.
///
/// its references are left to the list's reader, which follows them from the entry. they're the
/// entry's source and vendored crates, or older paths the run didn't add. an entry with no
/// recorded derivation, such as one a cache gave, is named alone.
fn entry_of(tools: &Tools, program: &Path) -> Result<Vec<String>, String> {
    let asked = |command: &mut std::process::Command| {
        keep::run(command.arg(program))
            .map(|said| said.trim().to_owned())
            .map_err(|error| error.to_string())
    };
    let path = asked(std::process::Command::new(&tools.nix).arg("path-info"))?;
    let deriver = asked(keep::nix_store(tools).args(["--query", "--deriver"]))?;
    // what nix-store prints for a path no derivation is recorded for.
    Ok(std::iter::once(path)
        .chain((deriver != "unknown-deriver").then_some(deriver))
        .collect())
}

/// the derivations under `checks` that need one of `built` but weren't built themselves, such as a
/// check a failed build stopped. each refers to a path the list names. left off the list, it's a
/// dead referrer the store's collector takes with that path, and a delete of the list is refused.
/// a new input-addressed derivation is either built or stopped by a build that started, so it's
/// among these.
fn evaluated(
    tools: &Tools,
    built: &BTreeSet<String>,
    checks: &[String],
) -> Result<BTreeSet<String>, String> {
    if built.is_empty() || checks.is_empty() {
        return Ok(BTreeSet::new());
    }
    let under: BTreeSet<String> = query(tools, "--requisites", checks.iter())?
        .into_iter()
        .filter(|path| path.ends_with(".drv"))
        .collect();
    let needing: BTreeSet<String> = query(tools, "--referrers-closure", built.iter())?
        .into_iter()
        .collect();
    Ok(under
        .intersection(&needing)
        .filter(|path| !built.contains(*path))
        .cloned()
        .collect())
}

/// what `nix-store --query <what>` names for `paths`, asked in batches.
fn query<'a>(
    tools: &Tools,
    what: &str,
    paths: impl Iterator<Item = &'a String>,
) -> Result<Vec<String>, String> {
    let paths: Vec<&String> = paths.collect();
    let mut named = Vec::new();
    for batch in paths.chunks(BATCH) {
        let listed = keep::run(keep::nix_store(tools).args(["--query", what]).args(batch))
            .map_err(|error| error.to_string())?;
        named.extend(listed.lines().map(str::to_owned));
    }
    Ok(named)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// where the planted entry runs from, in the store path [`ENTRY`] names.
    const PROGRAM: &str = "/nix/store/e-gate-0.1.0/bin/gate";

    /// the run every test writes as, unless it says otherwise.
    const RUN: &str = "1797000000-41";

    /// the planted entry's lines in a list, its derivation and its store path.
    const ENTRY: &str = "/nix/store/d-gate-0.1.0.drv\n/nix/store/e-gate-0.1.0\n";

    /// a nix that finds [`PROGRAM`]'s store path, and a nix-store that finds its derivation, if
    /// `deriver`, and answers every other query from `cases`, the arms of a `case` on its first
    /// three arguments.
    fn tools_with(dir: &Path, deriver: bool, cases: &str) -> Tools {
        let planted = |name: &str, script: String| {
            let at = dir.join(name);
            std::fs::write(&at, script).unwrap();
            std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o755)).unwrap();
            at.into_os_string()
        };
        let deriver = if deriver {
            "/nix/store/d-gate-0.1.0.drv"
        } else {
            "unknown-deriver"
        };
        Tools {
            nix: planted(
                "nix",
                format!(
                    "#!/bin/sh\n[ \"$1 $2\" = 'path-info {PROGRAM}' ] || exit 9\n\
                     echo /nix/store/e-gate-0.1.0\n"
                ),
            ),
            nix_store: planted(
                "nix-store",
                format!(
                    "#!/bin/sh\ncase \"$1 $2 $3\" in\n\
                     '--query --deriver {PROGRAM}') echo {deriver} ;;\n{cases}\n\
                     *) exit 9 ;;\nesac\n"
                ),
            ),
            git: "git".into(),
        }
    }

    // a run frees what it added only if it can name it. the list holds each derivation the
    // stream started a build of and each output it names, once, and nothing the stream didn't
    // build.
    #[test]
    fn the_list_names_each_built_derivation_and_its_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(
            dir.path(),
            true,
            "'--query --outputs '*) shift 2\n\
             for p; do echo \"${p%.drv}\"; echo \"${p%.drv}-doc\"; done ;;",
        );
        let built: BTreeSet<String> = ["/nix/store/b-nextest.drv", "/nix/store/a-clippy.drv"]
            .map(str::to_owned)
            .into();
        let said = write(&tools, dir.path(), RUN, &built, &[], Path::new(PROGRAM)).unwrap();
        assert!(
            said.contains("2 built derivation(s), their 4 output(s) and 0 evaluated"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_to_string(list(dir.path(), RUN)).unwrap(),
            "/nix/store/a-clippy\n/nix/store/a-clippy-doc\n/nix/store/a-clippy.drv\n\
             /nix/store/b-nextest\n/nix/store/b-nextest-doc\n/nix/store/b-nextest.drv\n\
             /nix/store/d-gate-0.1.0.drv\n/nix/store/e-gate-0.1.0\n"
        );
    }

    // `nix run .#gate` builds the gate's own entry before the gate starts, so no build the gate
    // runs names it, yet the run added it. the list names the entry's store path and its
    // derivation, or the path alone where no derivation is recorded for it.
    #[test]
    fn the_list_names_the_gate_s_own_entry() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(dir.path(), true, "");
        write(
            &tools,
            dir.path(),
            RUN,
            &BTreeSet::new(),
            &[],
            Path::new(PROGRAM),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(list(dir.path(), RUN)).unwrap(),
            ENTRY
        );
        let tools = tools_with(dir.path(), false, "");
        write(
            &tools,
            dir.path(),
            RUN,
            &BTreeSet::new(),
            &[],
            Path::new(PROGRAM),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(list(dir.path(), RUN)).unwrap(),
            "/nix/store/e-gate-0.1.0\n"
        );
    }

    // a run whose entry can't be named still writes its list, and says the entry is missing from
    // it.
    #[test]
    fn a_run_whose_entry_cant_be_named_still_writes_its_list() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(
            dir.path(),
            true,
            "'--query --outputs '*) shift 2\nfor p; do echo \"${p%.drv}\"; done ;;",
        );
        let at = list(dir.path(), RUN);
        let built: BTreeSet<String> = ["/nix/store/a-clippy.drv".to_owned()].into();
        let said = write(
            &tools,
            dir.path(),
            RUN,
            &built,
            &[],
            Path::new("/not/in/the/store/gate"),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&at).unwrap(),
            "/nix/store/a-clippy\n/nix/store/a-clippy.drv\n"
        );
        assert!(said.contains("couldn't name its entry"), "{said}");
    }

    // a run that frees its paths may come after a later gate has run. each run keeps its own
    // list, so the later one leaves the earlier one's as it was.
    #[test]
    fn a_later_run_leaves_an_earlier_run_s_list() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(
            dir.path(),
            true,
            "'--query --outputs '*) shift 2\nfor p; do echo \"${p%.drv}\"; done ;;",
        );
        let earlier: BTreeSet<String> = ["/nix/store/a-clippy.drv".to_owned()].into();
        let later: BTreeSet<String> = ["/nix/store/b-nextest.drv".to_owned()].into();
        write(&tools, dir.path(), "1-1", &earlier, &[], Path::new(PROGRAM)).unwrap();
        write(&tools, dir.path(), "2-2", &later, &[], Path::new(PROGRAM)).unwrap();
        assert_eq!(
            std::fs::read_to_string(list(dir.path(), "1-1")).unwrap(),
            format!("/nix/store/a-clippy\n/nix/store/a-clippy.drv\n{ENTRY}")
        );
        assert_eq!(
            std::fs::read_to_string(list(dir.path(), "2-2")).unwrap(),
            format!("/nix/store/b-nextest\n/nix/store/b-nextest.drv\n{ENTRY}")
        );
    }

    // however many gates run, the checkout keeps only the newest runs' lists.
    #[test]
    fn only_the_newest_runs_lists_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(dir.path(), true, "");
        for second in 1..=u64::try_from(KEPT).unwrap() + 4 {
            let run = format!("{second}-7");
            write(
                &tools,
                dir.path(),
                &run,
                &BTreeSet::new(),
                &[],
                Path::new(PROGRAM),
            )
            .unwrap();
        }
        let kept: Vec<u64> = runs_in(&dir.path().join(RUNS))
            .unwrap()
            .into_iter()
            .map(|(second, _, _)| second)
            .collect();
        assert_eq!(
            kept,
            (5..=u64::try_from(KEPT).unwrap() + 4).collect::<Vec<_>>()
        );
    }

    // two gates in one checkout can both find an old list, and the one that removes it second
    // finds it gone. that's the list removed, and the rest still go.
    #[test]
    fn a_list_another_run_removed_first_counts_as_removed() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join(RUNS);
        std::fs::create_dir_all(&runs).unwrap();
        for second in 1..=u64::try_from(KEPT).unwrap() + 2 {
            std::fs::write(runs.join(format!("{second}-7")), "").unwrap();
        }
        let found = runs_in(&runs).unwrap();
        std::fs::remove_file(runs.join("1-7")).unwrap();
        remove_older(&found).unwrap();
        let kept: Vec<u64> = runs_in(&runs)
            .unwrap()
            .into_iter()
            .map(|(second, _, _)| second)
            .collect();
        assert_eq!(
            kept,
            (3..=u64::try_from(KEPT).unwrap() + 2).collect::<Vec<_>>()
        );
    }

    // a red gate's evaluation wrote derivations nothing built. a check whose dependency failed
    // refers to the failed build's derivation, so left off the list it's a dead referrer, and the
    // delete is refused. the list names it. it leaves out what the checks need that needs nothing
    // the run built, here the source and a derivation from before.
    #[test]
    fn a_derivation_the_evaluation_wrote_that_needs_a_built_one_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(
            dir.path(),
            true,
            "'--query --outputs /nix/store/binaries.drv') echo /nix/store/binaries ;;\n\
             '--query --requisites /nix/store/registry-cli.drv') printf '%s\\n' \
             /nix/store/registry-cli.drv /nix/store/driver.drv /nix/store/binaries.drv \
             /nix/store/older.drv /nix/store/x-source ;;\n\
             '--query --referrers-closure /nix/store/binaries.drv') printf '%s\\n' \
             /nix/store/binaries.drv /nix/store/driver.drv /nix/store/registry-cli.drv \
             /nix/store/elsewhere.drv ;;",
        );
        let built: BTreeSet<String> = ["/nix/store/binaries.drv".to_owned()].into();
        let said = write(
            &tools,
            dir.path(),
            RUN,
            &built,
            &["/nix/store/registry-cli.drv".to_owned()],
            Path::new(PROGRAM),
        )
        .unwrap();
        assert!(said.contains("2 evaluated derivation(s)"), "{said}");
        assert_eq!(
            std::fs::read_to_string(list(dir.path(), RUN)).unwrap(),
            "/nix/store/binaries\n/nix/store/binaries.drv\n/nix/store/d-gate-0.1.0.drv\n\
             /nix/store/driver.drv\n/nix/store/e-gate-0.1.0\n/nix/store/registry-cli.drv\n"
        );
    }
}
