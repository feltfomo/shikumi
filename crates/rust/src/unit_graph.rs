//! the units Cargo would build for a selection's command, such as `cargo build --workspace`, from
//! its unit graph (`--unit-graph -Z unstable-options`, Cargo 1.99.0 and 1.100.0
//! `src/compiler/unit_graph.rs`): each unit's package, target, mode, profile, features and
//! dependencies, with the host and target feature sets and the dev-dependency rules Cargo's own
//! resolver applies. Cargo is asked only to plan.
//!
//! the graph is an unstable Cargo output, read as a contract at version 1: any other version, or a
//! field missing, fails planning.

use std::path::Path;

use serde::Deserialize;
use shikumi_action::BOOTSTRAP;
use shikumi_derivation::StoreDir;

use crate::ask::Caller;
use crate::{RustError, Selection, Toolchain};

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
    /// a bench target compiled with the test harness, as `--all-targets` builds one.
    Bench,
    RunCustomBuild,
    /// rustdoc runs a crate's doctests; it isn't a compile Shikumi makes.
    Doctest,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
pub(crate) struct GraphTarget {
    pub(crate) kind: Vec<TargetKind>,
    /// what rustc makes of it, `bin` for an executable: an example's kind is `example` whether it's
    /// an executable or a library (Cargo 1.99.0's and 1.100.0's `TargetKind` `Serialize`,
    /// src/workspace/manifest.rs).
    pub(crate) crate_types: Vec<String>,
    pub(crate) name: String,
    pub(crate) src_path: std::path::PathBuf,
    pub(crate) edition: String,
}

/// a target's kind as Cargo names it; one Cargo adds later is `Other`, and refused where it
/// matters.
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

/// a unit's profile, every setting Cargo 1.99.0 and 1.100.0 write of it (`Profile` in
/// src/workspace/profiles.rs, the same fields at both) but its name and `incremental`: those a
/// unit's command line takes, and those it doesn't, which [`Profile::unapplied`] names where they
/// aren't Cargo's default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Profile {
    pub(crate) opt_level: String,
    /// a level or Cargo's name for one, as Cargo writes it.
    pub(crate) debuginfo: serde_json::Value,
    pub(crate) debug_assertions: bool,
    pub(crate) overflow_checks: bool,
    /// none for rustc's default.
    pub(crate) codegen_units: Option<u32>,
    /// `"false"`, `"true"`, `"off"` or a named setting.
    lto: String,
    panic: Panic,
    rpath: bool,
    strip: Strip,
    split_debuginfo: Option<String>,
    codegen_backend: Option<String>,
    // `incremental` isn't read: a package's family decides whether its compiles keep an
    // incremental session, which changes how rustc caches a crate, not the program it builds.
    /// the unstable settings, which Cargo writes only when a profile sets them.
    #[serde(default)]
    rustflags: Option<serde_json::Value>,
    #[serde(default)]
    trim_paths: TrimPaths,
    #[serde(default)]
    hint_mostly_unused: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Panic {
    Unwind,
    Abort,
    ImmediateAbort,
}

/// a strip setting: one a profile set, or Cargo's default, which it may resolve itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Strip {
    Resolved(StripInner),
    Deferred(StripInner),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
enum StripInner {
    None,
    Named(String),
}

