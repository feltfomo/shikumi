//! the workspace's packages as `cargo metadata --format-version 1` gives them
//! (Cargo 0.100.0 `src/ops/cargo_metadata.rs`): what each package is, where it is and what it
//! declares. which units build, and with which features, is the unit graph's, in `unit_graph`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::RustError;

/// Cargo's output, as far as the backend reads it. this is Cargo's contract, not Shikumi's, so
/// fields it adds are ignored rather than refused.
#[derive(Debug, Deserialize)]
pub(crate) struct Metadata {
    pub(crate) packages: Vec<Package>,
    pub(crate) workspace_members: Vec<String>,
    pub(crate) workspace_root: PathBuf,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Package {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) version: String,
    pub(crate) source: Option<String>,
    pub(crate) manifest_path: PathBuf,
    pub(crate) links: Option<String>,
    #[serde(default)]
    pub(crate) features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) authors: Vec<String>,
    pub(crate) description: Option<String>,
    pub(crate) homepage: Option<String>,
    pub(crate) repository: Option<String>,
    pub(crate) license: Option<String>,
    pub(crate) license_file: Option<String>,
    pub(crate) rust_version: Option<String>,
    pub(crate) readme: Option<String>,
    /// every target of the package's, its build script among them, whichever a build selects.
    pub(crate) targets: Vec<Target>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Target {
    /// the target's crate root.
    pub(crate) src_path: PathBuf,
}

/// asks `cargo` about the workspace at `manifest`'s packages, with the lockfile as it is: a
/// lockfile Cargo would have to change is refused rather than rewritten.
pub(crate) async fn load(cargo: &Path, manifest: &Path) -> Result<Metadata, RustError> {
    let output = tokio::process::Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--locked"])
        .arg("--manifest-path")
        .arg(manifest)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|source| RustError::Tool {
            tool: format!("{} metadata", cargo.display()),
            detail: source.to_string(),
        })?;
    if !output.status.success() {
        return Err(RustError::Tool {
            tool: format!("{} metadata", cargo.display()),
            detail: String::from_utf8_lossy(&output.stderr)
                .trim_end()
                .to_owned(),
        });
    }
    serde_json::from_slice(&output.stdout).map_err(|error| RustError::Tool {
        tool: "cargo metadata".to_owned(),
        detail: format!("its output didn't read: {error}"),
    })
}
