//! the manifest check: every tracked crate manifest takes the workspace's lints with
//! `[lints] workspace = true`. Cargo applies `[workspace.lints]` only to a crate that opts in, so a
//! manifest without it builds and passes Clippy with every denial the workspace sets dropped, and
//! nothing says so.
//!
//! a manifest is a crate's when it has a `[package]` table; the workspace's own manifest, with no
//! package, has nothing to opt in. TOML isn't parsed in full here: a table header and a key are
//! read off a line, which is how every manifest in the tree writes them, and a crate that writes
//! the opt-in another way, such as an inline table, is reported until this reads that way too.

use crate::{Finding, Position};

pub(crate) fn applies(path: &str) -> bool {
    path == "Cargo.toml" || path.ends_with("/Cargo.toml")
}

pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let text = String::from_utf8_lossy(contents);
    let mut table = String::new();
    let mut package = None;
    let mut opted_in = false;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let at = offset;
        offset += line.len();
        let line = line.split('#').next().unwrap_or("").trim();
        if let Some(header) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            table = header.trim().to_owned();
            if table == "package" {
                package = Some(at);
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let full = if table.is_empty() {
            key.to_owned()
        } else {
            format!("{table}.{key}")
        };
        if full.replace(' ', "") == "lints.workspace" && value.trim() == "true" {
            opted_in = true;
        }
    }
    match package {
        Some(at) if !opted_in => vec![Finding::at(
            path,
            Position::of(contents, at),
            "this crate doesn't take the workspace's lints; add `[lints]` with `workspace = true`, \
             or Clippy drops every denial the workspace sets for it",
        )],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(source: &str) -> Vec<usize> {
        check("crates/a/Cargo.toml", source.as_bytes())
            .into_iter()
            .map(|finding| finding.position().unwrap().line)
            .collect()
    }

    // a crate with no `[lints]` at all, one whose table says something else, and one that only
    // mentions the key in a comment or under another table are found, at their `[package]`.
    #[test]
    fn a_crate_without_the_workspace_lints_is_found() {
        let package = "[package]\nname = \"a\"\n";
        assert_eq!(found(package), [1]);
        assert_eq!(
            found(&format!("{package}\n[lints]\nworkspace = false\n")),
            [1]
        );
        assert_eq!(
            found(&format!("{package}\n[lints]\n# workspace = true\n")),
            [1]
        );
        assert_eq!(
            found(&format!(
                "{package}\n[lints]\n\n[dependencies]\nworkspace = true\n"
            )),
            [1]
        );
        assert_eq!(found(&format!("[lib]\n{package}")), [2]);
    }

    // the table form every manifest here uses, the dotted key, and the workspace's own manifest,
    // which has no crate to opt in, all pass.
    #[test]
    fn a_crate_that_opts_in_or_a_workspace_passes() {
        let package = "[package]\nname = \"a\"\n";
        let none: [usize; 0] = [];
        assert_eq!(
            found(&format!("{package}\n[lints]\nworkspace = true\n")),
            none
        );
        assert_eq!(
            found(&format!("{package}\n[ lints ]\nworkspace = true # held\n")),
            none
        );
        assert_eq!(found(&format!("lints.workspace = true\n{package}")), none);
        assert_eq!(found("[workspace]\nmembers = [\"a\"]\n"), none);
    }

    #[test]
    fn only_manifests_are_read() {
        assert!(applies("Cargo.toml") && applies("crates/a/Cargo.toml"));
        assert!(!applies("crates/a/NotCargo.toml") && !applies("Cargo.lock"));
    }
}
