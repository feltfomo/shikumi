//! what the measured checkout builds, the one definition the bench refuses a mismatched
//! `--shikumi` or `--toolchain` by. it's also the identity every record of a measurement carries,
//! so a row can't measure a binary or a builder the checkout doesn't make.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::{Sha256, Text};

/// which of the checkout's toolchain packages a run builds with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolchain {
    /// any of the flake's Rust toolchains: `rust-toolchain`, the default `shikumi build` builds
    /// with, or a release's own, `rust-toolchain-<version>`.
    Rust,
    /// `comparison-toolchain`, whose rustc is the bench's timer, for a per-unit comparison.
    Comparison,
}

impl Toolchain {
    /// whether the flake's package `name` is one of this kind's.
    fn names(self, name: &str) -> bool {
        match self {
            Self::Rust => name
                .strip_prefix("rust-toolchain")
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('-')),
            Self::Comparison => name == "comparison-toolchain",
        }
    }
}

/// the store paths a checkout builds, and the tree they're built from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Built {
    /// the flake's `shikumi` package.
    pub shikumi: Text,
    /// the flake's toolchain package the run builds with.
    pub toolchain: Text,
    /// the builder the toolchain links, which every Rust unit runs.
    pub builder: Text,
    /// the digest of `git diff` from the checkout's commit, empty when it's clean.
    pub tree: Sha256,
}

impl Built {
    /// what the checkout at `checkout` builds, with whichever of its `toolchain` packages is
    /// `given`, building `shikumi` where the store lacks it. a `given` that's none of them is
    /// refused, naming each. the checkout is fetched as Git tracks it, never as a plain path.
    ///
    /// Nix evaluates a flake on one core, and again for each command, so the build goes on beside
    /// the toolchains' lookup, which needs nothing of it.
    pub fn of(checkout: &Path, toolchain: Toolchain, given: &Path) -> Result<Self, String> {
        let checkout = checkout
            .canonicalize()
            .map_err(|e| format!("{}: {e}", checkout.display()))?;
        let system = format!("{}-linux", std::env::consts::ARCH);
        let flake = format!("git+file://{}", checkout.display());
        let packages = format!("{flake}#packages.{system}");
        let (shikumi, given) = shikumi_parallel::thread::beside(|scope| {
            let building = scope
                .start("build-checkout", || {
                    nix_build(&format!("{packages}.shikumi"))
                })
                .map_err(|e| format!("starting a thread: {e}"))?;
            let given = offered_as(&packages, toolchain, given);
            let shikumi = building.join().expect("running nix doesn't panic");
            Ok::<_, String>((shikumi?, given?))
        })?;
        let builder = std::fs::read_link(given.join("builder"))
            .map_err(|e| format!("{}/builder: {e}", given.display()))?;
        let diff = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["diff", "HEAD"])
            .output()
            .map_err(|e| format!("running git diff: {e}"))?;
        let text = |value: String| Text::new(value).map_err(|e| e.to_string());
        Ok(Self {
            shikumi: text(shikumi)?,
            toolchain: text(given.display().to_string())?,
            builder: text(builder.display().to_string())?,
            tree: Sha256::of(&diff.stdout),
        })
    }

    /// [`Built::of`] each of `checkouts`, a checkout with the toolchain given for it, side by side
    /// and in their order.
    pub fn each(checkouts: &[(&Path, &Path)], toolchain: Toolchain) -> Result<Vec<Self>, String> {
        shikumi_parallel::thread::beside(|scope| {
            let started = checkouts
                .iter()
                .map(|&(checkout, given)| {
                    scope.start("checkout", move || Self::of(checkout, toolchain, given))
                })
                .collect::<std::io::Result<Vec<_>>>()
                .map_err(|e| format!("starting a thread: {e}"))?;
            started
                .into_iter()
                .map(|one| one.join().expect("reading a checkout doesn't panic"))
                .collect()
        })
    }

    /// the name a verdict gives the candidate this is: its package's and its toolchain's store
    /// hashes, which differ whenever either does.
    pub fn name(&self) -> String {
        let hash = |path: &str| {
            Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.get(..8))
                .unwrap_or(path)
                .to_owned()
        };
        format!(
            "{}+{}",
            hash(self.shikumi.as_str()),
            hash(self.toolchain.as_str())
        )
    }

    /// refuses a `shikumi` binary or a `toolchain` the checkout doesn't build, naming both paths.
    pub fn check(&self, shikumi: &Path, toolchain: &Path) -> Result<(), String> {
        let built_shikumi = Path::new(self.shikumi.as_str());
        if store_path(shikumi).as_deref() != Some(built_shikumi) {
            return Err(format!(
                "--shikumi {} isn't the shikumi the checkout builds, {}",
                shikumi.display(),
                built_shikumi.join("bin/shikumi").display()
            ));
        }
        let built_toolchain = Path::new(self.toolchain.as_str());
        if store_path(toolchain).as_deref() != Some(built_toolchain) {
            return Err(format!(
                "--toolchain {} isn't the toolchain the checkout builds, {}",
                toolchain.display(),
                built_toolchain.display()
            ));
        }
        Ok(())
    }
}

