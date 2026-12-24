//! the Rust backend's plans for workspaces written for them, made with the real toolchain. planning
//! needs no store.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use shikumi_derivation::{Sha256, StoreDir, StorePath};
use shikumi_engine::{Choice, Plan};
use shikumi_rust::{Caller, RustPlan, Selection, Toolchain};
use shikumi_rust_builder::SOURCE_READS;
use shikumi_testing::runtime;
use shikumi_trace::Trace;

/// the toolchain the flake links.
fn toolchain() -> Toolchain {
    let root = PathBuf::from(
        std::env::var_os(shikumi_rust::TOOLCHAIN_VARIABLE).unwrap_or_else(|| {
            panic!(
                "{} isn't set; run the tests in `nix develop`, which sets it",
                shikumi_rust::TOOLCHAIN_VARIABLE
            )
        }),
    );
    Toolchain::from_links(&root, &StoreDir::default()).unwrap()
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, contents) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }
}

/// the files of a workspace with one of each kind of unit the backend makes, by their paths from
/// its root: a library with a build script, a proc macro, and a member with a binary and an
/// integration test.
const WORKSPACE: &[(&str, &str)] = &[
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
];

fn workspace(root: &Path) {
    write(root, WORKSPACE);
    lock(root, None);
}

/// the workspace at `root`'s lockfile, written offline, by a Cargo run with `home` as its Cargo
/// home where one is given.
fn lock(root: &Path, home: Option<&Path>) {
    let mut cargo = std::process::Command::new("cargo");
    cargo
        .args(["generate-lockfile", "--offline"])
        .current_dir(root);
    if let Some(home) = home {
        cargo.env("CARGO_HOME", home);
    }
    let locked = cargo.status().unwrap();
    assert!(
        locked.success(),
        "cargo couldn't write the workspace's lockfile"
    );
}

struct World {
    directory: tempfile::TempDir,
    toolchain: Toolchain,
}

impl World {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        workspace(&directory.path().join("ws"));
        Self {
            directory,
            toolchain: toolchain(),
        }
    }

    async fn plan(&self) -> RustPlan {
        self.plan_selected(Selection::Tests).await
    }

    /// planning run from the workspace, as a user runs a build from the worktree it builds, so
    /// the configs Cargo finds are the workspace's and not the test process's checkout's.
    fn caller(&self) -> Caller {
        Caller::current()
            .unwrap()
            .at(&self.directory.path().join("ws"))
    }

    async fn plan_selected(&self, selection: Selection) -> RustPlan {
        shikumi_rust::plan(
            &StoreDir::default(),
            &self.toolchain,
            &self.directory.path().join("ws/Cargo.toml"),
            selection,
            Choice::Edit,
            &self.caller(),
            (&Trace::start(), &shikumi_stat::Boot::unknown()),
        )
        .await
        .unwrap()
    }
}

// an edit sends the store nothing where every source keeps its tree, one a build script or a proc
// macro may list included. every unit of such a package is shown the source sorted, so a slot never
// has it one way and then the other, and no other package's unit is.
#[test]
fn every_source_keeps_its_tree_and_one_its_package_may_list_is_shown_sorted() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    for input in plan.inputs() {
        let shikumi_engine::Input::Added { address, tree, .. } = input else {
            panic!("a workspace of path packages fetches nothing");
        };
        assert!(tree.is_some(), "{} has no tree", address.path());
    }
    let mut seen = BTreeSet::new();
    for unit in (0..plan.units().len()).filter(|&unit| runs(&plan, unit)) {
        let name = &plan.units()[unit].name;
        let action = plan.action(unit, &built(&plan, unit)).unwrap();
        // `core` runs a build script, and every compile of `app` loads `derive`'s proc macro.
        let (package, sorted) = [("core-lib", 1), ("app", 1), ("derive", 0)]
            .into_iter()
            .find(|(package, _)| name.starts_with(package))
            .unwrap_or_else(|| panic!("{name} is of no package here"));
        assert_eq!(action.sorted_inputs().len(), sorted, "{name}");
        seen.insert(package);
    }
    assert_eq!(seen.len(), 3, "a package had no unit: {seen:?}");
}

// planning's program starts, its reading of what Cargo printed and its read set's cover each run
// off the runtime's thread, each a job from its own call. the reading and the cover are made once,
// so a plan's trace has at most one job from each. the starts, each through shikumi-parallel's
// process helper, are one job a program, as many as planning runs.
#[test]
fn planning_s_starts_and_readings_are_jobs_off_the_runtime_s_thread() {
    let world = World::new();
    let trace = std::sync::Arc::new(Trace::start());
    let planned = runtime().block_on(trace.watched(shikumi_rust::plan(
        &StoreDir::default(),
        &world.toolchain,
        &world.directory.path().join("ws/Cargo.toml"),
        Selection::Tests,
        Choice::Edit,
        &world.caller(),
        (&trace, &shikumi_stat::Boot::unknown()),
    )));
    planned.unwrap();
    let waits = trace.finish().unwrap().waits;
    for (starts, call) in [
        (
            include_str!("../src/lib.rs"),
            "shikumi_parallel::process::output(command)",
        ),
        (
            include_str!("../src/metadata.rs"),
            "let output = shikumi_parallel::process::output(command)",
        ),
        (
            include_str!("../src/unit_graph.rs"),
            "let output = shikumi_parallel::process::output(cargo)",
        ),
    ] {
        shikumi_testing::job_line_of(starts, call);
    }
    let source = include_str!("../src/ask.rs");
    let mut over = Vec::new();
    for (what, call) in [
        ("the reading of what Cargo printed", "let reading ="),
        ("the read set's cover", "let covering ="),
    ] {
        let line = shikumi_testing::job_line_of(source, call);
        let jobs = waits
            .iter()
            .filter(|wait| {
                wait.kind() == shikumi_trace::WaitKind::Job
                    && wait.site().is_some_and(|site| {
                        site.file.ends_with("crates/rust/src/ask.rs") && site.line.get() == line
                    })
            })
            .count();
        if jobs > 1 {
            over.push(format!(
                "{what} made {jobs} jobs from ask.rs:{line}, more than its one call"
            ));
        }
    }
    assert!(over.is_empty(), "{over:#?}");
}

