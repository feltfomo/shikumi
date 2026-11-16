//! a workspace member's `[lints]` as the lint flags Cargo gives each of its units, which neither
//! `cargo metadata` nor the unit graph carries, so they're read from the manifests. the reading
//! and the flags follow Cargo 1.99.0 (rust-lang/rust b940084d7 `src/tools/cargo`):
//! `lints_to_rustflags` and `lints_inherit_with` in `src/workspace/parser/mod.rs` and the
//! `TomlLint` types in `crates/cargo-util-schemas/src/manifest/mod.rs`. a package outside the
//! workspace gets none, since its lints are capped.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use shikumi_parallel::rayon::prelude::*;

use crate::RustError;

/// a manifest's `[lints]`: its own table of tools, or `workspace = true` to take the root's.
#[derive(Debug, Default, Deserialize)]
struct Inheritable {
    #[serde(default)]
    workspace: bool,
    #[serde(flatten)]
    lints: Lints,
}

/// lint levels by tool, then by lint.
type Lints = BTreeMap<String, BTreeMap<String, Lint>>;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Lint {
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
enum Level {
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

#[derive(Debug, Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    lints: Option<Inheritable>,
    #[serde(default)]
    workspace: Option<Workspace>,
}

#[derive(Debug, Default, Deserialize)]
struct Workspace {
    #[serde(default)]
    lints: Option<Lints>,
}

/// the lint flags for each member, by its package id, with its manifest, in the workspace whose
/// root manifest is `root`. a member's flags are each level as `--<level>=<lint>`, a tool's lint
/// as `<tool>::<lint>`, by priority, then by lint name from the end of the alphabet, then by
/// flag, and after them each `check-cfg` that `rust.unexpected_cfgs` names. Cargo's own lints
/// aren't rustc's, and are left out.
pub(crate) fn flags(
    members: Vec<(String, PathBuf)>,
    root: &Path,
) -> Result<BTreeMap<String, Vec<String>>, RustError> {
    flags_read(members, root, &|path| std::fs::read_to_string(path))
}

/// [`flags`], with each manifest's text from `read`. every manifest, the root's among them, is
/// read and parsed once, side by side, however many members inherit the root's table: the root
/// is the largest manifest, and a workspace can have thousands of members.
fn flags_read(
    members: Vec<(String, PathBuf)>,
    root: &Path,
    read: &(dyn Fn(&Path) -> std::io::Result<String> + Sync),
) -> Result<BTreeMap<String, Vec<String>>, RustError> {
    let mut paths: Vec<&Path> = members
        .iter()
        .map(|(_, manifest)| manifest.as_path())
        .collect();
    paths.push(root);
    paths.sort_unstable();
    paths.dedup();
    let parsed: HashMap<&Path, Manifest> = paths
        .into_par_iter()
        .map(|path| {
            let text = read(path).map_err(RustError::io(path))?;
            let manifest = toml::from_str(&text).map_err(|error| {
                RustError::Workspace(format!("{}'s lints: {error}", path.display()))
            })?;
            Ok((path, manifest))
        })
        .collect::<Result<_, RustError>>()?;
    let inherited = parsed[root]
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.lints.as_ref());
    members
        .par_iter()
        .map(|(id, manifest)| {
            let Some(own) = &parsed[manifest.as_path()].lints else {
                return Ok((id.clone(), Vec::new()));
            };
            let lints = if own.workspace {
                if !own.lints.is_empty() {
                    return Err(RustError::Workspace(format!(
                        "{} sets `lints.workspace = true` and lints of its own, which Cargo \
                         refuses",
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
            Ok((id.clone(), to_flags(lints, manifest)?))
        })
        .collect()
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
    use super::*;

    fn written(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    // the flags and their order are Cargo 1.99.0's for the same table: priority first, then the
    // lint's name from the end of the alphabet, so a group like `all` at the default priority
    // comes after the lints it holds.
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
        let flags = flags(
            vec![("a".to_owned(), root.path().join("a/Cargo.toml"))],
            &root.path().join("Cargo.toml"),
        )
        .unwrap();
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
        let members = ["a", "b"].map(|member| {
            (
                member.to_owned(),
                root.path().join(member).join("Cargo.toml"),
            )
        });
        let flags = flags(members.to_vec(), &root.path().join("Cargo.toml")).unwrap();
        assert_eq!(flags["a"], Vec::<String>::new());
        assert_eq!(flags["b"], ["--forbid=unused"]);
    }

    // the root's table is read once for a workspace whose every member inherits it, and so is a
    // root that's a member itself: reading it once per member made planning grow with members
    // times the largest manifest.
    #[test]
    fn every_manifest_is_read_once_however_many_members_inherit_the_root() {
        let root = Path::new("/w/Cargo.toml");
        let inheriting = "[package]\nname = \"m\"\n\n[lints]\nworkspace = true\n";
        let mut members: Vec<(String, PathBuf)> = (0..64)
            .map(|member| {
                (
                    format!("m{member}"),
                    PathBuf::from(format!("/w/m{member}/Cargo.toml")),
                )
            })
            .collect();
        members.push(("root".to_owned(), root.to_owned()));
        let reads = std::sync::Mutex::new(BTreeMap::<PathBuf, usize>::new());
        let flags = flags_read(members, root, &|path| {
            *reads.lock().unwrap().entry(path.to_owned()).or_default() += 1;
            Ok(if path == root {
                format!("{inheriting}\n[workspace.lints.rust]\nunused = \"deny\"\n")
            } else {
                inheriting.to_owned()
            })
        })
        .unwrap();
        assert_eq!(flags.len(), 65);
        assert!(flags.values().all(|flags| flags == &["--deny=unused"]));
        let reads = reads.into_inner().unwrap();
        assert_eq!(reads.len(), 65);
        assert!(reads.values().all(|&count| count == 1), "{reads:?}");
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
        let root_manifest = root.path().join("Cargo.toml");
        for member in ["a", "b"] {
            let manifest = root.path().join(member).join("Cargo.toml");
            assert!(
                flags(vec![(member.to_owned(), manifest)], &root_manifest).is_err(),
                "{member} was accepted"
            );
        }
    }
}