/// the store path `given` is, once it's shown to be one of the `toolchain` packages in `packages`.
fn offered_as(packages: &str, toolchain: Toolchain, given: &Path) -> Result<PathBuf, String> {
    let names: Vec<String> = serde_json::from_slice(&nix_eval(packages, "builtins.attrNames")?)
        .map_err(|e| format!("reading {packages}'s names: {e}"))?;
    let names: Vec<String> = names
        .into_iter()
        .filter(|name| toolchain.names(name))
        .collect();
    // a package name is a Nix attribute name, so its JSON string is a Nix string too.
    let listed: Vec<String> = names
        .iter()
        .map(|name| serde_json::to_string(name).expect("a name always serializes"))
        .collect();
    let paths: Vec<String> = serde_json::from_slice(&nix_eval(
        packages,
        &format!(
            "packages: map (name: packages.${{name}}.outPath) [ {} ]",
            listed.join(" ")
        ),
    )?)
    .map_err(|e| format!("reading {packages}'s toolchains: {e}"))?;
    let offered: Vec<(String, PathBuf)> = names
        .into_iter()
        .zip(paths.into_iter().map(PathBuf::from))
        .collect();
    let at = store_path(given);
    pick(&offered, at.as_deref(), given)?;
    Ok(at.expect("a path that was picked is in the store"))
}

/// builds `installable` and gives its one store path.
fn nix_build(installable: &str) -> Result<String, String> {
    let output = std::process::Command::new("nix")
        .args(["build", "--no-link", "--print-out-paths", installable])
        .output()
        .map_err(|e| format!("running nix build: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "building {installable}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let printed = String::from_utf8_lossy(&output.stdout);
    let paths: Vec<&str> = printed.lines().collect();
    match paths.as_slice() {
        [path] => Ok((*path).to_owned()),
        _ => Err(format!("nix build gave {paths:?}, not one path")),
    }
}

/// `nix eval --json` of `installable` with `apply` applied to it, its output as printed. it's
/// read-only, since otherwise Nix writes every derivation behind a path it's asked for to the
/// store, one after another through one daemon connection.
fn nix_eval(installable: &str, apply: &str) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("nix")
        .args([
            "eval",
            "--read-only",
            "--json",
            installable,
            "--apply",
            apply,
        ])
        .output()
        .map_err(|e| format!("running nix eval: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "evaluating {installable}: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output.stdout)
}

/// the name of the package among `offered`, each a name and its store path, whose path is
/// `given`'s store path, `at`. refused, naming every offered path, when none is.
fn pick<'a>(
    offered: &'a [(String, PathBuf)],
    at: Option<&Path>,
    given: &Path,
) -> Result<&'a str, String> {
    offered
        .iter()
        .find(|(_, path)| Some(path.as_path()) == at)
        .map(|(name, _)| name.as_str())
        .ok_or_else(|| {
            let built: Vec<String> = offered
                .iter()
                .map(|(name, path)| format!("{name} {}", path.display()))
                .collect();
            format!(
                "--toolchain {} isn't a toolchain the checkout builds: {}",
                given.display(),
                built.join(", ")
            )
        })
}