// only a library's metadata and codegen units pair: a proc macro's dependents need its built
// library, and a unit that links has no metadata to release, so neither ever runs fused. a
// paired codegen unit reads exactly what its metadata unit does.
#[test]
fn the_plan_pairs_only_a_library_s_metadata_and_codegen() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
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
// same either way, and only harnesses join.
#[test]
fn the_default_selection_builds_no_test_harness_and_tests_add_only_harnesses() {
    let world = World::new();
    let (default, tests) = runtime().block_on(async {
        (
            world.plan_selected(Selection::Default).await,
            world.plan_selected(Selection::Tests).await,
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

// a compile weighs its package's source files, here every file the fixture writes in the
// package's directory. a node, which nothing runs, and a build script's run, the unit Cargo gives
// the build-script variable HOST, weigh one.
#[test]
fn a_compile_weighs_its_package_s_files_and_a_run_or_node_weighs_one() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let mut files: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
    let mut directory_of = std::collections::BTreeMap::new();
    for (path, contents) in WORKSPACE {
        let Some((directory, file)) = path.split_once('/') else {
            continue;
        };
        *files.entry(directory.to_owned()).or_default() += 1;
        if file == "Cargo.toml" {
            let name = contents
                .lines()
                .find_map(|line| line.strip_prefix("name = \""))
                .and_then(|rest| rest.strip_suffix('"'))
                .expect("a package's manifest names it first");
            directory_of.insert(name.to_owned(), directory.to_owned());
        }
    }
    let (mut nodes, mut runs) = (0, 0);
    for unit in 0..plan.units().len() {
        let inputs = built(&plan, unit);
        let name = &plan.units()[unit].name;
        let expected = if plan.node(unit, &inputs).unwrap().is_some() {
            nodes += 1;
            1
        } else {
            let environment =
                plan.action(unit, &inputs)
                    .unwrap()
                    .environment(&StoreDir::default(), "/out", 1);
            if environment.contains_key("HOST") {
                runs += 1;
                1
            } else {
                let package = &environment["CARGO_PKG_NAME"];
                files[&directory_of[package]]
            }
        };
        assert_eq!(plan.cost(unit).get(), expected, "{name}'s cost");
    }
    assert!(
        nodes > 0 && runs > 0,
        "the plan has no node or no build script run to weigh"
    );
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

/// whether a unit runs an action, rather than being a node the engine writes.
fn runs(plan: &RustPlan, unit: usize) -> bool {
    plan.node(unit, &built(plan, unit)).unwrap().is_none()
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
    let plan = runtime().block_on(world.plan());
    let mut keyed = 0;
    for unit in (0..plan.units().len()).filter(|&unit| runs(&plan, unit)) {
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
    let plan = runtime().block_on(world.plan());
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

// a workspace's lints reach every unit of each member that takes them, as Cargo 1.99.0 and 1.100.0
// pass them: after the codegen options and before the cfgs, so a crate Cargo refuses for a denied
// lint is refused here too. the plan cache keeps them with the plan, and a lint changed in the root
// manifest plans again rather than building with the cached flags.
#[test]
fn a_members_units_carry_the_workspace_lints_and_a_changed_lint_plans_again() {
    let world = World::new();
    let root = world.directory.path().join("ws");
    let lints = |level: &str| {
        format!(
            "[workspace]\nresolver = \"3\"\nmembers = [\"core\", \"derive\", \"app\"]\n\n\
             [workspace.lints.rust]\ndead_code = \"{level}\"\n"
        )
    };
    std::fs::write(root.join("Cargo.toml"), lints("deny")).unwrap();
    for member in ["core", "app"] {
        let manifest = root.join(member).join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest).unwrap();
        std::fs::write(&manifest, format!("{text}\n[lints]\nworkspace = true\n")).unwrap();
    }
    let flagged = |plan: &RustPlan, flag: &str| {
        for (unit, made) in plan.units().iter().enumerate() {
            if !runs(plan, unit) {
                continue;
            }
            let args = plan.action(unit, &built(plan, unit)).unwrap().args("/out");
            // a compile names its crate. a build script's run runs no rustc.
            if !args.iter().any(|arg| arg == "--crate-name") {
                continue;
            }
            let rustc = args.iter().position(|arg| arg == "--").unwrap();
            let at = args.iter().position(|arg| arg == flag);
            if made.name.starts_with("derive-") {
                assert_eq!(at, None, "{} took lints it doesn't inherit", made.name);
                continue;
            }
            let at = at.unwrap_or_else(|| panic!("{} has no {flag}: {args:?}", made.name));
            let metadata = args
                .iter()
                .position(|arg| arg.starts_with("-Cmetadata="))
                .unwrap();
            let cfgs = args[rustc..]
                .iter()
                .position(|arg| arg == "--check-cfg")
                .unwrap()
                + rustc;
            assert!(metadata < at && at < cfgs, "{}: {args:?}", made.name);
        }
    };
    let plan = runtime().block_on(world.plan());
    flagged(&plan, "--deny=dead_code");
    std::fs::write(root.join("Cargo.toml"), lints("warn")).unwrap();
    let plan = runtime().block_on(world.plan());
    flagged(&plan, "--warn=dead_code");
}

/// the profile and harness flags of each compile, by its crate's name and whether it's a test, as
/// one string each: `-C` values joined to their flag, sorted. what's read is what Cargo 1.99.0's
/// and 1.100.0's `build_base_args` (src/compiler/mod.rs, `src/tools/cargo` of rust-lang/rust
/// b940084d7 and 0ef1bc386) sets from a unit's profile and target: `prefer-dynamic`, `opt-level`,
/// `codegen-units`, `debuginfo` and the assertion and overflow checks, `--test` and `--cfg test`.
type Profiled = BTreeMap<(String, bool), Vec<String>>;

/// what's profiled of `args`, one rustc command line, Cargo's spelling (`-C x`) or Shikumi's
/// (`-Cx`), or none for a command that names no crate. Cargo leaves out a setting that's rustc's
/// default, so each is written as rustc takes it. opt-level and debuginfo 0 are left out, and the
/// two checks always given, debug assertions on at opt-level 0 and overflow checks following them.
fn profiled(args: &[String]) -> Option<((String, bool), Vec<String>)> {
    let mut args = args.iter().map(String::as_str);
    let (mut name, mut test, mut flags) = (None, false, Vec::new());
    let (mut assertions, mut overflow) = (None, None);
    while let Some(arg) = args.next() {
        let codegen = match arg {
            "--crate-name" => {
                name = args.next().map(str::to_owned);
                continue;
            }
            "--test" => {
                test = true;
                flags.push("--test".to_owned());
                continue;
            }
            "--cfg" if args.clone().next() == Some("test") => {
                args.next();
                test = true;
                flags.push("--cfg test".to_owned());
                continue;
            }
            "-C" => args.next().unwrap_or_default(),
            other => match other.strip_prefix("-C") {
                Some(value) => value,
                None => continue,
            },
        };
        let (key, value) = codegen.split_once('=').unwrap_or((codegen, ""));
        match key {
            "prefer-dynamic" | "opt-level" | "codegen-units" | "debuginfo" => {
                flags.push(format!("-C{codegen}"));
            }
            "debug-assertions" => assertions = Some(value == "on"),
            "overflow-checks" => overflow = Some(value == "on"),
            _ => {}
        }
    }
    flags.retain(|flag| flag != "-Copt-level=0" && flag != "-Cdebuginfo=0");
    let optimized = flags.iter().any(|flag| flag.starts_with("-Copt-level="));
    let assertions = assertions.unwrap_or(!optimized);
    let on = |set: bool| if set { "on" } else { "off" };
    flags.push(format!("-Cdebug-assertions={}", on(assertions)));
    flags.push(format!(
        "-Coverflow-checks={}",
        on(overflow.unwrap_or(assertions))
    ));
    flags.sort();
    Some(((name?, test), flags))
}

/// each compile of the plan's, profiled.
fn shikumi_profiled(plan: &RustPlan) -> Profiled {
    let mut out = Profiled::new();
    for unit in 0..plan.units().len() {
        if !runs(plan, unit) {
            continue;
        }
        let args = plan.action(unit, &built(plan, unit)).unwrap().args("/out");
        let Some(rustc) = args.iter().position(|arg| arg == "--") else {
            continue;
        };
        if let Some((key, flags)) = profiled(&args[rustc + 1..]) {
            out.insert(key, flags);
        }
    }
    out
}

/// each compile of `cargo build --tests -v` in `root`, profiled from the commands it prints.
fn cargo_profiled(root: &Path) -> Profiled {
    let built = std::process::Command::new("cargo")
        .args(["build", "--tests", "-v", "--offline"])
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("cargo-target"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "cargo failed: {said}");
    said.lines()
        .filter_map(|line| line.trim_start().strip_prefix("Running `"))
        .filter_map(|command| {
            let words: Vec<String> = command
                .trim_end_matches('`')
                .split(' ')
                .map(|word| word.trim_matches('\'').to_owned())
                .collect();
            let rustc = words.iter().position(|word| word.ends_with("rustc"))?;
            profiled(&words[rustc + 1..])
        })
        .collect()
}

// a profile's per-package overrides reach each unit as Cargo gives them: `"*"` to a package
// outside the workspace, a member's own by its name, and a proc macro `prefer-dynamic`, or the two
// tools build different programs from one manifest, as jj v0.47.1's `[profile.dev.package."*"]`
// would make them.
#[test]
fn a_profile_s_package_overrides_reach_each_unit_as_cargo_gives_them() {
    let world = World::new();
    let root = world.directory.path().join("ws");
    write(
        world.directory.path(),
        &[
            (
                "ext/Cargo.toml",
                "[package]\nname = \"ext\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
            ),
            ("ext/src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n"),
        ],
    );
    let manifest = root.join("app/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        text.replace(
            "[dependencies]\n",
            "[dependencies]\next = { path = \"../../ext\" }\n",
        ),
    )
    .unwrap();
    let workspace = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!(
            "{workspace}\n[profile.dev.package.\"*\"]\ncodegen-units = 1\ndebug = \"line-tables-only\"\n\
             opt-level = 3\n\n[profile.dev.package.core-lib]\ncodegen-units = 4\ndebug-assertions = false\n\
             opt-level = 1\noverflow-checks = true\n"
        ),
    )
    .unwrap();
    let locked = std::process::Command::new("cargo")
        .args(["generate-lockfile", "--offline"])
        .current_dir(&root)
        .status()
        .unwrap();
    assert!(locked.success());
    let plan = runtime().block_on(world.plan());
    let shikumi = shikumi_profiled(&plan);
    let cargo = cargo_profiled(&root);
    assert_eq!(
        shikumi.get(&("ext".to_owned(), false)),
        Some(&vec![
            "-Ccodegen-units=1".to_owned(),
            "-Cdebug-assertions=on".to_owned(),
            "-Cdebuginfo=line-tables-only".to_owned(),
            "-Copt-level=3".to_owned(),
            "-Coverflow-checks=on".to_owned(),
        ]),
        "{shikumi:?}"
    );
    assert_eq!(
        shikumi.get(&("core_lib".to_owned(), false)),
        Some(&vec![
            "-Ccodegen-units=4".to_owned(),
            "-Cdebug-assertions=off".to_owned(),
            "-Cdebuginfo=2".to_owned(),
            "-Copt-level=1".to_owned(),
            "-Coverflow-checks=on".to_owned(),
        ]),
        "{shikumi:?}"
    );
    assert_eq!(shikumi, cargo);
}

// a profile setting Shikumi doesn't give a unit's command line is refused when planning, naming
// the setting, a unit that has it and its value, rather than built as Cargo's default: `panic =
// "abort"` and `strip` would make Cargo's program another than Shikumi's.
#[test]
fn a_profile_setting_shikumi_doesn_t_apply_is_refused_by_name() {
    let world = World::new();
    let root = world.directory.path().join("ws");
    let workspace = std::fs::read_to_string(root.join("Cargo.toml")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        format!("{workspace}\n[profile.dev]\npanic = \"abort\"\nstrip = \"symbols\"\n"),
    )
    .unwrap();
    let planned = runtime().block_on(shikumi_rust::plan(
        &StoreDir::default(),
        &world.toolchain,
        &root.join("Cargo.toml"),
        Selection::Default,
        Choice::Edit,
        &world.caller(),
        (&Trace::start(), &shikumi_stat::Boot::unknown()),
    ));
    let Err(refused) = planned else {
        panic!("a profile with `panic = \"abort\"` planned");
    };
    let refused = refused.to_string();
    for named in [
        "`panic = \"abort\"`",
        "`strip = \"symbols\"`",
        "ws/app#0.1.0's lib target `app` (Build)",
    ] {
        assert!(refused.contains(named), "{named} isn't named in: {refused}");
    }
}

// a test target that turns the harness off is its own program: Cargo compiles it with `--cfg
// test` and without `--test`, which would give it a harness's `main` in place of its own.
// neither `cargo metadata` nor the unit graph says so, so it's read from the member's manifest.
#[test]
fn a_test_without_the_harness_builds_its_own_main_as_cargo_builds_it() {
    let world = World::new();
    let root = world.directory.path().join("ws");
    let manifest = root.join("app/Cargo.toml");
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{text}\n[[test]]\nname = \"plain\"\nharness = false\n"),
    )
    .unwrap();
    write(
        &root,
        &[(
            "app/tests/plain.rs",
            "fn main() {\n    assert!(cfg!(test));\n}\n",
        )],
    );
    let plan = runtime().block_on(world.plan());
    let shikumi = shikumi_profiled(&plan);
    let plain = shikumi
        .get(&("plain".to_owned(), true))
        .unwrap_or_else(|| panic!("no test build of plain: {shikumi:?}"));
    assert!(
        plain.contains(&"--cfg test".to_owned()) && !plain.contains(&"--test".to_owned()),
        "{plain:?}"
    );
    assert_eq!(shikumi, cargo_profiled(&root));
}

/// a compile by its crate name, its crate type (none for a test), whether it's a test and its root
/// file's name, which tells a library's tests from its binary's, from rustc's arguments: Cargo
/// writes `--crate-type bin` and Shikumi `--crate-type=bin`.
fn compile_of(args: &[&str]) -> Option<(String, Option<String>, bool, String)> {
    let after = |flag: &str| {
        args.iter().enumerate().find_map(|(at, arg)| {
            arg.strip_prefix(&format!("{flag}="))
                .or_else(|| (*arg == flag).then(|| args.get(at + 1).copied()).flatten())
        })
    };
    let root = args.iter().find(|arg| arg.ends_with(".rs"))?;
    Some((
        after("--crate-name")?.to_owned(),
        after("--crate-type").map(str::to_owned),
        args.contains(&"--test"),
        Path::new(root).file_name()?.to_string_lossy().into_owned(),
    ))
}

type BinNames = BTreeMap<(String, Option<String>, bool, String), Option<String>>;

/// each compile of `cargo test --no-run -vv` in `root`, as [`compile_of`] keys it, with the
/// `CARGO_BIN_NAME` its printed environment gives it, if any.
fn cargo_bin_names(root: &Path) -> BinNames {
    let built = std::process::Command::new("cargo")
        .args(["test", "--no-run", "-vv", "--offline"])
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("cargo-target"))
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&built.stderr);
    assert!(built.status.success(), "cargo failed: {said}");
    said.lines()
        .filter_map(|line| line.trim_start().strip_prefix("Running `"))
        .filter_map(|command| {
            let words: Vec<&str> = command.trim_end_matches('`').split(' ').collect();
            let rustc = words.iter().position(|word| word.ends_with("rustc"))?;
            let bin_name = words[..rustc]
                .iter()
                .find_map(|word| word.strip_prefix("CARGO_BIN_NAME="))
                .map(|value| value.trim_matches('\'').to_owned());
            Some((compile_of(&words[rustc + 1..])?, bin_name))
        })
        .collect()
}

