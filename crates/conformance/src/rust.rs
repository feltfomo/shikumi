//! the Rust backend's units under both executors: a small generated workspace, planned as `shikumi
//! build --tests` plans one, built as one derivation per unit and in the owned sandbox, has to give
//! the same bytes for every unit from an empty start, canonical rlibs, wild's links and incremental
//! sessions included, and each test harness, linked against those rlibs, has to run. a second owned
//! build after an edit seeds each crate from the session the first one kept, and its test harnesses
//! have to run too; one crate's integration test reads a file of its package at run time through
//! `CARGO_MANIFEST_DIR`, which the seeding has to survive, and the edit adds a module. a third
//! build after an edit to a file no compile reads, and a fourth after one to a source a build
//! script declares it doesn't read, run nothing the edit didn't reach. like the engine's other
//! cases, the owned sandbox needs this machine's store, so this runs on the socket and the CLI.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;

use shikumi_bench::fixture::rust_workspace::{Percent, RustWorkspace, RustWorkspaceParams};
use shikumi_engine::{Choice, Config, Engine, Plan};
use shikumi_rust::{RustPlan, Selection, Toolchain};
use shikumi_state::Database;
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> HarnessError + '_ {
    move |error| HarnessError::Usage(format!("{}: {error}", path.display()))
}

/// writes the workspace, with the run's salt in each crate so every run builds afresh, and its
/// lock, which Cargo writes offline since nothing in it comes from a registry.
async fn workspace(root: &Path, salt: &str, toolchain: &Toolchain) -> Result<(), HarnessError> {
    let nz = |n| NonZeroU32::new(n).expect("every count given below is above zero");
    let workspace = RustWorkspace::generate(
        1,
        RustWorkspaceParams {
            crates: nz(3),
            depth: nz(2),
            dependencies_per_crate: nz(1),
            modules_per_crate: nz(2),
            functions_per_module: nz(4),
            generic_percent: Percent::new(25).map_err(engine_error)?,
            large_crate: None,
        },
    )
    .map_err(engine_error)?;
    for (path, contents) in workspace.render().files() {
        let target = root.join(path);
        let parent = target.parent().expect("a file is in a directory");
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(io(parent))?;
        tokio::fs::write(&target, contents)
            .await
            .map_err(io(&target))?;
        if path.ends_with("/Cargo.toml") {
            let salted = parent.join("salt");
            tokio::fs::write(&salted, salt).await.map_err(io(&salted))?;
        }
    }
    // one crate has a build script that generates code into OUT_DIR and sets a variable for rustc,
    // which the crate reads, so its session records reads that only the build script's output
    // gives.
    let scripted = root.join("crates").join(first_crate(root)?);
    let script = scripted.join("build.rs");
    tokio::fs::write(&script, BUILD_SCRIPT)
        .await
        .map_err(io(&script))?;
    let lib = scripted.join("src/lib.rs");
    let text = tokio::fs::read_to_string(&lib).await.map_err(io(&lib))?;
    tokio::fs::write(&lib, format!("{text}\n{FROM_SCRIPT}"))
        .await
        .map_err(io(&lib))?;
    let runtime = scripted.join("tests/runtime.rs");
    let parent = runtime.parent().expect("a file is in a directory");
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(io(parent))?;
    tokio::fs::write(&runtime, AT_RUN_TIME)
        .await
        .map_err(io(&runtime))?;
    let status = tokio::process::Command::new(&toolchain.cargo)
        .args(["generate-lockfile", "--offline"])
        .current_dir(root)
        .status()
        .await
        .map_err(io(&toolchain.cargo))?;
    if !status.success() {
        return Err(HarnessError::Usage(format!(
            "cargo generate-lockfile in {} ended with {status}",
            root.display()
        )));
    }
    Ok(())
}

async fn plan<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    root: &Path,
    hold: &T::Hold,
) -> Result<Arc<RustPlan>, HarnessError> {
    let plan = shikumi_rust::plan(
        store,
        context.dir,
        toolchain,
        &root.join("Cargo.toml"),
        Selection::Tests,
        hold,
        &Trace::start(),
    )
    .await
    .map_err(engine_error)?;
    Ok(Arc::new(plan))
}

async fn rust_engine<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    work: &Path,
    choice: Choice,
    sessions: Option<std::path::PathBuf>,
) -> Result<Engine<T>, HarnessError> {
    let database = Database::open(&work.join("state.sqlite"))?;
    let (engine, _) = Engine::new(
        store.clone(),
        database,
        Config {
            dir: shikumi_derivation::StoreDir::default(),
            work_dir: work.join("work"),
            slots: std::num::NonZeroUsize::new(4).expect("four isn't zero"),
            choice,
            queued: shikumi_engine::QUEUED,
            options: shikumi_transport::ClientOptions::read().await?,
            sessions,
        },
    )
    .await
    .map_err(engine_error)?;
    Ok(engine)
}

