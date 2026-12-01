//! what a gate run built, for a run that frees what it added: every derivation Nix started a build
//! of, as the run's internal-json stream names it, and each output those derivations name, one store
//! path a line, written whole under the checkout's `.runtime/` each run, red or green. a path a
//! build was refused or failed before writing isn't in the store, which the reader of the list
//! finds for itself.

use std::collections::BTreeSet;
use std::path::Path;

use crate::keep::{self, Tools};

/// where each run's list is written, under the checkout's root; `.runtime/` is gitignored.
pub(crate) const ADDED: &str = ".runtime/gate/added";

/// derivations a query names at once, which keeps each argument list well under the kernel's limit
/// whatever the run built.
const BATCH: usize = 500;

/// writes `built` and every output they name to [`ADDED`] under `root`, and says what it wrote.
pub(crate) fn write(
    tools: &Tools,
    root: &Path,
    built: &BTreeSet<String>,
) -> Result<String, String> {
    let outputs = outputs(tools, built)?;
    let listed: BTreeSet<&str> = built
        .iter()
        .map(String::as_str)
        .chain(outputs.iter().map(String::as_str))
        .collect();
    let text: String = listed.iter().map(|path| format!("{path}\n")).collect();
    let at = root.join(ADDED);
    crate::write_whole(&at, &text).map_err(|error| format!("writing {}: {error}", at.display()))?;
    Ok(format!(
        "gate: {} built derivation(s) and their {} output(s) are named in {}, for a run that frees \
         what it added",
        built.len(),
        outputs.len(),
        at.display()
    ))
}

/// every output `derivations` name, as the store records them.
fn outputs(tools: &Tools, derivations: &BTreeSet<String>) -> Result<Vec<String>, String> {
    let derivations: Vec<&String> = derivations.iter().collect();
    let mut outputs = Vec::new();
    for batch in derivations.chunks(BATCH) {
        let listed = keep::run(
            keep::nix_store(tools)
                .args(["--query", "--outputs"])
                .args(batch),
        )
        .map_err(|error| error.to_string())?;
        outputs.extend(listed.lines().map(str::to_owned));
    }
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // a run frees what it added only if it can name it: the list holds each derivation the
    // stream started a build of and each output it names, once, and nothing the stream didn't
    // build.
    #[test]
    fn the_list_names_each_built_derivation_and_its_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let nix_store = dir.path().join("nix-store");
        std::fs::write(
            &nix_store,
            "#!/bin/sh\n[ \"$1 $2\" = '--query --outputs' ] || exit 9\nshift 2\n\
             for p; do echo \"${p%.drv}\"; echo \"${p%.drv}-doc\"; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&nix_store, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tools = Tools {
            nix: "nix".into(),
            nix_store: nix_store.into(),
            git: "git".into(),
        };
        let built: BTreeSet<String> = ["/nix/store/b-nextest.drv", "/nix/store/a-clippy.drv"]
            .map(str::to_owned)
            .into();
        let said = write(&tools, dir.path(), &built).unwrap();
        assert!(
            said.contains("2 built derivation(s) and their 4 output(s)"),
            "{said}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(ADDED)).unwrap(),
            "/nix/store/a-clippy\n/nix/store/a-clippy-doc\n/nix/store/a-clippy.drv\n\
             /nix/store/b-nextest\n/nix/store/b-nextest-doc\n/nix/store/b-nextest.drv\n"
        );
    }
}
