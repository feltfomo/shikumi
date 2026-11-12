//! the tree-removal check: no tracked Rust file outside `crates/tree` names `remove_dir_all`, std's
//! or Tokio's, since every tree Shikumi removes goes through shikumi-tree's descriptor walk, whose
//! header says what the walk holds that std's remover doesn't. a name in a `use`, a path or a call
//! counts alike, so an import can't hide a call; a word in a comment or a string is only text.
//!
//! the one exception is the Rust builder's incremental sessions, in [`EXCEPTION`]: the builder is
//! built from its own files and libc alone, so a change elsewhere leaves every Rust unit's identity
//! as it was, and it prunes those sessions with std's remover.

use crate::rust;
use crate::{Finding, Position};

const REMOVER: &[u8] = b"remove_dir_all";

/// the crate whose walk every tree removal goes through.
const OWNER: &str = "crates/tree/";

/// the one file outside [`OWNER`] that may remove a tree with std's remover.
const EXCEPTION: &str = "crates/rust-builder/src/session.rs";

pub(crate) fn applies(path: &str) -> bool {
    rust::applies(path) && !path.starts_with(OWNER) && path != EXCEPTION
}

/// every `remove_dir_all` in the code of `contents`, at its first byte.
pub(crate) fn check(path: &str, contents: &[u8]) -> Vec<Finding> {
    let mut findings = Vec::new();
    rust::code(contents, |at| {
        if rust::ident_at(contents, at) == Some(REMOVER) {
            findings.push(Finding::at(
                path,
                Position::of(contents, at),
                "`remove_dir_all` removes a tree outside shikumi-tree; remove it with \
                 `shikumi_tree::remove_tree`, which gives a directory a program made read-only \
                 back to its owner and holds two descriptors however deep the tree is",
            ));
        }
    });
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(source: &str) -> Vec<(usize, usize)> {
        check("crates/a/src/lib.rs", source.as_bytes())
            .into_iter()
            .map(|finding| {
                let position = finding.position().unwrap();
                (position.line, position.column)
            })
            .collect()
    }

    // std's and Tokio's remover are found however they're reached: by their full path, through a
    // module, imported and called bare, or awaited.
    #[test]
    fn a_planted_remover_is_found() {
        let source = "use std::fs::remove_dir_all;\n\
                      fn a() { std::fs::remove_dir_all(\"x\").unwrap(); }\n\
                      fn b() { fs::remove_dir_all(p)?; remove_dir_all(q)?; }\n\
                      async fn c() { tokio::fs::remove_dir_all(r).await?; }\n";
        assert_eq!(found(source), [(1, 14), (2, 19), (3, 14), (3, 34), (4, 27)]);
    }

    // the word in a comment or a string, and an identifier that only contains it, isn't a call.
    #[test]
    fn text_and_other_names_are_not_found() {
        let source = "// std::fs::remove_dir_all\n\
                      const A: &str = \"remove_dir_all\";\n\
                      fn remove_dir_all_of_it() {}\n\
                      fn my_remove_dir_all() {}\n";
        assert_eq!(found(source), []);
    }

    #[test]
    fn the_owner_and_the_one_exception_are_not_read() {
        assert!(applies("crates/engine/src/warm.rs"));
        assert!(applies("bench/src/store.rs"));
        assert!(!applies("crates/tree/src/lib.rs"));
        assert!(!applies(EXCEPTION));
        assert!(applies("crates/rust-builder/src/main.rs"));
        assert!(!applies("crates/engine/Cargo.toml"));
    }
}
