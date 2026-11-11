//! rust-project.json, rust-analyzer's project model for a build it doesn't run itself (its format
//! is rust-analyzer's, read at its 2026-11-09 tag in `crates/project-model/src/project_json.rs`).
//! each library is a crate, and each workspace member's binaries too: a member's crate roots are its
//! files on disk, so the editor and the analysis agree on them, and every other crate's root is its
//! source in the store. what a build script gave, its `OUT_DIR`, cfgs and variables, and each proc
//! macro's library come from a finished build's outputs.

use std::path::Path;

use serde_json::{Value, json};
use shikumi_derivation::StorePath;
use shikumi_rust_builder::{DIRECTIVES, Directive, OUT_DIR};

use crate::RustError;
use crate::plan::{PkgSource, RustPlan};

/// the project model for `plan`, given each unit's output, in plan order, the sysroot and its
/// library's sources, which rust-analyzer reads `std` from, and how to read a file a build script
/// run recorded, at its path.
pub fn rust_project(
    plan: &RustPlan,
    outputs: &[StorePath],
    sysroot: &Path,
    sysroot_src: &Path,
    read: impl Fn(&Path) -> std::io::Result<String>,
) -> Result<Value, RustError> {
    let dir = plan.dir();
    let mut crates = Vec::with_capacity(plan.crates.len());
    for krate in &plan.crates {
        let pkg = &plan.packages[krate.pkg];
        let root = match &pkg.source {
            _ if pkg.member => pkg.disk.to_string_lossy().into_owned(),
            PkgSource::Store { path, rel, .. } if rel.is_empty() => dir.display(path),
            PkgSource::Store { path, rel, .. } => format!("{}/{rel}", dir.display(path)),
            PkgSource::Unit(unit) => dir.display(&outputs[*unit]),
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
            let at = dir.display(&outputs[run]);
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
                "{}/lib{}.so",
                dir.display(&outputs[unit]),
                krate.target.crate_name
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