// Cargo names every compile of an executable target with `CARGO_BIN_NAME`: a binary built as
// itself and as a test, and an example, which `cargo test` builds. an example whose source reads
// `env!("CARGO_BIN_NAME")` builds under Cargo, so it has to under Shikumi, as jj v0.47.1's examples
// do.
#[test]
fn every_executable_s_compile_is_named_as_cargo_names_it() {
    let world = World::new();
    let root = world.directory.path().join("ws");
    write(
        &root,
        &[(
            "app/examples/named.rs",
            "fn main() {\n    assert_eq!(env!(\"CARGO_BIN_NAME\"), \"named\");\n}\n",
        )],
    );
    let plan = runtime().block_on(world.plan());
    let dir = StoreDir::default();
    let mut shikumi = BinNames::new();
    for unit in (0..plan.units().len()).filter(|&unit| runs(&plan, unit)) {
        let action = plan.action(unit, &built(&plan, unit)).unwrap();
        let args = action.args("/out");
        let Some(rustc) = args.iter().position(|arg| arg == "--") else {
            continue;
        };
        let args: Vec<&str> = args[rustc + 1..].iter().map(String::as_str).collect();
        let Some(compile) = compile_of(&args) else {
            continue;
        };
        let env = action.environment(&dir, "/out", 1);
        shikumi.insert(compile, env.get("CARGO_BIN_NAME").cloned());
    }
    let cargo = cargo_bin_names(&root);
    assert_eq!(
        cargo.get(&(
            "named".to_owned(),
            Some("bin".to_owned()),
            false,
            "named.rs".to_owned()
        )),
        Some(&Some("named".to_owned())),
        "Cargo's own run doesn't name the example: {cargo:?}"
    );
    assert_eq!(shikumi, cargo);
}

