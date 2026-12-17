//! a workspace member's `[lints]` as the lint flags Cargo gives each of its units, from its
//! manifest as [`crate::manifests`] reads it. the reading and the flags follow Cargo 1.99.0 and
//! 1.100.0 (`src/tools/cargo` of rust-lang/rust b940084d7 and 0ef1bc386): `lints_to_rustflags` and
//! `lints_inherit_with` in `src/workspace/parser/mod.rs` and the `TomlLint` types in
//! `crates/cargo-util-schemas/src/manifest/mod.rs`.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::RustError;

/// a manifest's `[lints]`: its own table of tools, or `workspace = true` to take the root's.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct Inheritable {
    #[serde(default)]
    workspace: bool,
    #[serde(flatten)]
    lints: Lints,
}

/// lint levels by tool, then by lint.
pub(crate) type Lints = BTreeMap<String, BTreeMap<String, Lint>>;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum Lint {
    Level(Level),
    Config {
        level: Level,
        #[serde(default)]
        priority: i8,
        #[serde(flatten)]
        config: toml::Table,
    },
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Level {
    Forbid,
    Deny,
    Warn,
    Allow,
}

impl Level {
    fn flag(self) -> &'static str {
        match self {
            Self::Forbid => "--forbid",
            Self::Deny => "--deny",
            Self::Warn => "--warn",
            Self::Allow => "--allow",
        }
    }
}

impl Lint {
    fn level(&self) -> Level {
        match self {
            Self::Level(level) | Self::Config { level, .. } => *level,
        }
    }

    fn priority(&self) -> i8 {
        match self {
            Self::Level(_) => 0,
            Self::Config { priority, .. } => *priority,
        }
    }
}

/// the lint flags of a member whose manifest at `manifest` has the table `own`, in the workspace
/// whose root manifest at `root` defines `inherited`. each level is `--<level>=<lint>`, with a
/// tool's lint as `<tool>::<lint>`. they're ordered by priority, then by lint name from the end of
/// the alphabet, then by flag. each `check-cfg` that `rust.unexpected_cfgs` names comes after
/// them. Cargo's own lints aren't rustc's, and are left out.
pub(crate) fn flags(
    own: &Inheritable,
    inherited: Option<&Lints>,
    root: &Path,
    manifest: &Path,
) -> Result<Vec<String>, RustError> {
    let lints = if own.workspace {
        if !own.lints.is_empty() {
            return Err(RustError::Workspace(format!(
                "{} sets `lints.workspace = true` and lints of its own, which Cargo refuses",
                manifest.display()
            )));
        }
        inherited.ok_or_else(|| {
            RustError::Workspace(format!(
                "{} inherits `workspace.lints`, which {} doesn't define",
                manifest.display(),
                root.display()
            ))
        })?
    } else {
        &own.lints
    };
    to_flags(lints, manifest)
}

