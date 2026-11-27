//! rust-project.json, rust-analyzer's project model for a build it doesn't run itself (its format
//! is rust-analyzer's, read at its 2026-11-09 tag in `crates/project-model/src/project_json.rs`).
//! each library is a crate, and each workspace member's binaries too: a package read from disk has
//! its crate roots in its files on disk, so the editor and the analysis agree on them, and a
//! build that changed its source needn't have put the source in the store; a registry crate's
//! root is its unpacked crate in the store. what a build script gave, its `OUT_DIR`, cfgs and
//! variables, and each proc macro's library come from a finished build's outputs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use shikumi_derivation::StorePath;
use shikumi_engine::Plan;
use shikumi_rust_builder::{DIRECTIVES, Directive, OUT_DIR};

use crate::RustError;
use crate::plan::{PkgSource, RustPlan};

/// the project model for `plan`, given each unit's output, in plan order, the sysroot and its
/// library's sources, which rust-analyzer reads `std` from, the path the model names each output
/// at, which for one in Shikumi's cache is its stable name, and how to read a file a build script
/// run recorded, at that path.
pub fn rust_project(
    plan: &RustPlan,
    outputs: &[StorePath],
    (sysroot, sysroot_src): (&Path, &Path),
    named: impl Fn(&StorePath) -> String,
    read: impl Fn(&Path) -> std::io::Result<String>,
) -> Result<Value, RustError> {
    let mut crates = Vec::with_capacity(plan.crates.len());
    for krate in &plan.crates {
        let pkg = &plan.packages[krate.pkg];
        let root = match &pkg.source {
            PkgSource::Store { .. } => pkg.disk.to_string_lossy().into_owned(),
            PkgSource::Unit(unit) => named(&outputs[*unit]),
        };
        let mut cfg: Vec<String> = krate
            .features
            .iter()
            .map(|f| format!("feature=\"{f}\""))
            .collect();
        let mut env: serde_json::Map<String, Value> = pkg
            .env
            .iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect();
        env.insert("CARGO_MANIFEST_DIR".to_owned(), Value::String(root.clone()));
        let mut include = vec![Value::String(root.clone())];
        if let Some(run) = krate.run {
            let at = named(&outputs[run]);
            let file = Path::new(&at).join(DIRECTIVES);
            let text = read(&file).map_err(RustError::io(&file))?;
            let directives = shikumi_rust_builder::read(&text, &at)
                .map_err(|e| RustError::Store(e.to_string()))?;
            for directive in directives {
                match directive {
                    Directive::Cfg(value) => cfg.push(value),
                    Directive::Env(name, value) => {
                        env.insert(name, Value::String(value));
                    }
                    _ => {}
                }
            }
            let out_dir = format!("{at}/{OUT_DIR}");
            env.insert("OUT_DIR".to_owned(), Value::String(out_dir.clone()));
            include.push(Value::String(out_dir));
        }
        let deps: Vec<Value> = krate
            .deps
            .iter()
            .map(|(index, name)| json!({ "crate": index, "name": name }))
            .collect();
        let mut entry = json!({
            "display_name": krate.target.crate_name,
            "root_module": format!("{root}/{}", krate.target.root),
            "edition": krate.target.edition,
            "version": pkg.version,
            "deps": deps,
            "cfg": cfg,
            "env": env,
            "is_workspace_member": pkg.member,
            "source": { "include_dirs": include, "exclude_dirs": [] },
        });
        if let Some(unit) = krate.proc_macro {
            entry["is_proc_macro"] = Value::Bool(true);
            entry["proc_macro_dylib_path"] = Value::String(format!(
                "{}/{}",
                named(&outputs[unit]),
                crate::plan::proc_macro_file(&krate.target.crate_name)
            ));
        }
        crates.push(entry);
    }
    Ok(json!({
        "sysroot": sysroot,
        "sysroot_src": sysroot_src,
        "crates": crates,
    }))
}

/// where the project model names each proc macro whose copy, at `copies`, is on a filesystem that
/// `runs` says runs no programs: a directory under the worktree's `.shikumi/proc-macros/`, one per
/// unit, holding a copy of its dylib taken from its stable name in `names`, since an editor loads
/// the dylib as code. each copy is said by name in the warnings, beside any that couldn't be made,
/// whose proc macro the model names at its stable name.
pub fn place_proc_macros(
    plan: &RustPlan,
    outputs: &[StorePath],
    (names, copies): (&BTreeMap<StorePath, PathBuf>, &BTreeMap<StorePath, PathBuf>),
    runs: impl Fn(&Path) -> bool,
) -> (BTreeMap<StorePath, PathBuf>, Vec<String>) {
    let (mut placed, mut warnings) = (BTreeMap::new(), Vec::new());
    for krate in &plan.crates {
        let Some(unit) = krate.proc_macro else {
            continue;
        };
        let output = &outputs[unit];
        let (Some(named), Some(copy)) = (names.get(output), copies.get(output)) else {
            continue;
        };
        if runs(copy) {
            continue;
        }
        let file = crate::plan::proc_macro_file(&krate.target.crate_name);
        let dir = shikumi_outputs::worktree_dir(plan.root())
            .join("proc-macros")
            .join(&plan.units()[unit].name);
        let at = dir.join(&file);
        match std::fs::create_dir_all(&dir)
            .and_then(|()| crate::build::install(&named.join(&file), &at, false))
        {
            Ok(_) => {
                warnings.push(crate::build::copied(&at));
                placed.insert(output.clone(), dir);
            }
            Err(error) => warnings.push(format!(
                "{}'s proc macro isn't at {}, only at its stable name: {error}",
                plan.units()[unit].name,
                at.display()
            )),
        }
    }
    (placed, warnings)
}
