//! the Rust backend's plan for a workspace written for it: a library with a build script, a proc
//! macro, and a member with a binary and an integration test, planned with the real toolchain
//! against a store held in memory that knows the toolchain's closure. building it needs its
//! sources on disk in a real store, which a store held in memory doesn't give.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_engine::Plan;
use shikumi_rust::{RustPlan, Selection, Toolchain};
use shikumi_testing::runtime;
use shikumi_trace::Trace;
use shikumi_transport::{MemoryHold, MemoryStore};

/// the toolchain the flake links, and every path its tools reach with its references.
fn toolchain() -> (Toolchain, Vec<(StorePath, BTreeSet<StorePath>)>) {
    let root = PathBuf::from(
        std::env::var_os(shikumi_rust::TOOLCHAIN_VARIABLE).unwrap_or_else(|| {
            panic!(
                "{} isn't set; run the tests in `nix develop`, which sets it",
                shikumi_rust::TOOLCHAIN_VARIABLE
            )
        }),
    );
    let dir = StoreDir::default();
    let toolchain = Toolchain::from_links(&root, &dir).unwrap();
    // exportReferencesGraph's format: a path, its deriver or an empty line, a count, and that
    // many references, for each path.
    let graph = std::fs::read_to_string(root.join("closure")).unwrap();
    let mut lines = graph.lines();
    let mut closure = Vec::new();
    while let Some(path) = lines.next() {
        let path = dir.parse(path).unwrap();
        lines.next();
        let count: usize = lines.next().unwrap().parse().unwrap();
        let references = (0..count)
            .map(|_| dir.parse(lines.next().unwrap()).unwrap())
            .collect();
        closure.push((path, references));
    }
    (toolchain, closure)
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, contents) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
}

/// a workspace with one of each kind of unit the backend makes.
fn workspace(root: &Path) {
    write(
        root,
        &[
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"core\", \"derive\", \"app\"]\n",
            ),
            (
                "core/Cargo.toml",
                "[package]\nname = \"core-lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"core_lib\"\n",
            ),
            (
                "core/build.rs",
                "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    std::fs::write(format!(\"{out}/answer.rs\"), \"pub const ANSWER: u32 = 42;\").unwrap();\n    println!(\"cargo::rustc-cfg=generated\");\n    println!(\"cargo::rustc-check-cfg=cfg(generated)\");\n}\n",
            ),
            (
                "core/src/lib.rs",
                "include!(concat!(env!(\"OUT_DIR\"), \"/answer.rs\"));\n\n#[cfg(generated)]\npub fn answer() -> u32 {\n    ANSWER\n}\n",
            ),
            (
                "derive/Cargo.toml",
                "[package]\nname = \"derive\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n",
            ),
            (
                "derive/src/lib.rs",
                "use proc_macro::TokenStream;\n\n#[proc_macro]\npub fn twice(input: TokenStream) -> TokenStream {\n    format!(\"2 * ({input})\").parse().unwrap()\n}\n",
            ),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\ncore-lib = { path = \"../core\" }\nderive = { path = \"../derive\" }\n",
            ),
            (
                "app/src/lib.rs",
                "pub fn doubled() -> u32 {\n    derive::twice!(core_lib::answer())\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn doubles() {\n        assert_eq!(super::doubled(), 84);\n    }\n}\n",
            ),
            (
                "app/src/main.rs",
                "fn main() {\n    println!(\"{}\", app::doubled());\n}\n",
            ),
            (
                "app/tests/run.rs",
                "#[test]\nfn the_binary_prints_the_answer() {\n    assert!(std::path::Path::new(env!(\"CARGO_BIN_EXE_app\")).ends_with(\"app\"));\n}\n",
            ),
        ],
    );
    let locked = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(
        locked.success(),
        "cargo couldn't write the workspace's lockfile"
    );
}

struct World {
    directory: tempfile::TempDir,
    store: Arc<MemoryStore>,
    toolchain: Toolchain,
}

impl World {
    fn new() -> Self {
        let (toolchain, closure) = toolchain();
        let store = Arc::new(MemoryStore::default());
        for (path, references) in closure {
            store.insert(path, references, Vec::new());
        }
        let directory = tempfile::tempdir().unwrap();
        workspace(&directory.path().join("ws"));
        Self {
            directory,
            store,
            toolchain,
        }
    }

    async fn plan(&self, hold: &MemoryHold) -> RustPlan {
        self.plan_selected(Selection::Tests, hold).await
    }

    async fn plan_selected(&self, selection: Selection, hold: &MemoryHold) -> RustPlan {
        shikumi_rust::plan(
            &self.store,
            &StoreDir::default(),
            &self.toolchain,
            &self.directory.path().join("ws/Cargo.toml"),
            selection,
            hold,
            &Trace::start(),
        )
        .await
        .unwrap()
    }
}