/// the store path `path` is in, every link followed, such as `/nix/store/<hash>-shikumi` for its
/// `bin/shikumi`. none for a path outside the store.
fn store_path(path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    let mut parts = path.components();
    let (root, nix, store, name) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let store_dir = PathBuf::from_iter([root, nix, store]);
    (store_dir == Path::new("/nix/store")).then(|| store_dir.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built(shikumi: &Path, toolchain: &Path) -> Built {
        Built {
            shikumi: Text::new(shikumi.display().to_string()).unwrap(),
            toolchain: Text::new(toolchain.display().to_string()).unwrap(),
            builder: Text::new("/nix/store/b-shikumi-rust-builder").unwrap(),
            tree: Sha256::of(b""),
        }
    }

    // a run measures with any release's toolchain the checkout builds, not only its default, and
    // a toolchain it doesn't build is refused naming each one it does.
    #[test]
    fn any_rust_toolchain_the_checkout_builds_is_taken_and_no_other() {
        let packages = [
            "comparison-toolchain",
            "rust-toolchain",
            "rust-toolchain-1_100",
            "rust-toolchain-1_99",
            "rust-toolchainish",
            "shikumi",
        ];
        let offered: Vec<(String, PathBuf)> = packages
            .iter()
            .filter(|name| Toolchain::Rust.names(name))
            .map(|name| {
                (
                    (*name).to_owned(),
                    PathBuf::from(format!("/nix/store/{name}")),
                )
            })
            .collect();
        let names: Vec<&str> = offered.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "rust-toolchain",
                "rust-toolchain-1_100",
                "rust-toolchain-1_99"
            ]
        );
        let given = Path::new("/nix/store/rust-toolchain-1_100");
        assert_eq!(
            pick(&offered, Some(given), given).unwrap(),
            "rust-toolchain-1_100"
        );
        let other = Path::new("/nix/store/other");
        let refused = pick(&offered, Some(other), other).unwrap_err();
        for (_, path) in &offered {
            assert!(refused.contains(&path.display().to_string()), "{refused}");
        }
        assert!(pick(&offered, None, other).is_err());
        assert!(Toolchain::Comparison.names("comparison-toolchain"));
        assert!(!Toolchain::Comparison.names("rust-toolchain"));
    }

    // a binary or toolchain that isn't the one the checkout builds is refused, naming both,
    // however it's reached. the ones it builds pass. the store's paths stand in for real ones by
    // being whatever the test's store directory holds.
    #[test]
    fn a_toolchain_or_binary_the_checkout_doesn_t_build_is_refused() {
        let store = Path::new("/nix/store");
        let mut found = std::fs::read_dir(store).unwrap().filter_map(|entry| {
            let path = entry.ok()?.path();
            path.is_dir().then_some(path)
        });
        let (ours, theirs) = (found.next().unwrap(), found.next().unwrap());
        let checked = built(&ours, &ours);
        checked.check(&ours, &ours).unwrap();
        let refused = checked.check(&ours, &theirs).unwrap_err();
        assert!(
            refused.contains(&theirs.display().to_string())
                && refused.contains(&ours.display().to_string()),
            "{refused}"
        );
        let refused = checked.check(&theirs, &ours).unwrap_err();
        assert!(refused.contains("isn't the shikumi"), "{refused}");
        let outside = tempfile::tempdir().unwrap();
        assert!(
            checked.check(outside.path(), &ours).is_err(),
            "a binary outside the store passed"
        );
    }
}
