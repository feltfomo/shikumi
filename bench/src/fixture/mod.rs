pub mod checkout;
pub mod overhead;
pub mod rust_workspace;
pub mod tree;

/// the items a salt appends to a crate root, which change the crate's outputs and its dependents'
/// and nothing a binary links. an unnamed const changes the crate's metadata and makes no code. a
/// `#[used]` static named `name`, only in the crate's own test build, makes its test binary differ
/// too: in the library, `#[used]` would keep it in every binary that links the crate, growing each
/// with every salted crate it links, so a salted build would link a heavier program than an
/// unsalted one.
pub fn salt(name: &str, value: u64) -> String {
    format!("\nconst _: u64 = {value};\n#[cfg(test)]\n#[used]\nstatic {name}: u64 = {value};\n")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::num::NonZeroU32;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::rust_workspace::{LargeCrateParams, Percent, RustWorkspace, RustWorkspaceParams};

    /// every test binary and library Cargo builds of the workspace at `root`, by its target's name
    /// and whether it's the test binary, with its bytes.
    fn built(root: &Path) -> BTreeMap<(String, bool), Vec<u8>> {
        let cargo = PathBuf::from(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
        let output = Command::new(cargo)
            .args(["test", "--no-run", "--offline", "--message-format=json"])
            .current_dir(root)
            .env("CARGO_TARGET_DIR", root.join("target"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "cargo test --no-run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut built = BTreeMap::new();
        for line in String::from_utf8(output.stdout).unwrap().lines() {
            let message: serde_json::Value = serde_json::from_str(line).unwrap();
            if message["reason"] != "compiler-artifact" {
                continue;
            }
            let name = message["target"]["name"].as_str().unwrap().to_owned();
            if let Some(executable) = message["executable"].as_str() {
                built.insert((name.clone(), true), std::fs::read(executable).unwrap());
            }
            for file in message["filenames"].as_array().unwrap() {
                let file = file.as_str().unwrap();
                if file.ends_with(".rlib") {
                    built.insert((name.clone(), false), std::fs::read(file).unwrap());
                }
            }
        }
        built
    }

    // a salted build makes different outputs from an unsalted one, so no two candidates share one,
    // and outputs of the same size: within 1 KiB each, room for the salt's own few items and their
    // names, where a salt that changes what a binary links grows a test binary by kilobytes for
    // each salted crate it links.
    #[test]
    fn a_salt_changes_every_output_and_no_output_s_size() {
        let nz = |n| NonZeroU32::new(n).unwrap();
        let workspace = RustWorkspace::generate(
            7,
            RustWorkspaceParams {
                crates: nz(4),
                depth: nz(3),
                dependencies_per_crate: nz(2),
                modules_per_crate: nz(2),
                functions_per_module: nz(4),
                generic_percent: Percent::new(25).unwrap(),
                large_crate: Some(LargeCrateParams {
                    modules: nz(2),
                    functions_per_module: nz(4),
                    dependencies: nz(2),
                }),
            },
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (plain, salted) = (dir.path().join("plain"), dir.path().join("salted"));
        for root in [&plain, &salted] {
            workspace.render().write_new(root).unwrap();
        }
        let roots: Vec<PathBuf> = workspace
            .crate_graph()
            .into_iter()
            .map(|(name, _)| salted.join(format!("crates/{name}/src/lib.rs")))
            .collect();
        for root in &roots {
            let mut contents = std::fs::read_to_string(root).unwrap();
            contents.push_str(&super::salt("SHIKUMI_BENCH_TEST_SALT", 1));
            std::fs::write(root, contents).unwrap();
        }
        let (plain, salted) = (built(&plain), built(&salted));
        assert_eq!(
            plain.keys().collect::<Vec<_>>(),
            salted.keys().collect::<Vec<_>>()
        );
        assert_eq!(plain.len(), 2 * roots.len(), "{:?}", plain.keys());
        for (output, bytes) in &plain {
            let salted = &salted[output];
            assert_ne!(bytes, salted, "{output:?} came out the same salted");
            assert!(
                bytes.len().abs_diff(salted.len()) <= 1024,
                "{output:?} is {} bytes unsalted and {} salted: the salt changed what it links",
                bytes.len(),
                salted.len()
            );
        }
    }
}