// a proc macro's test links std dynamically, as `-C prefer-dynamic` has it, so it runs only where
// it finds the standard library's shared object: its rpath names the sysroot's library
// directory, which Cargo 1.99.0 and 1.100.0 put on the library path of every program they run,
// outside `-Zbuild-std` (`fill_env`, src/compiler/compilation.rs). a test of any other package
// links std statically, so it needs none.
#[test]
fn a_proc_macro_s_test_finds_the_standard_library_it_links() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let rpaths = |prefix: &str| -> Vec<String> {
        let unit = (0..plan.units().len())
            .find(|&unit| {
                let made = &plan.units()[unit];
                made.name.starts_with(prefix)
                    && runs(&plan, unit)
                    && plan
                        .action(unit, &built(&plan, unit))
                        .unwrap()
                        .args("/out")
                        .iter()
                        .any(|arg| arg == "--test")
            })
            .unwrap_or_else(|| panic!("no test unit of {prefix}"));
        let args = plan.action(unit, &built(&plan, unit)).unwrap().args("/out");
        args.windows(2)
            .filter(|pair| pair[0] == "--rpath")
            .map(|pair| pair[1].clone())
            .collect()
    };
    let sysroot = |dirs: &[String]| dirs.iter().any(|dir| dir.contains("/lib/rustlib/"));
    let derive = rpaths("derive-");
    assert!(
        sysroot(&derive),
        "derive's test has no sysroot rpath: {derive:?}"
    );
    let app = rpaths("app-");
    assert!(!app.is_empty() && !sysroot(&app), "{app:?}");
}

// the workspace's own config gives every unit's rustc its rustflags, last, as Cargo does, and
// tells each build script's run of them. the flags are the unit's arguments, so they key it.
#[test]
fn a_workspace_config_s_rustflags_reach_every_unit() {
    let world = World::new();
    let ws = world.directory.path().join("ws");
    write(
        &ws,
        &[(
            ".cargo/config.toml",
            "[target.'cfg(all())']\nrustflags = [\"--cfg\", \"planted\"]\n",
        )],
    );
    let plan = runtime().block_on(world.plan());
    let dir = StoreDir::default();
    let (mut compiles, mut runs_told) = (0, 0);
    for unit in (0..plan.units().len()).filter(|&unit| runs(&plan, unit)) {
        let action = plan.action(unit, &built(&plan, unit)).unwrap();
        let args = action.args("/out");
        let name = &plan.units()[unit].name;
        if args.iter().any(|arg| arg == "--crate-name") {
            assert_eq!(
                args[args.len() - 2..],
                ["--cfg".to_owned(), "planted".to_owned()],
                "{name} doesn't end with the config's flags"
            );
            compiles += 1;
        }
        if let Some(told) = action
            .environment(&dir, "/out", 1)
            .get("CARGO_ENCODED_RUSTFLAGS")
        {
            assert_eq!(told, "--cfg\u{1f}planted", "{name}");
            runs_told += 1;
        }
    }
    assert!(
        compiles > 0 && runs_told > 0,
        "{compiles} compiles, {runs_told} runs"
    );
}

