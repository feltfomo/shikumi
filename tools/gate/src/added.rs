//! what a gate run added, for a run that frees what it added: the gate's own entry, every
//! derivation Nix started a build of, as the run's internal-json stream names it, each output those
//! derivations name, and every derivation the evaluation wrote that needs one of them, one store
//! path a line, written whole under the checkout's `.runtime/` each run, red or green. a path a
//! build was refused or failed before writing isn't in the store, which the reader of the list
//! finds for itself.

use std::collections::BTreeSet;
use std::path::Path;

use crate::keep::{self, Tools};

/// where each run's list is written, under the checkout's root; `.runtime/` is gitignored.
pub(crate) const ADDED: &str = ".runtime/gate/added";

/// paths a query names at once, which keeps each argument list well under the kernel's limit
/// whatever the run built.
const BATCH: usize = 500;

/// writes the entry `entry` runs from, `built`, every output they name and every derivation under
/// `checks` that needs one of `built` to [`ADDED`] under `root`, and says what it wrote. a part it
/// can't name is left out and said, and the list is written anyway, so the last run's is never
/// read as this one's; the list holds store paths alone, which is all its reader takes, so what's
/// missing is in the line it returns.
pub(crate) fn write(
    tools: &Tools,
    root: &Path,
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
    let at = root.join(ADDED);
    crate::write_whole(&at, &text).map_err(|error| format!("writing {}: {error}", at.display()))?;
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
/// named whether or not this run built it: the gate can't tell when the store registered it, and
/// the store recorder that reads the list refuses a path registered before its run's mark. its
/// references are left to the list's reader, which follows them from the entry: they're the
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
/// check a failed build stopped. each refers to a path the list names, so left off it, it's a dead
/// referrer the store's collector takes with that path, and a delete of the list is refused. a new
/// input-addressed derivation is either built or stopped by a build that started, so it's among
/// these.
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

    /// the planted entry's lines in a list: its derivation and its store path.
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

    // a run frees what it added only if it can name it: the list holds each derivation the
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
        let said = write(&tools, dir.path(), &built, &[], Path::new(PROGRAM)).unwrap();
        assert!(
            said.contains("2 built derivation(s), their 4 output(s) and 0 evaluated"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            "/nix/store/a-clippy\n/nix/store/a-clippy-doc\n/nix/store/a-clippy.drv\n\
             /nix/store/b-nextest\n/nix/store/b-nextest-doc\n/nix/store/b-nextest.drv\n\
             /nix/store/d-gate-0.1.0.drv\n/nix/store/e-gate-0.1.0\n"
        );
    }

    // `nix run .#gate` builds the gate's own entry before the gate starts, so no build the gate
    // runs names it, yet the run added it: the list names the entry's store path and its
    // derivation, or the path alone where no derivation is recorded for it.
    #[test]
    fn the_list_names_the_gate_s_own_entry() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(dir.path(), true, "");
        write(
            &tools,
            dir.path(),
            &BTreeSet::new(),
            &[],
            Path::new(PROGRAM),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            ENTRY
        );
        let tools = tools_with(dir.path(), false, "");
        write(
            &tools,
            dir.path(),
            &BTreeSet::new(),
            &[],
            Path::new(PROGRAM),
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            "/nix/store/e-gate-0.1.0\n"
        );
    }

    // a run whose entry can't be named still writes its list, in place of the last run's, so the
    // last run's isn't read as this one's, and says the entry is missing from it.
    #[test]
    fn a_run_whose_entry_cant_be_named_still_writes_its_list() {
        let dir = tempfile::tempdir().unwrap();
        let tools = tools_with(
            dir.path(),
            true,
            "'--query --outputs '*) shift 2\nfor p; do echo \"${p%.drv}\"; done ;;",
        );
        let at = dir.path().join(ADDED);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::fs::write(&at, "/nix/store/x-the-last-run\n").unwrap();
        let built: BTreeSet<String> = ["/nix/store/a-clippy.drv".to_owned()].into();
        let said = write(
            &tools,
            dir.path(),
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

    // a red gate's evaluation wrote derivations nothing built: a check whose dependency failed
    // refers to the failed build's derivation, so left off the list it's a dead referrer, and the
    // delete is refused. the list names it, and leaves out what the checks need that needs nothing
    // the run built, the source and a derivation from before.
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
            &built,
            &["/nix/store/registry-cli.drv".to_owned()],
            Path::new(PROGRAM),
        )
        .unwrap();
        assert!(said.contains("2 evaluated derivation(s)"), "{said}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            "/nix/store/binaries\n/nix/store/binaries.drv\n/nix/store/d-gate-0.1.0.drv\n\
             /nix/store/driver.drv\n/nix/store/e-gate-0.1.0\n/nix/store/registry-cli.drv\n"
        );
    }
}