// only a library's metadata and codegen units pair: a proc macro's dependents need its built
// library, and a unit that links has no metadata to release, so neither ever runs fused. a
// paired codegen unit reads exactly what its metadata unit does.
#[test]
fn the_plan_pairs_only_a_library_s_metadata_and_codegen() {
    let world = World::new();
    let hold = MemoryHold::default();
    let plan = runtime().block_on(world.plan(&hold));
    let units = plan.units();
    let paired: Vec<(&str, &str)> = plan
        .pairs()
        .iter()
        .map(|pair| {
            (
                units[pair.metadata].name.as_str(),
                units[pair.codegen].name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        paired,
        vec![
            ("core-lib-0.1.0-metadata", "core-lib-0.1.0-codegen"),
            ("app-0.1.0-metadata", "app-0.1.0-codegen"),
        ],
        "a proc macro, a build script, a binary or a test was paired"
    );
    for pair in plan.pairs() {
        assert_eq!(
            units[pair.metadata].inputs, units[pair.codegen].inputs,
            "a codegen unit reads other than its metadata unit"
        );
    }
}

// a build selects targets as Cargo does: by default what `cargo build` builds, with no test
// harness, and with `--tests` what `cargo test --no-run` builds besides. the libraries are the
// same either way; only harnesses join.
#[test]
fn the_default_selection_builds_no_test_harness_and_tests_add_only_harnesses() {
    let world = World::new();
    let hold = MemoryHold::default();
    let (default, tests) = runtime().block_on(async {
        (
            world.plan_selected(Selection::Default, &hold).await,
            world.plan_selected(Selection::Tests, &hold).await,
        )
    });
    let names = |plan: &RustPlan| -> BTreeSet<String> {
        plan.units().iter().map(|unit| unit.name.clone()).collect()
    };
    let (default_units, test_units) = (names(&default), names(&tests));
    assert!(
        default.executables().all(|executable| !executable.test),
        "the default selection built a test harness"
    );
    assert_eq!(
        default
            .executables()
            .map(|executable| executable.target)
            .collect::<Vec<_>>(),
        ["app"]
    );
    assert!(default_units.is_subset(&test_units));
    let added: Vec<&String> = test_units.difference(&default_units).collect();
    assert!(
        added.iter().all(|name| name.contains("-test-")),
        "--tests added more than harnesses: {added:?}"
    );
    assert!(!added.is_empty());
}

/// a store path for each of a unit's inputs, as if each had been built.
fn built(plan: &RustPlan, unit: usize) -> Vec<StorePath> {
    plan.units()[unit]
        .inputs
        .iter()
        .map(|input| {
            StorePath::from_base_name(&format!(
                "{:0>32}-{}",
                input % 10,
                plan.units()[*input].name
            ))
            .unwrap()
        })
        .collect()
}

/// a store path for each of a unit's inputs, built again with other bytes: each named as
/// [`built`] names it, with another hash, which sorts the inputs differently. a build script's
/// run records the same directives, so its output, which a key holds by path, stays.
fn rebuilt(plan: &RustPlan, unit: usize) -> Vec<StorePath> {
    built(plan, unit)
        .into_iter()
        .enumerate()
        .map(|(at, path)| {
            let name = path.base_name().split_once('-').unwrap().1.to_owned();
            if name.ends_with("-build-run") {
                return path;
            }
            StorePath::from_base_name(&format!("{:z>32}-{name}", 9 - at % 10)).unwrap()
        })
        .collect()
}

// an edit changes a unit's inputs' store paths, and the order those reach rustc in, never what
// keys its session: a key that moved with them would miss the session the last build kept on
// every edit. a library's metadata and codegen units, one rustc command, share a key.
#[test]
fn a_session_key_holds_across_new_input_paths_and_is_shared_by_a_pair() {
    let world = World::new();
    let hold = MemoryHold::default();
    let plan = runtime().block_on(world.plan(&hold));
    let mut keyed = 0;
    for unit in 0..plan.units().len() {
        let warm = |inputs: Vec<StorePath>| {
            let action = plan.action(unit, &inputs).unwrap();
            plan.warm(unit, &inputs, &action, &Default::default(), &|path| {
                PathBuf::from(StoreDir::default().display(path))
            })
        };
        let (first, again) = (warm(built(&plan, unit)), warm(rebuilt(&plan, unit)));
        assert_eq!(
            first,
            again,
            "{}'s key moved with its inputs' paths",
            plan.units()[unit].name
        );
        keyed += usize::from(first.is_some());
    }
    assert!(
        keyed > 0,
        "no unit of the workspace's own packages keeps a session"
    );
    for pair in plan.pairs() {
        let warm = |unit: usize| {
            let inputs = built(&plan, unit);
            let action = plan.action(unit, &inputs).unwrap();
            plan.warm(unit, &inputs, &action, &Default::default(), &|path| {
                PathBuf::from(StoreDir::default().display(path))
            })
        };
        assert_eq!(warm(pair.metadata), warm(pair.codegen));
    }
}

// a library's metadata unit is its codegen unit's command stopped at the `.rmeta`, which is what
// makes their crate hashes, and a fused pair's released metadata, the same: the two actions may
// differ in the builder's stage and nothing else.
#[test]
fn a_library_s_two_units_run_one_command_and_differ_only_in_their_stage() {
    let world = World::new();
    let hold = MemoryHold::default();
    let plan = runtime().block_on(world.plan(&hold));
    for pair in plan.pairs() {
        let metadata = plan
            .action(pair.metadata, &built(&plan, pair.metadata))
            .unwrap();
        let codegen = plan
            .action(pair.codegen, &built(&plan, pair.codegen))
            .unwrap();
        let (metadata, codegen) = (metadata.args("/out"), codegen.args("/out"));
        let differ: Vec<(&String, &String)> = metadata
            .iter()
            .zip(&codegen)
            .filter(|(m, c)| m != c)
            .collect();
        assert_eq!(metadata.len(), codegen.len());
        assert_eq!(differ, vec![(&"metadata".to_owned(), &"full".to_owned())]);
        let rustc = codegen.iter().position(|arg| arg == "--").unwrap();
        assert!(codegen[rustc + 1].ends_with("/bin/rustc"));
        assert!(codegen.contains(&"--emit=dep-info,metadata,link".to_owned()));
    }
}

// RUSTC_BOOTSTRAP may reach the cargo that plans a build, never a unit: no action the plan makes
// sets it, in its environment or as an argument.
#[test]
fn no_unit_is_given_rustc_bootstrap() {
    let world = World::new();
    let hold = MemoryHold::default();
    let plan = runtime().block_on(world.plan(&hold));
    let dir = StoreDir::default();
    for unit in 0..plan.units().len() {
        let action = plan.action(unit, &built(&plan, unit)).unwrap();
        let env = action.environment(&dir, "/out", 1);
        assert!(
            !env.contains_key("RUSTC_BOOTSTRAP"),
            "{} has RUSTC_BOOTSTRAP",
            plan.units()[unit].name
        );
        assert!(
            !action
                .args("/out")
                .iter()
                .any(|arg| arg.contains("RUSTC_BOOTSTRAP")),
            "{} names RUSTC_BOOTSTRAP",
            plan.units()[unit].name
        );
    }
}

// rust-project.json names every library and the member's binary, with a member's roots on disk,
// a build script's cfg, variables and OUT_DIR from what its run recorded, a proc macro's library
// from its unit's output, and each crate's direct dependencies by the names the code uses.
#[test]
fn rust_project_json_carries_each_crate_s_build_facts() {
    let world = World::new();
    let hold = MemoryHold::default();
    let plan = runtime().block_on(world.plan(&hold));
    let outputs: Vec<StorePath> = (0..plan.units().len())
        .map(|unit| {
            StorePath::from_base_name(&format!("{:0>32}-{}", unit % 10, plan.units()[unit].name))
                .unwrap()
        })
        .collect();
    let read = |_: &Path| Ok("cfg\tgenerated\nenv\tANSWER_FILE=answer.rs\n".to_owned());
    let project = shikumi_rust::rust_project(
        &plan,
        &outputs,
        Path::new("/sysroot"),
        Path::new("/sysroot-src"),
        read,
    )
    .unwrap();
    let crates = project["crates"].as_array().unwrap();
    let named = |name: &str| {
        crates
            .iter()
            .position(|krate| krate["display_name"] == name)
            .unwrap_or_else(|| panic!("no crate {name} in {crates:#?}"))
    };
    let (core, derive, app) = (named("core_lib"), named("derive"), named("app"));
    let ws = world.directory.path().join("ws");
    assert_eq!(
        crates[core]["root_module"],
        format!("{}/core/src/lib.rs", ws.display())
    );
    assert!(
        crates[core]["cfg"]
            .as_array()
            .unwrap()
            .contains(&"generated".into())
    );
    assert_eq!(crates[core]["env"]["ANSWER_FILE"], "answer.rs");
    assert!(
        crates[core]["env"]["OUT_DIR"]
            .as_str()
            .unwrap()
            .ends_with("-build-run/out")
    );
    assert_eq!(crates[derive]["is_proc_macro"], true);
    assert!(
        crates[derive]["proc_macro_dylib_path"]
            .as_str()
            .unwrap()
            .ends_with("-proc-macro/libderive.so")
    );
    let deps: Vec<(usize, &str)> = crates[app]["deps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|dep| {
            (
                dep["crate"].as_u64().unwrap() as usize,
                dep["name"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(deps.contains(&(core, "core_lib")) && deps.contains(&(derive, "derive")));
    assert_eq!(
        crates
            .iter()
            .filter(|krate| krate["display_name"] == "app")
            .count(),
        2,
        "the member's library and its binary"
    );
}