/// runs every test harness the plan linked, from its package's directory as Cargo runs it, and
/// reports its exit.
async fn run_tests(
    plan: &RustPlan,
    outputs: &[shikumi_derivation::StorePath],
    context: &Context<'_>,
    case: &str,
    report: &mut Report,
) -> Result<(), HarnessError> {
    for executable in plan.executables().filter(|executable| executable.test) {
        let program =
            Path::new(&context.dir.display(&outputs[executable.unit])).join(executable.file);
        let status = tokio::process::Command::new(&program)
            .current_dir(executable.directory)
            .stdout(std::process::Stdio::null())
            .status()
            .await
            .map_err(io(&program))?;
        report.push(
            case,
            format!("{}'s test harness runs", executable.target),
            "exit status: 0",
            status.to_string(),
        );
    }
    Ok(())
}

pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("rust-{}", context.salt.as_str()));
    let root = work.join("ws");
    workspace(&root, context.salt.as_str(), toolchain).await?;
    let hold = T::Hold::default();
    let plan = plan(&store, context, toolchain, &root, &hold).await?;
    let derivations =
        rust_engine(&store, &work.join("derivations"), Choice::Derivations, None).await?;
    let built = derivations
        .build(plan.clone(), &Arc::new(Trace::start()))
        .await
        .map_err(engine_error)?;
    let sessions = root.join(".shikumi/roots/sessions");
    let owned = rust_engine(&store, &work.join("owned"), Choice::Edit, Some(sessions)).await?;
    let sandboxed = owned
        .build(plan.clone(), &Arc::new(Trace::start()))
        .await
        .map_err(engine_error)?;
    for (unit, (from_derivation, from_owned)) in plan
        .units()
        .iter()
        .zip(built.units.iter().zip(&sandboxed.units))
    {
        report.push(
            "rust-executor-identity",
            format!(
                "{}'s output from both executors, each from an empty start",
                unit.name
            ),
            context.dir.display(&from_derivation.output),
            context.dir.display(&from_owned.output),
        );
    }
    let outputs: Vec<_> = built.units.iter().map(|unit| unit.output.clone()).collect();
    run_tests(&plan, &outputs, context, "rust-linked-runs", report).await?;
    report.push(
        "rust-seeding",
        "snapshots the owned build published from its empty start",
        "more than none",
        if sandboxed.snapshots.is_empty() {
            "none".to_owned()
        } else {
            "more than none".to_owned()
        },
    );
    // an edit to every crate, so each one's compile is seeded from the session the last build
    // kept: the generated crates' functions are plain arithmetic, and a constant changed in each
    // changes their code.
    for path in plan_sources(&root)? {
        let text = std::fs::read_to_string(&path).map_err(io(&path))?;
        std::fs::write(
            &path,
            format!("{text}\npub fn seeded_edit() -> u64 {{ 7 }}\n"),
        )
        .map_err(io(&path))?;
    }
    // a module the edit adds, which the compile has to find in its source.
    let scripted = root.join("crates").join(first_crate(&root)?);
    let lib = scripted.join("src/lib.rs");
    let text = std::fs::read_to_string(&lib).map_err(io(&lib))?;
    std::fs::write(&lib, format!("{text}\npub mod added;\n")).map_err(io(&lib))?;
    let added = scripted.join("src/added.rs");
    std::fs::write(&added, "pub fn added() -> u64 { 8 }\n").map_err(io(&added))?;
    drop(plan);
    let edited = self::plan(&store, context, toolchain, &root, &hold).await?;
    let seeded = owned
        .build(edited.clone(), &Arc::new(Trace::start()))
        .await
        .map_err(engine_error)?;
    // every unit the edit made run its own process and that keeps a session, a codegen unit, a
    // build script's compile or a test harness, starts from the session the first build kept in
    // the worktree, the build script's crate included: a pair's metadata unit is released by its
    // codegen unit's process and runs nothing itself, and a build script's run keeps no session.
    let metadata: std::collections::BTreeSet<usize> =
        edited.pairs().iter().map(|pair| pair.metadata).collect();
    let mut keeping = 0;
    for (unit, produced) in seeded.units.iter().enumerate() {
        if metadata.contains(&unit)
            || !matches!(produced.outcome, shikumi_trace::Outcome::Ran { .. })
        {
            continue;
        }
        let inputs: Vec<_> = edited.units()[unit]
            .inputs
            .iter()
            .map(|&input| seeded.units[input].output.clone())
            .collect();
        let action = edited.action(unit, &inputs).map_err(engine_error)?;
        if edited
            .warm(unit, &inputs, &action, &Default::default(), &|path| {
                std::path::PathBuf::from(context.dir.display(path))
            })
            .is_some()
        {
            keeping += 1;
        }
    }
    report.push(
        "rust-seeding",
        "units the edit's owned build ran that started from the worktree's own session",
        keeping.to_string(),
        seeded.seeds.own.to_string(),
    );
    report.push(
        "rust-seeding",
        "work products the seeded build's sessions kept from their seeds",
        "more than none",
        if seeded.reused > 0 {
            "more than none".to_owned()
        } else {
            "none".to_owned()
        },
    );
    for (build, warnings) in [("first", &sandboxed.warnings), ("edited", &seeded.warnings)] {
        report.push(
            "rust-seeding",
            format!("warm-state warnings from the {build} owned build"),
            "none",
            if warnings.is_empty() {
                "none".to_owned()
            } else {
                warnings.join("; ")
            },
        );
    }
    let outputs: Vec<_> = seeded
        .units
        .iter()
        .map(|unit| unit.output.clone())
        .collect();
    run_tests(&edited, &outputs, context, "rust-seeded-runs", report).await?;
    drop(edited);
    // a file no compile and no build script reads, beside the scripted crate's sources: it's in
    // the package's source, so every action of the package changes, and each unit is found
    // again by what it read. the one exception is the harness whose binary names its source,
    // which runs again for any change to it, and has to find the new file at run time.
    let notes = scripted.join("NOTES.md");
    std::fs::write(&notes, "unread\n").map_err(io(&notes))?;
    let unread = self::plan(&store, context, toolchain, &root, &hold).await?;
    let again = owned
        .build(unread.clone(), &Arc::new(Trace::start()))
        .await
        .map_err(engine_error)?;
    report.push(
        "rust-reads",
        "units an edit to a file nothing reads ran, besides the harness naming its source",
        "none",
        ran(&unread, &again, |name| !name.ends_with("-test-runtime")),
    );
    let outputs: Vec<_> = again.units.iter().map(|unit| unit.output.clone()).collect();
    run_tests(&unread, &outputs, context, "rust-reads-runs", report).await?;
    drop(unread);
    // the scripted crate's source edited again: its compiles run, and its build script, which
    // declares it reads only `build.rs`, doesn't.
    let text = std::fs::read_to_string(&lib).map_err(io(&lib))?;
    std::fs::write(
        &lib,
        format!("{text}\npub fn declared_edit() -> u64 {{ 9 }}\n"),
    )
    .map_err(io(&lib))?;
    let declared = self::plan(&store, context, toolchain, &root, &hold).await?;
    let rerun = owned
        .build(declared.clone(), &Arc::new(Trace::start()))
        .await
        .map_err(engine_error)?;
    report.push(
        "rust-reads",
        "build script runs an edit to a source the script doesn't declare ran",
        "none",
        ran(&declared, &rerun, |name| name.ends_with("-build-run")),
    );
    report.push(
        "rust-reads",
        "units the edit to the scripted crate's source ran",
        "more than none",
        if ran(&declared, &rerun, |_| true) == "none" {
            "none".to_owned()
        } else {
            "more than none".to_owned()
        },
    );
    Ok(())
}