// a config above the workspace's repository that sets rustflags is refused, naming it, rather
// than applied or dropped: the workspace here is in no Git repository, so it's its own.
#[test]
fn rustflags_in_a_config_above_the_repository_are_refused_by_name() {
    let world = World::new();
    let above = world.directory.path().join(".cargo/config.toml");
    write(
        world.directory.path(),
        &[(
            ".cargo/config.toml",
            "[build]\nrustflags = [\"-Cdebuginfo=0\"]\n",
        )],
    );
    let planned = runtime().block_on(shikumi_rust::plan(
        &StoreDir::default(),
        &world.toolchain,
        &world.directory.path().join("ws/Cargo.toml"),
        Selection::Tests,
        Choice::Edit,
        &world.caller(),
        (&Trace::start(), &shikumi_stat::Boot::unknown()),
    ));
    let Err(refused) = planned else {
        panic!("a plan took rustflags from {}", above.display());
    };
    assert!(
        refused.to_string().contains(&above.display().to_string()),
        "{refused}"
    );
}

// RUSTC_BOOTSTRAP may reach the cargo that plans a build, never a unit. no action the plan makes
// sets it, in its environment or as an argument.
#[test]
fn no_unit_is_given_rustc_bootstrap() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let dir = StoreDir::default();
    for unit in (0..plan.units().len()).filter(|&unit| runs(&plan, unit)) {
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

// a proc macro whose copy is on a filesystem that runs no programs, as a memory root mounted
// `noexec` is, is named in the model at a copy of its dylib under the worktree, said by name,
// since an editor loads it as code. one whose filesystem runs programs is named at its stable
// name.
#[test]
fn a_proc_macro_where_programs_dont_run_is_modelled_at_a_copy() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let outputs: Vec<StorePath> = (0..plan.units().len())
        .map(|unit| {
            StorePath::from_base_name(&format!("{:0>32}-{}", unit % 10, plan.units()[unit].name))
                .unwrap()
        })
        .collect();
    let named_dir = world.directory.path().join("named");
    let (mut names, mut copies) = (BTreeMap::new(), BTreeMap::new());
    for output in &outputs {
        let named = named_dir.join(output.base_name());
        std::fs::create_dir_all(&named).unwrap();
        std::fs::write(named.join("libderive.so"), "dylib").unwrap();
        names.insert(output.clone(), named.clone());
        copies.insert(output.clone(), named);
    }
    let (placed, warnings) =
        shikumi_rust::place_proc_macros(&plan, &outputs, (&names, &copies), |_| false);
    assert_eq!(placed.len(), 1, "{placed:?}");
    let (output, dir) = placed.iter().next().unwrap();
    let copy = dir.join("libderive.so");
    assert!(
        copy.symlink_metadata().unwrap().is_file(),
        "{} isn't a copy",
        copy.display()
    );
    assert_eq!(std::fs::read(&copy).unwrap(), b"dylib");
    assert!(dir.starts_with(
        shikumi_outputs::worktree_dir(&world.directory.path().join("ws")).join("proc-macros")
    ));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("runs no programs"), "{}", warnings[0]);
    assert!(names.contains_key(output));
    let (placed, warnings) =
        shikumi_rust::place_proc_macros(&plan, &outputs, (&names, &copies), |_| true);
    assert!(
        placed.is_empty() && warnings.is_empty(),
        "{placed:?} {warnings:?}"
    );
}

// rust-project.json names every library and the member's binary, with a member's roots on disk,
// a build script's cfg, variables and OUT_DIR from what its run recorded, a proc macro's library
// from its unit's output, and each crate's direct dependencies by the names the code uses.
#[test]
fn rust_project_json_carries_each_crate_s_build_facts() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let outputs: Vec<StorePath> = (0..plan.units().len())
        .map(|unit| {
            StorePath::from_base_name(&format!("{:0>32}-{}", unit % 10, plan.units()[unit].name))
                .unwrap()
        })
        .collect();
    let read = |_: &Path| Ok("cfg\tgenerated\nenv\tANSWER_FILE=answer.rs\n".to_owned());
    let dir = shikumi_derivation::StoreDir::default();
    let project = shikumi_rust::rust_project(
        &plan,
        &outputs,
        (Path::new("/sysroot"), Path::new("/sysroot-src")),
        |output: &StorePath| dir.display(output),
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

/// the unit named `name` in `plan`.
fn unit(plan: &RustPlan, name: &str) -> usize {
    plan.units()
        .iter()
        .position(|unit| unit.name == name)
        .unwrap_or_else(|| panic!("no unit {name}"))
}

/// a unit's reads key and the record a run of it that read `reads` would leave, from an output
/// written for it with the builder's file of what it read, or the run's directives.
fn recorded(plan: &RustPlan, unit: usize, file: &str, reads: &str) -> (Option<Sha256>, String) {
    let inputs = built(plan, unit);
    let action = plan.action(unit, &inputs).unwrap();
    let output = tempfile::tempdir().unwrap();
    std::fs::write(output.path().join(file), reads).unwrap();
    let key = plan.source_reads_key(unit, &inputs, &action);
    let record = plan
        .source_reads_of(unit, &action, output.path(), &BTreeSet::new())
        .unwrap_or_else(|| panic!("{} said nothing of its reads", plan.units()[unit].name));
    (key, record)
}

fn key(plan: &RustPlan, unit: usize) -> Option<Sha256> {
    let inputs = built(plan, unit);
    let action = plan.action(unit, &inputs).unwrap();
    plan.source_reads_key(unit, &inputs, &action)
}

// a package's source holds its README and its tests, so an edit to either moves the source and
// every unit's action. a unit is found again by what it read, which for the library is neither,
// and for the integration test is its own file, as Cargo rebuilds only the test.
#[test]
fn a_readme_or_tests_edit_leaves_the_library_found_by_what_it_read() {
    let world = World::new();
    let ws = world.directory.path().join("ws");
    // a README that's there from the start: one that appears is the package's `readme`, which
    // Cargo gives every compile as `CARGO_PKG_README`.
    std::fs::write(ws.join("app/README.md"), "# app\n").unwrap();
    let plan = runtime().block_on(world.plan());
    let (lib, test) = (
        unit(&plan, "app-0.1.0-codegen"),
        unit(&plan, "app-0.1.0-test-run"),
    );
    let (lib_key, lib_reads) = recorded(&plan, lib, SOURCE_READS, "app/src/lib.rs\n");
    let (test_key, test_reads) = recorded(&plan, test, SOURCE_READS, "app/tests/run.rs\n");
    assert!(lib_key.is_some() && test_key.is_some());

    std::fs::write(ws.join("app/README.md"), "# app, edited\n").unwrap();
    let readme = runtime().block_on(world.plan());
    assert_ne!(
        readme.action(lib, &built(&readme, lib)).unwrap().inputs(),
        plan.action(lib, &built(&plan, lib)).unwrap().inputs(),
        "the README isn't in the package's source, so this test shows nothing"
    );
    assert_eq!(key(&readme, lib), lib_key);
    assert!(
        readme.source_reads_hold(lib, &lib_reads),
        "a README edit rebuilt the library"
    );
    assert!(readme.source_reads_hold(test, &test_reads));

    std::fs::write(
        ws.join("app/tests/run.rs"),
        "#[test]\nfn the_binary_is_named() {}\n",
    )
    .unwrap();
    let tests = runtime().block_on(world.plan());
    assert!(
        tests.source_reads_hold(lib, &lib_reads),
        "a tests/ edit rebuilt the library"
    );
    assert!(
        !tests.source_reads_hold(test, &test_reads),
        "a tests/ edit didn't rebuild its test"
    );
}

/// the directives a run's output records, written where a test's output stands for it.
fn ran_with(directives: &str) -> tempfile::TempDir {
    let output = tempfile::tempdir().unwrap();
    std::fs::write(output.path().join("directives"), directives).unwrap();
    output
}

// a build script that runs again and gives its crate what it gave before, at another store path,
// leaves the crate's session key as it was, so the session the last build kept is found, as
// Cargo's incremental session outlives a script's rerun. a run that gives another cfg keys
// another session.
#[test]
fn a_session_key_holds_across_a_build_script_s_rerun_with_the_same_result() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let run_name = "core-lib-0.1.0-build-run";
    let (same, other) = (
        ran_with("cfg\tgenerated\n"),
        ran_with("cfg\tgenerated\ncfg\tmore\n"),
    );
    let moved = |inputs: &[StorePath]| -> Vec<StorePath> {
        inputs
            .iter()
            .map(|input| match input.store_name().as_str() == run_name {
                true => {
                    StorePath::from_base_name(&format!("{}-{run_name}", "z".repeat(32))).unwrap()
                }
                false => input.clone(),
            })
            .collect()
    };
    let mut keyed = 0;
    for unit in (0..plan.units().len()).filter(|&unit| runs(&plan, unit)) {
        let inputs = built(&plan, unit);
        if !inputs
            .iter()
            .any(|input| input.store_name().as_str() == run_name)
        {
            continue;
        }
        let key = |inputs: &[StorePath], gave: &Path| {
            let action = plan.action(unit, inputs).unwrap();
            plan.warm(
                unit,
                inputs,
                &action,
                &Default::default(),
                &|path| match path.store_name().as_str() == run_name {
                    true => gave.to_owned(),
                    false => PathBuf::from(StoreDir::default().display(path)),
                },
            )
            .map(|warm| warm.key)
        };
        let first = key(&inputs, same.path());
        let Some(first) = first else { continue };
        let name = &plan.units()[unit].name;
        assert_eq!(
            Some(first),
            key(&moved(&inputs), same.path()),
            "{name}'s key moved with its build script run's path"
        );
        // a run's cfgs are its own package's: a dependent's compile reaches the run for its
        // links, and its key holds whatever cfg the run gives.
        if name.starts_with("core-lib-0.1.0-") {
            assert_ne!(
                Some(first),
                key(&moved(&inputs), other.path()),
                "{name}'s key held though its build script gave another cfg"
            );
            keyed += 1;
        }
    }
    assert!(
        keyed > 0,
        "no compile of a package with a build script keeps a session"
    );
}