impl Profile {
    /// each setting this profile has that a unit's command line doesn't take, as `key = value` in
    /// the manifest's spelling: any but Cargo's default, which gives rustc no flag. on a host whose
    /// triple names Apple, Cargo 1.99.0 and 1.100.0 default `split-debuginfo` to `"unpacked"` where
    /// debug info is on (`get_profile` in src/workspace/profiles.rs), so that value is its default
    /// there.
    pub(crate) fn unapplied(&self, host: &str) -> Vec<String> {
        let mut unapplied = Vec::new();
        if self.lto != "false" {
            unapplied.push(format!("lto = \"{}\"", self.lto));
        }
        match self.panic {
            Panic::Unwind => {}
            Panic::Abort => unapplied.push("panic = \"abort\"".to_owned()),
            Panic::ImmediateAbort => unapplied.push("panic = \"immediate-abort\"".to_owned()),
        }
        if self.rpath {
            unapplied.push("rpath = true".to_owned());
        }
        if let Strip::Resolved(StripInner::Named(named))
        | Strip::Deferred(StripInner::Named(named)) = &self.strip
        {
            unapplied.push(format!("strip = \"{named}\""));
        }
        let debug_info = !matches!(&self.debuginfo, serde_json::Value::Number(level) if level.as_u64() == Some(0));
        match self.split_debuginfo.as_deref() {
            None => {}
            Some("unpacked") if host.contains("-apple-") && debug_info => {}
            Some(split) => unapplied.push(format!("split-debuginfo = \"{split}\"")),
        }
        if let Some(backend) = &self.codegen_backend {
            unapplied.push(format!("codegen-backend = \"{backend}\""));
        }
        if let Some(flags) = &self.rustflags {
            unapplied.push(format!("rustflags = {flags}"));
        }
        if let TrimPaths::Set(trim) = &self.trim_paths {
            unapplied.push(format!("trim-paths = {trim}"));
        }
        if let Some(hint) = self.hint_mostly_unused {
            unapplied.push(format!("hint-mostly-unused = {hint}"));
        }
        unapplied
    }

    /// what Cargo tells a build script it runs of the unit's trimming, for the trimming a plan
    /// takes, none: Cargo 1.99.0 says the scope only where the profile names trimming, and
    /// 1.100.0 says the scope and an empty remap for every unit (`build_work` in
    /// src/compiler/custom_build.rs, and `TomlTrimPaths`'s display, at each).
    pub(crate) fn trim_paths_env(&self) -> Vec<(&'static str, &'static str)> {
        match &self.trim_paths {
            TrimPaths::Unset | TrimPaths::Set(_) => Vec::new(),
            TrimPaths::Listed => vec![("CARGO_TRIM_PATHS_SCOPE", "none")],
            TrimPaths::Named => vec![
                ("CARGO_TRIM_PATHS_SCOPE", "none"),
                ("CARGO_TRIM_PATHS_REMAP", ""),
            ],
        }
    }
}

/// a unit's trimming as Cargo writes it in the unit graph: Cargo 1.99.0 writes it only where a
/// profile sets it, `[]` for none, and 1.100.0 writes it for every unit, `"none"` by default
/// (`TomlTrimPaths`, crates/cargo-util-schemas/src/manifest/mod.rs, at each).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(from = "Option<serde_json::Value>")]
enum TrimPaths {
    /// not written.
    #[default]
    Unset,
    /// none, as 1.99.0 writes it: `[]`.
    Listed,
    /// none, as 1.100.0 writes it: `"none"`.
    Named,
    /// any trimming, which a plan doesn't apply.
    Set(serde_json::Value),
}

impl From<Option<serde_json::Value>> for TrimPaths {
    fn from(value: Option<serde_json::Value>) -> Self {
        match value {
            None | Some(serde_json::Value::Null) => Self::Unset,
            Some(serde_json::Value::Array(values)) if values.is_empty() => Self::Listed,
            Some(serde_json::Value::String(value)) if value == "none" => Self::Named,
            Some(value) => Self::Set(value),
        }
    }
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

    pub(crate) fn crate_name(&self) -> String {
        crate_name(&self.name)
    }
}

/// the name rustc gives the crate of a target Cargo names `target`, which its id is computed
/// from, its dependents name it by and its file is named for: each `-` as `_`.
pub(crate) fn crate_name(target: &str) -> String {
    target.replace('-', "_")
}

/// the arguments that ask a cargo for the graph of the selection's targets in the workspace at
/// `manifest`: the selection's own Cargo command, asked for its graph instead of a build.
fn args(manifest: &Path, selection: Selection) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = selection
        .cargo()
        .iter()
        .chain(&[
            "--workspace",
            "--locked",
            "--unit-graph",
            "-Z",
            "unstable-options",
            "--manifest-path",
        ])
        .map(Into::into)
        .collect();
    args.push(manifest.into());
    args
}

/// how an error names the planning cargo's command for `selection`.
fn command(cargo: impl std::fmt::Display, selection: Selection) -> String {
    format!("{cargo} {} --unit-graph", selection.cargo().join(" "))
}

