//! what a gate run added, for a run that frees what it added: every derivation Nix started a build
//! of, as the run's internal-json stream names it, each output those derivations name, and every
//! derivation the evaluation wrote that needs one of them, one store path a line, written whole
//! under the checkout's `.runtime/` each run, red or green. a path a build was refused or failed
//! before writing isn't in the store, which the reader of the list finds for itself.

use std::collections::BTreeSet;
use std::path::Path;

use crate::keep::{self, Tools};

/// where each run's list is written, under the checkout's root; `.runtime/` is gitignored.
pub(crate) const ADDED: &str = ".runtime/gate/added";

/// paths a query names at once, which keeps each argument list well under the kernel's limit
/// whatever the run built.
const BATCH: usize = 500;

/// writes `built`, every output they name and every derivation under `checks` that needs one of
/// `built` to [`ADDED`] under `root`, and says what it wrote.
pub(crate) fn write(
    tools: &Tools,
    root: &Path,
    built: &BTreeSet<String>,
    checks: &[String],
) -> Result<String, String> {
    let outputs = query(tools, "--outputs", built.iter())?;
    let evaluated = evaluated(tools, built, checks)?;
    let listed: BTreeSet<&str> = built
        .iter()
        .chain(&outputs)
        .chain(&evaluated)
        .map(String::as_str)
        .collect();
    let text: String = listed.iter().map(|path| format!("{path}\n")).collect();
    let at = root.join(ADDED);
    crate::write_whole(&at, &text).map_err(|error| format!("writing {}: {error}", at.display()))?;
    Ok(format!(
        "gate: {} built derivation(s), their {} output(s) and {} evaluated derivation(s) that \
         need them are named in {}, for a run that frees what it added",
        built.len(),
        outputs.len(),
        evaluated.len(),
        at.display()
    ))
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

    /// a nix-store that answers the three queries from `script`'s cases.
    fn tools_with(dir: &Path, script: &str) -> Tools {
        let nix_store = dir.join("nix-store");
        std::fs::write(&nix_store, script).unwrap();
        std::fs::set_permissions(&nix_store, std::fs::Permissions::from_mode(0o755)).unwrap();
        Tools {
            nix: "nix".into(),
            nix_store: nix_store.into(),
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
            "#!/bin/sh\n[ \"$1 $2\" = '--query --outputs' ] || exit 9\nshift 2\n\
             for p; do echo \"${p%.drv}\"; echo \"${p%.drv}-doc\"; done\n",
        );
        let built: BTreeSet<String> = ["/nix/store/b-nextest.drv", "/nix/store/a-clippy.drv"]
            .map(str::to_owned)
            .into();
        let said = write(&tools, dir.path(), &built, &[]).unwrap();
        assert!(
            said.contains("2 built derivation(s), their 4 output(s) and 0 evaluated"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            "/nix/store/a-clippy\n/nix/store/a-clippy-doc\n/nix/store/a-clippy.drv\n\
             /nix/store/b-nextest\n/nix/store/b-nextest-doc\n/nix/store/b-nextest.drv\n"
        );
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
            "#!/bin/sh\ncase \"$1 $2 $3\" in\n\
             '--query --outputs /nix/store/binaries.drv') echo /nix/store/binaries ;;\n\
             '--query --requisites /nix/store/registry-cli.drv') printf '%s\\n' \
             /nix/store/registry-cli.drv /nix/store/driver.drv /nix/store/binaries.drv \
             /nix/store/older.drv /nix/store/x-source ;;\n\
             '--query --referrers-closure /nix/store/binaries.drv') printf '%s\\n' \
             /nix/store/binaries.drv /nix/store/driver.drv /nix/store/registry-cli.drv \
             /nix/store/elsewhere.drv ;;\n\
             *) exit 9 ;;\nesac\n",
        );
        let built: BTreeSet<String> = ["/nix/store/binaries.drv".to_owned()].into();
        let said = write(
            &tools,
            dir.path(),
            &built,
            &["/nix/store/registry-cli.drv".to_owned()],
        )
        .unwrap();
        assert!(said.contains("2 evaluated derivation(s)"), "{said}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            "/nix/store/binaries\n/nix/store/binaries.drv\n/nix/store/driver.drv\n\
             /nix/store/registry-cli.drv\n"
        );
    }
}