// a build script that declares its inputs reruns on them and on nothing else, and one that
// declares nothing reruns on any file of its package, as Cargo runs them (Cargo 1.99.0 and 1.100.0,
// `custom_build.rs`). the script's run is a prost-shaped one: it reads a proto file it declares.
#[test]
fn a_build_script_reruns_on_what_it_declared() {
    let world = World::new();
    let ws = world.directory.path().join("ws");
    std::fs::create_dir_all(ws.join("core/proto")).unwrap();
    std::fs::write(ws.join("core/proto/x.proto"), "message X {}\n").unwrap();
    let plan = runtime().block_on(world.plan());
    let run = unit(&plan, "core-lib-0.1.0-build-run");
    let declared = "rerun-if-changed\tbuild.rs\nrerun-if-changed\tproto\n";
    let (_, declared_reads) = recorded(&plan, run, "directives", declared);
    let (_, everything) = recorded(&plan, run, "directives", "cfg\tgenerated\n");

    std::fs::write(
        ws.join("core/src/lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/answer.rs\"));\n\n#[cfg(generated)]\npub fn answer() -> u32 {\n    ANSWER + 0\n}\n",
    )
    .unwrap();
    let edited = runtime().block_on(world.plan());
    assert!(
        edited.source_reads_hold(run, &declared_reads),
        "an edit to src/lib.rs reran a script that declared its inputs"
    );
    assert!(
        !edited.source_reads_hold(run, &everything),
        "an edit to the package didn't rerun a script that declared nothing"
    );
    std::fs::write(
        ws.join("core/proto/x.proto"),
        "message X { int32 y = 1; }\n",
    )
    .unwrap();
    let proto = runtime().block_on(world.plan());
    assert!(
        !proto.source_reads_hold(run, &declared_reads),
        "an edit to a declared file didn't rerun the script"
    );
}

/// a variable the child process of
/// [`the_caller_s_environment_never_reaches_a_build_and_its_variables_are_named`] is given, as a
/// caller's environment would hold it.
const HOST_VARIABLE: &str = "SHIKUMI_TEST_HOST_VARIABLE";

/// a variable that child is given whose value isn't UTF-8, which `std::env::vars` panics on.
const NOT_UTF8: &str = "SHIKUMI_TEST_NOT_UTF8";

// the caller's environment never reaches a unit: a build script that declares a variable the
// caller has set runs without it, so neither its derivation nor its source-reads key holds the
// value, and the build names the variable once, by the crate whose script asked for it, never
// its value. a caller whose environment holds a value that isn't UTF-8 plans, and is told the
// same. the check runs in a child process of this test binary, with the environment it sets.
#[test]
fn the_caller_s_environment_never_reaches_a_build_and_its_variables_are_named() {
    use std::os::unix::ffi::OsStrExt;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_build_in_the_environment_its_parent_set",
            "--ignored",
            "--nocapture",
        ])
        .env(HOST_VARIABLE, "shikumi-host-value-7d1f")
        .env(NOT_UTF8, std::ffi::OsStr::from_bytes(b"\xff\xfe"))
        .output()
        .unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(output.status.success(), "{stdout}{stderr}");
    assert!(
        stdout.contains("1 passed"),
        "the check didn't run: {stdout}"
    );
}