/// Cargo's unit graph for the workspace at `manifest`, as it printed it, for [`parse`].
///
/// the planning cargo always gets RUSTC_BOOTSTRAP, since a cargo released on the stable or beta
/// channel refuses `-Z` without it, as it starts (Cargo 1.99.0 and 1.100.0,
/// `src/workspace/features.rs`, `CliUnstable::parse`). a bootstrapped rustc reports cfg names a
/// stable one doesn't, which would change the target-specific dependencies Cargo picks, so that
/// cargo's rustc is the builder, which runs the real rustc without the variable.
pub(crate) async fn run(
    toolchain: &Toolchain,
    dir: &StoreDir,
    manifest: &Path,
    selection: Selection,
    caller: &Caller,
) -> Result<Vec<u8>, RustError> {
    let mut cargo = caller.command(&toolchain.cargo);
    cargo
        .args(args(manifest, selection))
        .env(BOOTSTRAP, "1")
        .env("RUSTC", toolchain.builder_program(dir))
        .env(shikumi_rust_builder::AS_RUSTC, toolchain.rustc_program(dir));
    let output = shikumi_parallel::process::output(cargo)
        .await
        .map_err(|source| RustError::Tool {
            tool: command(toolchain.cargo.display(), selection),
            detail: source.to_string(),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr)
            .trim_end()
            .to_owned();
        return Err(failed(toolchain, selection, stderr).await);
    }
    Ok(output.stdout)
}

/// the error a planning cargo's failure gives, naming that cargo by its version. the version is
/// asked only here, so a build that plans pays no process for it.
pub(crate) async fn failed(
    toolchain: &Toolchain,
    selection: Selection,
    detail: String,
) -> RustError {
    RustError::Tool {
        tool: command(cargo_version(&toolchain.cargo).await, selection),
        detail,
    }
}

/// the graph a cargo printed, or why it doesn't read.
pub(crate) fn parse(printed: &[u8]) -> Result<UnitGraph, String> {
    let graph: UnitGraph = serde_json::from_slice(printed)
        .map_err(|error| format!("its unit graph didn't read as version {VERSION}: {error}"))?;
    if graph.version != VERSION {
        return Err(format!(
            "it gave a unit graph at version {}, and only version {VERSION} is read",
            graph.version
        ));
    }
    Ok(graph)
}

