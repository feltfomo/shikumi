//! the units Cargo would build for `cargo test --no-run --workspace`, from its unit graph
//! (`--unit-graph -Z unstable-options`, Cargo 0.100.0 `src/compiler/unit_graph.rs`): each unit's
//! package, target, mode, profile, features and dependencies, with the host and target feature
//! sets and the dev-dependency rules Cargo's own resolver applies. Cargo is asked only to plan.
//!
//! the graph is an unstable Cargo output, read as a contract at version 1: any other version, or a
//! field missing, fails planning. a cargo that refuses `-Z` on its own is given RUSTC_BOOTSTRAP,
//! and nothing else is, see [`load`].

use std::path::Path;

use serde::Deserialize;
use shikumi_action::BOOTSTRAP;
use shikumi_derivation::StoreDir;

use crate::{RustError, Toolchain};

/// the only version of the graph this reads.
const VERSION: u32 = 1;

#[derive(Debug, Deserialize)]
pub(crate) struct UnitGraph {
    version: u32,
    pub(crate) units: Vec<GraphUnit>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GraphUnit {
    pub(crate) pkg_id: String,
    pub(crate) target: GraphTarget,
    pub(crate) profile: Profile,
    pub(crate) mode: Mode,
    pub(crate) features: Vec<String>,
    pub(crate) dependencies: Vec<GraphDep>,
}

/// what a unit does. Cargo has more modes than a test build plans; any other is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Mode {
    Build,
    Test,
    RunCustomBuild,
    /// rustdoc runs a crate's doctests; it isn't a compile Shikumi makes.
    Doctest,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GraphTarget {
    pub(crate) kind: Vec<TargetKind>,
    pub(crate) name: String,
    pub(crate) src_path: std::path::PathBuf,
    pub(crate) edition: String,
}

/// a target's kind as Cargo names it; one Cargo adds later is `Other`, and refused where it matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TargetKind {
    Lib,
    Rlib,
    ProcMacro,
    Bin,
    Test,
    CustomBuild,
    Example,
    Bench,
    #[serde(other)]
    Other,
}

/// the profile settings that reach rustc's command line in a dev build.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Profile {
    pub(crate) opt_level: String,
    /// a level or Cargo's name for one, as Cargo writes it.
    pub(crate) debuginfo: serde_json::Value,
    pub(crate) debug_assertions: bool,
    pub(crate) overflow_checks: bool,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GraphDep {
    pub(crate) index: usize,
    pub(crate) extern_crate_name: String,
}

impl GraphTarget {
    pub(crate) fn is(&self, kind: TargetKind) -> bool {
        self.kind.contains(&kind)
    }
}

/// the arguments that ask a cargo for the graph of the workspace at `manifest`.
fn args(manifest: &Path) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = [
        "test",
        "--no-run",
        "--workspace",
        "--locked",
        "--unit-graph",
        "-Z",
        "unstable-options",
        "--manifest-path",
    ]
    .iter()
    .map(Into::into)
    .collect();
    args.push(manifest.into());
    args
}

/// whether a planning cargo gets RUSTC_BOOTSTRAP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bootstrap {
    /// only if the cargo refuses `-Z` without it.
    IfRefused,
    /// always, as a cargo that refuses would; for the test that the cfg stays stable.
    #[cfg(test)]
    Always,
}

/// Cargo's unit graph for the workspace at `manifest`.
///
/// a cargo built for the stable channel refuses `-Z` unless it's given RUSTC_BOOTSTRAP=1. that
/// cargo then probes its rustc for the target's cfg, and a bootstrapped rustc reports cfg names a
/// stable one doesn't, against which Cargo would pick target-specific dependencies a stable build
/// never sees. so a bootstrapped cargo's rustc is the builder standing in for it, which runs the
/// real rustc without the variable: the probes see the stable cfg, and the variable reaches that
/// cargo process alone.
pub(crate) async fn load(
    toolchain: &Toolchain,
    dir: &StoreDir,
    manifest: &Path,
    bootstrap: Bootstrap,
) -> Result<UnitGraph, RustError> {
    let run = |bootstrapped: bool| {
        let mut command = tokio::process::Command::new(&toolchain.cargo);
        command
            .args(args(manifest))
            .stdin(std::process::Stdio::null())
            .env_remove(BOOTSTRAP);
        if bootstrapped {
            command
                .env(BOOTSTRAP, "1")
                .env("RUSTC", toolchain.builder_program(dir))
                .env(shikumi_rust_builder::AS_RUSTC, toolchain.rustc_program(dir));
        }
        async move {
            command.output().await.map_err(|source| RustError::Tool {
                tool: format!("{} test --unit-graph", toolchain.cargo.display()),
                detail: source.to_string(),
            })
        }
    };
    let mut output = match bootstrap {
        Bootstrap::IfRefused => run(false).await?,
        #[cfg(test)]
        Bootstrap::Always => run(true).await?,
    };
    // Cargo's words for `-Z` on a channel that doesn't allow it (Cargo 0.100.0
    // `src/context/mod.rs`, `nightly_features_allowed`).
    if !output.status.success()
        && String::from_utf8_lossy(&output.stderr).contains("only accepted on the nightly channel")
    {
        output = run(true).await?;
    }
    let cargo = cargo_version(&toolchain.cargo).await;
    if !output.status.success() {
        return Err(RustError::Tool {
            tool: format!("{cargo} test --unit-graph"),
            detail: String::from_utf8_lossy(&output.stderr)
                .trim_end()
                .to_owned(),
        });
    }
    let graph: UnitGraph =
        serde_json::from_slice(&output.stdout).map_err(|error| RustError::Tool {
            tool: format!("{cargo} test --unit-graph"),
            detail: format!("its unit graph didn't read as version {VERSION}: {error}"),
        })?;
    if graph.version != VERSION {
        return Err(RustError::Tool {
            tool: format!("{cargo} test --unit-graph"),
            detail: format!(
                "it gave a unit graph at version {}, and only version {VERSION} is read",
                graph.version
            ),
        });
    }
    Ok(graph)
}

