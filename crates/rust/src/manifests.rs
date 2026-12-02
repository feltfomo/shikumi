//! what each workspace member's manifest says that neither `cargo metadata` nor the unit graph
//! carries, read from the manifests Cargo read: its lint flags (see [`crate::lints`]) and the
//! targets that turn the test harness off. a package outside the workspace has neither: its lints
//! are capped and its tests aren't built.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use shikumi_parallel::rayon::prelude::*;

use crate::RustError;
use crate::lints::{Inheritable, Lints};
use crate::unit_graph::{GraphTarget, TargetKind};

/// what a member's manifest gives its units.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    /// the lint flags Cargo gives each of its units.
    pub(crate) lints: Vec<String>,
    /// its targets that set `harness = false`.
    pub(crate) unharnessed: Vec<Unharnessed>,
}

/// a target that sets `harness = false`: the library, which is named by its table alone, or a
/// target of one of the named tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Unharnessed {
    Lib,
    Bin(String),
    Test(String),
    Bench(String),
    Example(String),
}

impl Member {
    /// whether `target` is built with the test harness when it's built as a test, which Cargo
    /// 1.99.0 takes from the target's own table, `true` by default (`configure` in
    /// src/workspace/parser/targets.rs).
    pub(crate) fn harness(&self, target: &GraphTarget) -> bool {
        let named = |kind: TargetKind| target.is(kind).then_some(target.name.as_str());
        !self.unharnessed.iter().any(|off| match off {
            Unharnessed::Bin(name) => named(TargetKind::Bin) == Some(name),
            Unharnessed::Test(name) => named(TargetKind::Test) == Some(name),
            Unharnessed::Bench(name) => named(TargetKind::Bench) == Some(name),
            Unharnessed::Example(name) => named(TargetKind::Example) == Some(name),
            Unharnessed::Lib => !target.kind.iter().any(|kind| {
                matches!(
                    kind,
                    TargetKind::Bin
                        | TargetKind::Test
                        | TargetKind::Bench
                        | TargetKind::Example
                        | TargetKind::CustomBuild
                )
            }),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct Manifest {
    #[serde(default)]
    lints: Option<Inheritable>,
    #[serde(default)]
    workspace: Option<Workspace>,
    #[serde(default)]
    lib: Option<Target>,
    #[serde(default)]
    bin: Vec<Target>,
    #[serde(default)]
    test: Vec<Target>,
    #[serde(default)]
    bench: Vec<Target>,
    #[serde(default)]
    example: Vec<Target>,
}

#[derive(Debug, Default, Deserialize)]
struct Workspace {
    #[serde(default)]
    lints: Option<Lints>,
}

/// a target's table, of which only what this reads.
#[derive(Debug, Default, Deserialize)]
struct Target {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    harness: Option<bool>,
}

impl Manifest {
    fn unharnessed(&self) -> Vec<Unharnessed> {
        let off = |target: &Target| target.harness == Some(false);
        let named = |targets: &[Target], table: fn(String) -> Unharnessed| {
            targets
                .iter()
                .filter(|target| off(target))
                .filter_map(|target| target.name.clone().map(table))
                .collect::<Vec<_>>()
        };
        let mut unharnessed: Vec<Unharnessed> = self
            .lib
            .as_ref()
            .filter(|lib| off(lib))
            .map(|_| Unharnessed::Lib)
            .into_iter()
            .collect();
        unharnessed.extend(named(&self.bin, Unharnessed::Bin));
        unharnessed.extend(named(&self.test, Unharnessed::Test));
        unharnessed.extend(named(&self.bench, Unharnessed::Bench));
        unharnessed.extend(named(&self.example, Unharnessed::Example));
        unharnessed
    }
}

/// what each member's manifest says, by its package id, with its manifest, in the workspace whose
/// root manifest is `root`.
pub(crate) fn read(
    members: Vec<(String, PathBuf)>,
    root: &Path,
) -> Result<BTreeMap<String, Member>, RustError> {
    read_with(members, root, &|path| std::fs::read_to_string(path))
}

/// [`read`], with each manifest's text from `read`. every manifest, the root's among them, is
/// read and parsed once, side by side, however many members inherit the root's lints: the root
/// is the largest manifest, and a workspace can have thousands of members.
fn read_with(
    members: Vec<(String, PathBuf)>,
    root: &Path,
    read: &(dyn Fn(&Path) -> std::io::Result<String> + Sync),
) -> Result<BTreeMap<String, Member>, RustError> {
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
            let manifest = toml::from_str(&text)
                .map_err(|error| RustError::Workspace(format!("{}: {error}", path.display())))?;
            Ok((path, manifest))
        })
        .collect::<Result<_, RustError>>()?;
    let inherited = parsed[root]
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.lints.as_ref());
    members
        .par_iter()
        .map(|(id, path)| {
            let manifest = &parsed[path.as_path()];
            let lints = match &manifest.lints {
                Some(own) => crate::lints::flags(own, inherited, root, path)?,
                None => Vec::new(),
            };
            let member = Member {
                lints,
                unharnessed: manifest.unharnessed(),
            };
            Ok((id.clone(), member))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(kind: &str, name: &str) -> GraphTarget {
        serde_json::from_value(serde_json::json!({
            "kind": [kind],
            "crate_types": [kind],
            "name": name,
            "src_path": "/w/src/lib.rs",
            "edition": "2024",
        }))
        .unwrap()
    }

    // each table's `harness = false` turns the harness off for its own target alone: a test of
    // the same name as an unharnessed bench, or the library beside an unharnessed test, keeps it.
    #[test]
    fn harness_off_is_read_from_each_target_s_own_table() {
        let root = Path::new("/w/Cargo.toml");
        let text = "[package]\nname = \"m\"\n\n[lib]\nharness = false\n\n\
                    [[bin]]\nname = \"tool\"\nharness = false\n\n\
                    [[test]]\nname = \"plain\"\nharness = false\n\n\
                    [[test]]\nname = \"usual\"\n\n\
                    [[bench]]\nname = \"usual\"\nharness = false\n\n\
                    [[example]]\nname = \"demo\"\nharness = false\n";
        let read = read_with(vec![("m".to_owned(), root.to_owned())], root, &|_| {
            Ok(text.to_owned())
        })
        .unwrap();
        let member = &read["m"];
        for (kind, name, harness) in [
            ("lib", "m", false),
            ("proc-macro", "m", false),
            ("bin", "tool", false),
            ("bin", "other", true),
            ("test", "plain", false),
            ("test", "usual", true),
            ("bench", "usual", false),
            ("example", "demo", false),
            ("custom-build", "build-script-build", true),
        ] {
            assert_eq!(
                member.harness(&target(kind, name)),
                harness,
                "{kind} {name}"
            );
        }
        let usual = read_with(vec![("m".to_owned(), root.to_owned())], root, &|_| {
            Ok("[package]\nname = \"m\"\n".to_owned())
        })
        .unwrap();
        assert!(usual["m"].harness(&target("lib", "m")));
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
        let read = read_with(members, root, &|path| {
            *reads.lock().unwrap().entry(path.to_owned()).or_default() += 1;
            Ok(if path == root {
                format!("{inheriting}\n[workspace.lints.rust]\nunused = \"deny\"\n")
            } else {
                inheriting.to_owned()
            })
        })
        .unwrap();
        assert_eq!(read.len(), 65);
        assert!(
            read.values()
                .all(|member| member.lints == ["--deny=unused"])
        );
        let reads = reads.into_inner().unwrap();
        assert_eq!(reads.len(), 65);
        assert!(reads.values().all(|&count| count == 1), "{reads:?}");
    }
}