/// what `cargo --version` says, for an error to name, or the program when even that fails.
async fn cargo_version(cargo: &Path) -> String {
    let mut version = shikumi_descriptors::command(cargo);
    version.arg("--version");
    match shikumi_parallel::process::output(version).await {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => cargo.display().to_string(),
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    /// the toolchain the flake links, which the dev shell names.
    fn toolchain() -> Toolchain {
        let root = std::env::var_os(crate::TOOLCHAIN_VARIABLE)
            .expect("SHIKUMI_RUST_TOOLCHAIN isn't set; run the tests in `nix develop`");
        Toolchain::from_links(std::path::Path::new(&root), &StoreDir::default()).unwrap()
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
            .block_on(run(
                &toolchain,
                &dir,
                &manifest,
                Selection::Tests,
                &Caller::current().unwrap(),
            ))
            .unwrap();
        let planned = parse(&planned).unwrap();
        assert!(
            !takes_extra(&planned),
            "the bootstrapped plan took a dependency only an unstable cfg selects"
        );
        let control = std::process::Command::new("cargo")
            .args(args(&manifest, Selection::Tests))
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

    /// a dev profile as Cargo 1.99.0 writes it, which 1.100.0 writes with `trim_paths` too, with
    /// `changed` over its defaults.
    fn profile(changed: serde_json::Value) -> Profile {
        let mut profile = serde_json::json!({
            "name": "dev", "opt_level": "0", "lto": "false", "codegen_backend": null,
            "codegen_units": null, "debuginfo": 2, "split_debuginfo": null,
            "debug_assertions": true, "overflow_checks": true, "rpath": false,
            "incremental": true, "panic": "unwind", "strip": {"deferred": "None"},
        });
        for (key, value) in changed.as_object().unwrap() {
            profile[key] = value.clone();
        }
        serde_json::from_value(profile).unwrap()
    }

    // a build script sees what Cargo tells it of an untrimmed unit, which each version says
    // differently.
    #[test]
    fn a_build_script_is_told_of_trimming_as_each_cargo_tells_it() {
        assert!(profile(serde_json::json!({})).trim_paths_env().is_empty());
        assert_eq!(
            profile(serde_json::json!({ "trim_paths": [] })).trim_paths_env(),
            [("CARGO_TRIM_PATHS_SCOPE", "none")]
        );
        assert_eq!(
            profile(serde_json::json!({ "trim_paths": "none" })).trim_paths_env(),
            [
                ("CARGO_TRIM_PATHS_SCOPE", "none"),
                ("CARGO_TRIM_PATHS_REMAP", "")
            ]
        );
    }

    // Cargo's defaults give rustc no flag, so they're applied; every other value of a setting a
    // unit's command line doesn't take is named. `split-debuginfo = "unpacked"` is Cargo's own
    // default on an Apple host where debug info is on, and only there.
    #[test]
    fn only_cargo_s_default_of_a_setting_a_unit_doesn_t_take_is_applied() {
        let linux = "x86_64-unknown-linux-gnu";
        let apple = "aarch64-apple-darwin";
        assert!(profile(serde_json::json!({})).unapplied(linux).is_empty());
        // Cargo 1.100.0 writes `"none"` for every unit, and 1.99.0 writes `[]`.
        for untrimmed in [serde_json::json!("none"), serde_json::json!([])] {
            let untrimmed = serde_json::json!({ "trim_paths": untrimmed });
            assert!(profile(untrimmed).unapplied(linux).is_empty());
        }
        let resolved_none = serde_json::json!({"strip": {"resolved": "None"}});
        assert!(profile(resolved_none).unapplied(linux).is_empty());
        let unpacked = serde_json::json!({"split_debuginfo": "unpacked"});
        assert!(profile(unpacked.clone()).unapplied(apple).is_empty());
        assert_eq!(
            profile(unpacked).unapplied(linux),
            ["split-debuginfo = \"unpacked\""]
        );
        let undebugged = serde_json::json!({"split_debuginfo": "unpacked", "debuginfo": 0});
        assert_eq!(
            profile(undebugged).unapplied(apple),
            ["split-debuginfo = \"unpacked\""]
        );
        let everything = serde_json::json!({
            "lto": "thin", "panic": "abort", "rpath": true,
            "strip": {"resolved": {"Named": "symbols"}}, "split_debuginfo": "packed",
            "codegen_backend": "cranelift", "rustflags": ["-Zx"], "trim_paths": "all",
            "hint_mostly_unused": true,
        });
        assert_eq!(
            profile(everything).unapplied(linux),
            [
                "lto = \"thin\"",
                "panic = \"abort\"",
                "rpath = true",
                "strip = \"symbols\"",
                "split-debuginfo = \"packed\"",
                "codegen-backend = \"cranelift\"",
                "rustflags = [\"-Zx\"]",
                "trim-paths = \"all\"",
                "hint-mostly-unused = true",
            ]
        );
    }

    // a plan that fails names the command it ran, which is the selection's own.
    #[test]
    fn a_failed_plan_names_the_selection_s_command() {
        let directory = tempfile::tempdir().unwrap();
        let manifest = directory.path().join("Cargo.toml");
        std::fs::write(&manifest, "not a manifest").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let toolchain = toolchain();
        for (selection, named) in [
            (Selection::Default, " build --unit-graph: "),
            (Selection::Tests, " test --no-run --unit-graph: "),
            (Selection::AllTargets, " build --all-targets --unit-graph: "),
        ] {
            let failed = runtime
                .block_on(run(
                    &toolchain,
                    &StoreDir::default(),
                    &manifest,
                    selection,
                    &Caller::current().unwrap(),
                ))
                .expect_err("a manifest that doesn't parse planned")
                .to_string();
            assert!(failed.contains(named), "{selection:?} failed as {failed}");
        }
    }
}