/// what `cargo --version` says, for an error to name, or the program when even that fails.
async fn cargo_version(cargo: &Path) -> String {
    match tokio::process::Command::new(cargo)
        .arg("--version")
        .output()
        .await
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => cargo.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// the toolchain the flake links for tests.
    fn toolchain() -> Toolchain {
        let root = PathBuf::from(
            std::env::var_os("SHIKUMI_TEST_RUST_TOOLCHAIN")
                .expect("SHIKUMI_TEST_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`"),
        );
        let dir = StoreDir::default();
        let tool = |name: &str| {
            dir.parse(
                &std::fs::read_link(root.join(name))
                    .unwrap()
                    .to_string_lossy(),
            )
            .unwrap()
        };
        Toolchain {
            rustc: tool("rustc"),
            cc: tool("cc"),
            bintools: tool("bintools"),
            builder: tool("builder"),
            curl: tool("curl"),
            cacert: tool("cacert"),
            tar: tool("tar"),
            gzip: tool("gzip"),
            cargo: PathBuf::from("cargo"),
            system: shikumi_derivation::system(),
        }
    }

    /// a workspace whose package takes a dependency only where `ub_checks` is set, a cfg rustc
    /// reports only with RUSTC_BOOTSTRAP on.
    fn workspace(root: &Path) {
        for (path, text) in [
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"app\", \"extra\"]\n",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [target.'cfg(ub_checks)'.dependencies]\nextra = { path = \"../extra\" }\n",
            ),
            ("app/src/lib.rs", ""),
            (
                "extra/Cargo.toml",
                "[package]\nname = \"extra\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("extra/src/lib.rs", ""),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let locked = std::process::Command::new("cargo")
            .args(["generate-lockfile", "--offline"])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(locked.success());
    }

    /// whether app's library unit reads extra.
    fn takes_extra(graph: &UnitGraph) -> bool {
        graph.units.iter().any(|unit| {
            unit.target.name == "app"
                && unit.mode == Mode::Build
                && unit
                    .dependencies
                    .iter()
                    .any(|dep| dep.extern_crate_name == "extra")
        })
    }

    // a planning cargo given RUSTC_BOOTSTRAP sees its rustc through the builder, which drops the
    // variable, so it resolves target-specific dependencies against the cfg a stable build sees.
    // the control is the same cargo with the variable reaching its rustc, which takes the
    // dependency a stable build never would.
    #[test]
    fn a_bootstrapped_plan_resolves_against_the_stable_cfg() {
        let directory = tempfile::tempdir().unwrap();
        workspace(directory.path());
        let manifest = directory.path().join("Cargo.toml");
        let toolchain = toolchain();
        let dir = StoreDir::default();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let planned = runtime
            .block_on(load(&toolchain, &dir, &manifest, Bootstrap::Always))
            .unwrap();
        assert!(
            !takes_extra(&planned),
            "the bootstrapped plan took a dependency only an unstable cfg selects"
        );
        let control = std::process::Command::new("cargo")
            .args(args(&manifest))
            .env(BOOTSTRAP, "1")
            .env("RUSTC", toolchain.rustc_program(&dir))
            .output()
            .unwrap();
        assert!(control.status.success());
        let control: UnitGraph = serde_json::from_slice(&control.stdout).unwrap();
        assert!(
            takes_extra(&control),
            "the control didn't take the dependency, so this test can't tell the cfg apart"
        );
    }
}
