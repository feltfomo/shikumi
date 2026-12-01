//! what the measured checkout builds: its flake's `shikumi` package and the toolchain package a
//! run builds with, the toolchain's builder among them, and the tree they're built from. it's the
//! one definition the bench refuses a mismatched `--shikumi` or `--toolchain` by, and the identity
//! every record of a measurement carries, so a row can't measure a binary or a builder the
//! checkout doesn't make.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use shikumi_contract::{Sha256, Text};

/// which of the checkout's toolchain packages a run builds with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolchain {
    /// `rust-toolchain`, what `shikumi build` builds with.
    Rust,
    /// `comparison-toolchain`, whose rustc is the bench's timer, for a per-unit comparison.
    Comparison,
}

impl Toolchain {
    fn package(self) -> &'static str {
        match self {
            Self::Rust => "rust-toolchain",
            Self::Comparison => "comparison-toolchain",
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
    /// what the checkout at `checkout` builds, with `toolchain`, building it where the store lacks
    /// it. the checkout is fetched as Git tracks it, never as a plain path.
    pub fn of(checkout: &Path, toolchain: Toolchain) -> Result<Self, String> {
        let checkout = checkout
            .canonicalize()
            .map_err(|e| format!("{}: {e}", checkout.display()))?;
        let system = format!("{}-linux", std::env::consts::ARCH);
        let flake = format!("git+file://{}", checkout.display());
        let output = std::process::Command::new("nix")
            .args(["build", "--no-link", "--print-out-paths"])
            .arg(format!("{flake}#packages.{system}.shikumi"))
            .arg(format!("{flake}#packages.{system}.{}", toolchain.package()))
            .output()
            .map_err(|e| format!("running nix build: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "building what {} builds: {}",
                checkout.display(),
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let paths: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        let [shikumi, toolchain] = paths.as_slice() else {
            return Err(format!("nix build gave {paths:?}, not two paths"));
        };
        let builder = std::fs::read_link(Path::new(toolchain).join("builder"))
            .map_err(|e| format!("{toolchain}/builder: {e}"))?;
        let diff = std::process::Command::new("git")
            .arg("-C")
            .arg(&checkout)
            .args(["diff", "HEAD"])
            .output()
            .map_err(|e| format!("running git diff: {e}"))?;
        let text = |value: String| Text::new(value).map_err(|e| e.to_string());
        Ok(Self {
            shikumi: text(shikumi.clone())?,
            toolchain: text(toolchain.clone())?,
            builder: text(builder.display().to_string())?,
            tree: Sha256::of(&diff.stdout),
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

/// the store path `path` is in, every link followed, such as `/nix/store/<hash>-shikumi` for its
/// `bin/shikumi`; none for a path outside the store.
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

    // a binary or toolchain that isn't the one the checkout builds is refused, naming both,
    // however it's reached; the ones it builds pass. the store's paths stand in for real ones by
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