/// the units `built` ran whose names `wanted` takes, by name, or `none`.
fn ran<H>(
    plan: &RustPlan,
    built: &shikumi_engine::Built<H>,
    wanted: impl Fn(&str) -> bool,
) -> String {
    let ran: Vec<&str> = plan
        .units()
        .iter()
        .zip(&built.units)
        .filter(|(unit, produced)| {
            wanted(&unit.name) && matches!(produced.outcome, shikumi_trace::Outcome::Ran { .. })
        })
        .map(|(unit, _)| unit.name.as_str())
        .collect();
    if ran.is_empty() {
        "none".to_owned()
    } else {
        ran.join(", ")
    }
}

/// a build script that writes code into `OUT_DIR` and gives rustc a variable, and says it reads
/// only itself.
const BUILD_SCRIPT: &str = r#"fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(format!("{out}/generated.rs"), "pub const GENERATED: u32 = 7;\n").unwrap();
    println!("cargo::rustc-env=SHIKUMI_CONFORMANCE_VALUE=from the build script");
    println!("cargo::rerun-if-changed=build.rs");
}
"#;

/// what the build script's crate reads from it: the generated code and the variable.
const FROM_SCRIPT: &str = r#"include!(concat!(env!("OUT_DIR"), "/generated.rs"));
pub const FROM_SCRIPT: &str = env!("SHIKUMI_CONFORMANCE_VALUE");
"#;

/// an integration test that reads a file of its package at run time through the directory
/// `env!` builds in, as a test reading its fixtures does: its compile reads `CARGO_MANIFEST_DIR`,
/// which its session has to survive, and its run has to find the file.
const AT_RUN_TIME: &str = r#"#[test]
fn reads_its_package_at_run_time() {
    let salt = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/salt")).unwrap();
    assert!(!salt.is_empty());
}
"#;

/// the name of the workspace's first crate, in name order.
fn first_crate(root: &Path) -> Result<String, HarnessError> {
    let crates = root.join("crates");
    let mut names: Vec<String> = std::fs::read_dir(&crates)
        .map_err(io(&crates))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
        .into_iter()
        .next()
        .ok_or_else(|| HarnessError::Usage("the workspace has no crates".to_owned()))
}

/// each generated crate's `src/lib.rs`.
fn plan_sources(root: &Path) -> Result<Vec<std::path::PathBuf>, HarnessError> {
    let crates = root.join("crates");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&crates).map_err(io(&crates))? {
        let lib = entry.map_err(io(&crates))?.path().join("src/lib.rs");
        if lib.is_file() {
            found.push(lib);
        }
    }
    found.sort();
    Ok(found)
}