#[test]
#[ignore = "run by the_caller_s_environment_never_reaches_a_build_and_its_variables_are_named"]
fn a_build_in_the_environment_its_parent_set() {
    let value = std::env::var(HOST_VARIABLE).expect("its parent test sets the variable");
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let run = unit(&plan, "core-lib-0.1.0-build-run");
    let inputs = built(&plan, run);
    let before = plan.action(run, &inputs).unwrap();
    let output = ran_with(&format!(
        "rerun-if-env-changed\t{HOST_VARIABLE}\nrerun-if-env-changed\t{NOT_UTF8}\n\
         rerun-if-env-changed\tSHIKUMI_UNSET_IN_TESTS\nrerun-if-env-changed\tTARGET\n\
         rerun-if-env-changed\tOUT_DIR\n"
    ));
    // what a build does with a run's output: says what it read, and names the variables.
    plan.source_reads_of(run, &before, output.path(), &BTreeSet::new());
    let outputs: Vec<StorePath> = (0..plan.units().len())
        .map(|unit| {
            StorePath::from_base_name(&format!("{unit:0>32}-{}", plan.units()[unit].name)).unwrap()
        })
        .collect();
    let named = plan.host_variables(
        &outputs,
        |path| {
            if *path == outputs[run] {
                output.path().to_owned()
            } else {
                PathBuf::from("/nonexistent")
            }
        },
        |name| std::env::var_os(name).is_some(),
    );
    let names: Vec<(&str, &str)> = named
        .iter()
        .map(|named| (named.variable.as_str(), named.package.as_str()))
        .collect();
    assert_eq!(
        names,
        [(HOST_VARIABLE, "core-lib"), (NOT_UTF8, "core-lib")],
        "a variable the caller set, and only one Shikumi doesn't give the run, is named"
    );
    for named in &named {
        assert!(
            !named.to_string().contains(&value),
            "the notice printed the value: {named}"
        );
    }
    let after = plan.action(run, &inputs).unwrap();
    let derivation = after.derivation(&StoreDir::default()).unwrap();
    assert_eq!(
        derivation.path(),
        before.derivation(&StoreDir::default()).unwrap().path(),
        "the run's output changed its action"
    );
    assert!(
        !derivation.aterm().contains(&value),
        "the caller's value reached the run's derivation"
    );
    assert!(
        !after
            .environment(&StoreDir::default(), "/out", 1)
            .contains_key(HOST_VARIABLE),
        "the caller's variable reached the run's action, which its source-reads key names"
    );
}

// an integration test reads its binary at the binary's store path, which a rebuild of the binary
// moves, since the test runs it after the build. a session that read the path through `env!`
// still suits the next compile, which rustc redoes the reads of, so a rebuilt binary seeds its
// tests' sessions.
#[test]
fn a_session_that_read_its_binary_s_path_suits_the_binary_s_rebuild() {
    let world = World::new();
    let plan = runtime().block_on(world.plan());
    let test = unit(&plan, "app-0.1.0-test-run");
    let env = |inputs: Vec<StorePath>| {
        plan.action(test, &inputs)
            .unwrap()
            .environment(&StoreDir::default(), "/out", 1)
    };
    let before = env(built(&plan, test));
    let after = env(rebuilt(&plan, test));
    let binary = &before["CARGO_BIN_EXE_app"];
    assert!(
        binary.starts_with(StoreDir::default().as_str()),
        "CARGO_BIN_EXE_app is {binary}, not the binary's store path"
    );
    assert_ne!(
        after["CARGO_BIN_EXE_app"], *binary,
        "the rebuild didn't move the binary"
    );
    let reads = format!("CARGO_BIN_EXE_app={binary}\n");
    assert_eq!(
        plan.suits(&after, &reads),
        Ok(()),
        "a session that read CARGO_BIN_EXE_app wasn't seeded after the binary was rebuilt"
    );
}

// a compile's `CARGO_MANIFEST_DIR` is its package's source in the store, which holds the package's
// tracked files, so a test that reads a file of its package at run time through it finds it, as
// it does under Cargo. a session that read it through `env!` suits the next edit's compile,
// whose source has another store path.
#[test]
fn the_manifest_dir_holds_the_package_and_a_session_that_read_it_suits_the_next_edit() {
    let world = World::new();
    let ws = world.directory.path().join("ws");
    std::fs::create_dir_all(ws.join("app/tests")).unwrap();
    std::fs::write(ws.join("app/tests/data.json"), "{}").unwrap();
    let plan = runtime().block_on(world.plan());
    let test = unit(&plan, "app-0.1.0-test-run");
    let env = |plan: &RustPlan, unit: usize| {
        plan.action(unit, &built(plan, unit))
            .unwrap()
            .environment(&StoreDir::default(), "/out", 1)
    };
    let before = env(&plan, test)["CARGO_MANIFEST_DIR"].clone();
    let (source, package) = before
        .rsplit_once('/')
        .expect("CARGO_MANIFEST_DIR names a directory in the source");
    assert!(
        source.starts_with(StoreDir::default().as_str()) && source.ends_with("-app-0.1.0-source"),
        "CARGO_MANIFEST_DIR is {before}, not the package's source in the store"
    );
    assert_eq!(package, "app");
    assert!(
        plan.source_reads_hold(
            test,
            &format!(
                "file\tapp/tests/data.json\t{}\n",
                shikumi_derivation::Sha256::digest(b"{}").to_hex()
            )
        ),
        "the source CARGO_MANIFEST_DIR names doesn't hold the test's data"
    );
    let reads = format!("CARGO_MANIFEST_DIR={before}\n");
    std::fs::write(ws.join("app/src/main.rs"), "fn main() {}\n").unwrap();
    let edited = runtime().block_on(world.plan());
    let after = env(&edited, test);
    assert_ne!(
        after["CARGO_MANIFEST_DIR"], before,
        "the edit didn't move the source"
    );
    assert!(
        edited.suits(&after, &reads).is_ok(),
        "a session that read CARGO_MANIFEST_DIR wasn't seeded after an edit"
    );
}