fn to_flags(lints: &Lints, manifest: &Path) -> Result<Vec<String>, RustError> {
    let mut levels: Vec<(i8, Reverse<&str>, String)> = lints
        .iter()
        .filter(|(tool, _)| *tool != "cargo")
        .flat_map(|(tool, lints)| {
            lints.iter().map(move |(name, lint)| {
                let flag = lint.level().flag();
                let option = if tool == "rust" {
                    format!("{flag}={name}")
                } else {
                    format!("{flag}={tool}::{name}")
                };
                (lint.priority(), Reverse(name.as_str()), option)
            })
        })
        .collect();
    levels.sort();
    let mut flags: Vec<String> = levels.into_iter().map(|(_, _, option)| option).collect();
    if let Some(Lint::Config { config, .. }) = lints
        .get("rust")
        .and_then(|rust| rust.get("unexpected_cfgs"))
        && let Some(check_cfg) = config.get("check-cfg")
    {
        let values = check_cfg
            .as_array()
            .and_then(|values| {
                values
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned))
                    .collect::<Option<Vec<String>>>()
            })
            .ok_or_else(|| {
                RustError::Workspace(format!(
                    "{}: `lints.rust.unexpected_cfgs.check-cfg` must be a list of strings",
                    manifest.display()
                ))
            })?;
        for value in values {
            flags.push("--check-cfg".to_owned());
            flags.push(value);
        }
    }
    Ok(flags)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    fn written(root: &std::path::Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    /// each member's lint flags, by its name, in the workspace written at `root`.
    fn flags(
        root: &std::path::Path,
        members: &[&str],
    ) -> Result<std::collections::BTreeMap<String, Vec<String>>, crate::RustError> {
        let members: Vec<(String, PathBuf)> = members
            .iter()
            .map(|member| ((*member).to_owned(), root.join(member).join("Cargo.toml")))
            .collect();
        let read = crate::manifests::read(members, &root.join("Cargo.toml"))?;
        Ok(read
            .into_iter()
            .map(|(id, member)| (id, member.lints))
            .collect())
    }

    // the flags and their order are Cargo 1.99.0's and 1.100.0's for the same table: priority
    // first, then the lint's name from the end of the alphabet, so a group like `all` at the
    // default priority comes after the lints it holds.
    #[test]
    fn a_members_inherited_lints_give_cargos_flags_in_cargos_order() {
        let root = tempfile::tempdir().unwrap();
        written(
            root.path(),
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nmembers = [\"a\"]\n\n[workspace.lints.rust]\n\
                     unsafe_op_in_unsafe_fn = \"deny\"\nunreachable_pub = \"warn\"\n\
                     unexpected_cfgs = { level = \"warn\", check-cfg = [\"cfg(x)\"] }\n\n\
                     [workspace.lints.clippy]\nall = { level = \"deny\", priority = -1 }\n\
                     todo = \"deny\"\n\n[workspace.lints.cargo]\nimplicit_features = \"warn\"\n",
                ),
                (
                    "a/Cargo.toml",
                    "[package]\nname = \"a\"\n\n[lints]\nworkspace = true\n",
                ),
            ],
        );
        let flags = flags(root.path(), &["a"]).unwrap();
        assert_eq!(
            flags["a"],
            [
                "--deny=clippy::all",
                "--deny=unsafe_op_in_unsafe_fn",
                "--warn=unreachable_pub",
                "--warn=unexpected_cfgs",
                "--deny=clippy::todo",
                "--check-cfg",
                "cfg(x)",
            ]
        );
    }

    #[test]
    fn a_member_without_lints_has_no_flags_and_its_own_table_is_its_own() {
        let root = tempfile::tempdir().unwrap();
        written(
            root.path(),
            &[
                (
                    "Cargo.toml",
                    "[workspace]\n\n[workspace.lints.rust]\ndead_code = \"deny\"\n",
                ),
                ("a/Cargo.toml", "[package]\nname = \"a\"\n"),
                (
                    "b/Cargo.toml",
                    "[package]\nname = \"b\"\n\n[lints.rust]\nunused = \"forbid\"\n",
                ),
            ],
        );
        let flags = flags(root.path(), &["a", "b"]).unwrap();
        assert_eq!(flags["a"], Vec::<String>::new());
        assert_eq!(flags["b"], ["--forbid=unused"]);
    }

    #[test]
    fn inheriting_lints_the_root_doesnt_define_or_beside_its_own_is_refused() {
        let root = tempfile::tempdir().unwrap();
        written(
            root.path(),
            &[
                ("Cargo.toml", "[workspace]\n"),
                (
                    "a/Cargo.toml",
                    "[package]\nname = \"a\"\n\n[lints]\nworkspace = true\n",
                ),
                (
                    "b/Cargo.toml",
                    "[package]\nname = \"b\"\n\n[lints]\nworkspace = true\n\n\
                     [lints.rust]\nunused = \"deny\"\n",
                ),
            ],
        );
        for member in ["a", "b"] {
            assert!(
                flags(root.path(), &[member]).is_err(),
                "{member} was accepted"
            );
        }
    }
}