/// a workspace whose `top` reads `mid`, which reads `low`, two levels down, and an `apart` that
/// reads none of them.
fn chain(root: &Path) {
    let package = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\n{deps}"
        )
    };
    write(
        root,
        &[
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"low\", \"mid\", \"top\", \"apart\"]\n",
            ),
            ("low/Cargo.toml", &package("low", "")),
            ("low/src/lib.rs", "pub struct Low(pub u32);\n"),
            (
                "mid/Cargo.toml",
                &package("mid", "low = { path = \"../low\" }\n"),
            ),
            (
                "mid/src/lib.rs",
                "pub fn mid() -> low::Low {\n    low::Low(1)\n}\n",
            ),
            (
                "top/Cargo.toml",
                &package("top", "mid = { path = \"../mid\" }\n"),
            ),
            (
                "top/src/lib.rs",
                "pub fn top() -> u32 {\n    mid::mid().0\n}\n",
            ),
            ("apart/Cargo.toml", &package("apart", "")),
            ("apart/src/lib.rs", "pub fn apart() {}\n"),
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

/// each unit's output, as the units' actions and nodes give them in plan order, with an output
/// standing for exactly what made it: a node's for its file and an action's for its derivation.
fn outputs(plan: &RustPlan) -> Vec<(String, StorePath)> {
    let dir = StoreDir::default();
    let mut outputs: Vec<StorePath> = Vec::new();
    let mut named = Vec::new();
    for (unit, made) in plan.units().iter().enumerate() {
        let inputs: Vec<StorePath> = made.inputs.iter().map(|&i| outputs[i].clone()).collect();
        let made_of = match plan.node(unit, &inputs).unwrap() {
            Some(node) => node.text,
            None => {
                let action = plan.action(unit, &inputs).unwrap();
                dir.display(action.derivation(&dir).unwrap().path())
            }
        };
        outputs.push(dir.text_path(&made.name, made_of.as_bytes(), &BTreeSet::new()));
        named.push((made.name.clone(), outputs[unit].clone()));
    }
    named
}

// a unit names only its direct libraries and their nodes, and a node only its library's direct
// ones: a change two levels down still reaches everything above it through the nodes' paths,
// and nothing else, as Cargo rebuilds a changed crate and what depends on it.
#[test]
fn a_change_two_levels_down_remakes_everything_above_it_and_nothing_beside() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("ws");
    chain(&root);
    let toolchain = toolchain();
    let plan = || {
        runtime().block_on(shikumi_rust::plan(
            &StoreDir::default(),
            &toolchain,
            &root.join("Cargo.toml"),
            Selection::Tests,
            Choice::Edit,
            &Caller::current().unwrap().at(&root),
            (&Trace::start(), &shikumi_stat::Boot::unknown()),
        ))
    };
    let before = outputs(&plan().unwrap());
    std::fs::write(
        root.join("low/src/lib.rs"),
        "pub struct Low(pub u32);\npub fn more() {}\n",
    )
    .unwrap();
    let after = outputs(&plan().unwrap());
    assert_eq!(
        before.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        after.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        "an edit to a source made other units"
    );
    let changed: BTreeSet<&str> = before
        .iter()
        .zip(&after)
        .filter(|((_, was), (_, is))| was != is)
        .map(|((name, _), _)| name.as_str())
        .collect();
    let above: BTreeSet<&str> = before
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| !name.starts_with("apart-"))
        .collect();
    assert_eq!(
        changed, above,
        "the edit to low remade other units than Cargo would"
    );
    assert!(
        before
            .iter()
            .any(|(name, _)| name == "top-0.1.0-metadata-node"),
        "top reaches low only through mid, so its compile reads mid's node: {before:?}"
    );
}

/// a registry crate, served from a directory in a Cargo home of the test's own, which each
/// workspace's config puts in place of crates.io, so it resolves offline as a registry
/// dependency: its source keeps crates.io's id and the lock its checksum, which is all its fetch
/// is made from.
const VENDORED: &[(&str, &str)] = &[
    (
        "vendor/tinydep/Cargo.toml",
        "[package]\nname = \"tinydep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "vendor/tinydep/src/lib.rs",
        "pub fn one() -> u32 {\n    1\n}\n",
    ),
    (
        "vendor/tinydep/.cargo-checksum.json",
        "{\"files\":{},\"package\":\"5f1f6c1fb1e8d4f3c7c2a3e5b1d7f9e2a4c6b8d0e2f4a6c8e0b2d4f6a8c0e2f4\"}",
    ),
];

/// the workspace's members with one that depends on the registry crate.
const REGISTRY: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"core\", \"derive\", \"app\", \"uses\"]\n",
    ),
    (
        "uses/Cargo.toml",
        "[package]\nname = \"uses\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\ntinydep = \"0.1\"\n",
    ),
    (
        "uses/src/lib.rs",
        "pub fn two() -> u32 {\n    tinydep::one() + 1\n}\n",
    ),
];

// a second worktree of the same workspace, at another path of another length, plans every unit
// to the derivation the first did, a registry dependency's among them: a build in the second
// reuses what the first built, unit by unit, only if nothing either worktree's path reaches goes
// into a derivation.
#[test]
fn the_same_workspace_in_two_worktrees_plans_the_same_derivations() {
    let directory = tempfile::tempdir().unwrap();
    // a config above the workspaces replacing crates.io with a directory that holds nothing, as a
    // Nix build's sandbox leaves one in its build directory (nixpkgs' `cargoSetupPostUnpackHook`
    // writes /build/.cargo/config.toml): the workspaces' own replacement has to outrank it.
    let empty = directory.path().join("empty-registry");
    std::fs::create_dir_all(&empty).unwrap();
    let above = format!(
        "[source.crates-io]\nreplace-with = \"above\"\n\n[source.above]\ndirectory = \"{}\"\n",
        empty.display()
    );
    write(directory.path(), &[(".cargo/config.toml", above.as_str())]);
    // the Cargo home holds the registry's directory, and each workspace replaces crates.io with it
    // in its own config, the deepest Cargo reads, which no directory above it outranks. the home
    // reaches Cargo and planning through their inputs, never the process's environment.
    let home = directory.path().join("cargo-home");
    write(&home, VENDORED);
    let replaced = format!(
        "[source.crates-io]\nreplace-with = \"vendored\"\n\n[source.vendored]\ndirectory = \"{}\"\n",
        home.join("vendor").display()
    );
    let caller = |root: &Path| {
        Caller::current()
            .unwrap()
            .at(root)
            .with_variable("CARGO_HOME", home.as_os_str())
    };
    let first = directory.path().join("ws");
    let second = directory.path().join("worktrees/a-second-one/ws");
    for root in [&first, &second] {
        write(root, WORKSPACE);
        write(root, REGISTRY);
        write(root, &[(".cargo/config.toml", replaced.as_str())]);
        lock(root, Some(&home));
    }
    let toolchain = toolchain();
    let plan = |root: &Path| {
        outputs(
            &runtime()
                .block_on(shikumi_rust::plan(
                    &StoreDir::default(),
                    &toolchain,
                    &root.join("Cargo.toml"),
                    Selection::Tests,
                    Choice::Edit,
                    &caller(root),
                    (&Trace::start(), &shikumi_stat::Boot::unknown()),
                ))
                .unwrap(),
        )
    };
    let (in_first, in_second) = (plan(&first), plan(&second));
    assert!(
        in_first.iter().any(|(name, _)| name == "tinydep-0.1.0-src"),
        "the registry dependency wasn't planned as a registry crate's fetch: {in_first:?}"
    );
    let differ: Vec<&str> = in_first
        .iter()
        .zip(&in_second)
        .filter(|((_, a), (_, b))| a != b)
        .map(|((name, _), _)| name.as_str())
        .collect();
    assert_eq!(
        in_first.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        in_second.iter().map(|(name, _)| name).collect::<Vec<_>>(),
        "the two worktrees planned different units"
    );
    assert!(
        differ.is_empty(),
        "these units' derivations differ between the worktrees: {differ:?}"
    );
}
