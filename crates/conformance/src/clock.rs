//! a unit whose output differs on every run. it's a build script that prints the wall clock into
//! a variable rustc compiles into its crate, as tree-sitter v0.27.2's cli does in
//! `crates/cli/build.rs`, and declares nothing it reads. under each executor:
//!
//! - from an empty start, the binary that reads the crate prints the value its own build's script
//!   run gave;
//! - a build of the same workspace runs nothing again, as Cargo wouldn't;
//! - an edit to a file of the script's package reruns the script, as Cargo reruns one that
//!   declares nothing, and the binary then prints the new run's value;
//! - an edit to the reader alone leaves the script's run as it was.
//!
//! a push of the reader a derivation built leaves it out, naming the script's run as not
//! reproducible, once the push's check builds that run twice through this machine's daemon. it
//! still does after a later build. the workspace is its own, so the cases that compare the two
//! executors' bytes never see its outputs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_engine::{Choice, Plan};
use shikumi_push::Audience;
use shikumi_rust::{RustPlan, Toolchain};
use shikumi_rust_builder::Directive;
use shikumi_state::Database;
use shikumi_trace::{Outcome, Trace};
use shikumi_transport::StoreTransport;
use shikumi_transport::binary_cache::{Durability, FileCache};

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;
use crate::rust::{io, located, lock, plan, rust_engine, write_files};

/// the case every check here reports under.
const CASE: &str = "rust-clock";

/// the variable the build script sets, which the crate compiles in.
const VARIABLE: &str = "SHIKUMI_CONFORMANCE_BUILT_AT";

/// the workspace: the crate whose build script reads the clock, and a binary that prints what the
/// crate compiled in.
const WORKSPACE: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"clock\", \"reader\"]\n",
    ),
    (
        "clock/Cargo.toml",
        "[package]\nname = \"clock\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    ),
    (
        "clock/build.rs",
        "fn main() {\n    let now = std::time::SystemTime::now()\n        .duration_since(std::time::UNIX_EPOCH)\n        .unwrap()\n        .as_nanos();\n    println!(\"cargo:rustc-env=SHIKUMI_CONFORMANCE_BUILT_AT={now}\");\n}\n",
    ),
    (
        "clock/src/lib.rs",
        "pub const BUILT_AT: &str = env!(\"SHIKUMI_CONFORMANCE_BUILT_AT\");\n",
    ),
    ("clock/notes.txt", "no compile reads this\n"),
    (
        "reader/Cargo.toml",
        "[package]\nname = \"reader\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nclock = { path = \"../clock\" }\n",
    ),
    (
        "reader/src/main.rs",
        "fn main() {\n    print!(\"{}\", clock::BUILT_AT);\n}\n",
    ),
    // a build with its tests links a package's binary only for an integration test, which may
    // run it, as `cargo test` does.
    (
        "reader/tests/runs.rs",
        "#[test]\nfn the_reader_is_built() {\n    assert!(std::path::Path::new(env!(\"CARGO_BIN_EXE_reader\")).exists());\n}\n",
    ),
];

/// one build of the workspace: the script run's output, the value it set, and what the reader
/// printed.
struct Seen {
    run: shikumi_derivation::StorePath,
    ran: bool,
    set: String,
    printed: String,
    /// the reader binary's output.
    reader: shikumi_derivation::StorePath,
}

pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    for (choice, executor, directory) in [
        (Choice::Derivations, "derivations", "derivations"),
        (Choice::Edit, "the owned sandbox", "owned"),
    ] {
        let work = context
            .work_dir
            .join(format!("clock-{}-{directory}", context.salt.as_str()));
        let root = work.join("ws");
        write(&root, context.salt.as_str()).await?;
        lock(toolchain, &root).await?;
        let sessions = matches!(choice, Choice::Edit)
            .then(|| crate::rust::sessions_of(&work.join("engine"), &root));
        let engine = rust_engine(&store, &work.join("engine"), choice, sessions).await?;
        let built = |name: &'static str| {
            let (engine, root, work) = (&engine, &root, &work);
            async move {
                let plan = plan(context, toolchain, root).await?;
                let built = engine
                    .build(
                        plan.clone(),
                        &Arc::new(Trace::start()),
                        shikumi_trace::Chain::start(),
                    )
                    .await
                    .map_err(engine_error)?;
                let outputs = located(&built, &work.join("engine"), context)?;
                seen(&plan, &built.units, &outputs, name).await
            }
        };
        let cold = built("cold").await?;
        report.push(
            CASE,
            format!("under {executor}, from an empty start, the reader prints its build's script run's value"),
            cold.set.clone(),
            cold.printed.clone(),
        );
        let again = built("again").await?;
        report.push(
            CASE,
            format!("under {executor}, a build of the same workspace reruns the script"),
            "no",
            yes(again.ran || again.run != cold.run),
        );
        report.push(
            CASE,
            format!("under {executor}, the same workspace's reader prints the first run's value"),
            cold.set.clone(),
            again.printed.clone(),
        );
        // a derivation's outputs are built, so only they could be pushed. the push builds the
        // script's run twice and finds other bytes.
        if matches!(choice, Choice::Derivations) {
            let database = Database::open(&work.join("engine").join("state.sqlite"))?;
            let cache =
                FileCache::open(&work.join("pushed"), context.dir, Durability::Synced).await?;
            let recording = shikumi_cache::Recording::new(
                store.clone(),
                database.clone(),
                shikumi_cache::Adder::Build,
            );
            let cached = shikumi_cache::Cache::new(
                shikumi_cache::CacheDir::new(work.join("engine").join("cache")),
                database.clone(),
            );
            let exporting = shikumi_push::Exporting {
                cached: &cached,
                dir: context.dir,
            };
            let pushed = shikumi_push::push(
                &recording,
                exporting,
                &cache,
                Audience::Private,
                std::slice::from_ref(&again.reader),
                4,
            )
            .await;
            report.push(
                CASE,
                "a push of the reader leaves it out, naming the script's run as not reproducible",
                REFUSED,
                refused(&pushed),
            );
            report.push(
                CASE,
                "the push that left the reader out uploaded nothing",
                "0",
                uploaded(&work.join("pushed"))?.to_string(),
            );
            let later = built("later").await?;
            let pushed = shikumi_push::push(
                &recording,
                exporting,
                &cache,
                Audience::Private,
                std::slice::from_ref(&later.reader),
                4,
            )
            .await;
            report.push(
                CASE,
                "after a later build, the reader's push still leaves it out for the script's run",
                REFUSED,
                refused(&pushed),
            );
        }
        append(&root.join("clock/notes.txt"), "an edit to the package\n").await?;
        let edited = built("edited").await?;
        report.push(
            CASE,
            format!("under {executor}, an edit to the script's package reruns it, as Cargo does"),
            "yes",
            yes(edited.ran && edited.run != cold.run),
        );
        report.push(
            CASE,
            format!("under {executor}, after the edit the reader prints the new run's value"),
            edited.set.clone(),
            edited.printed.clone(),
        );
        report.push(
            CASE,
            format!("under {executor}, the new run's value is another than the first's"),
            "yes",
            yes(edited.set != cold.set),
        );
        append(
            &root.join("reader/src/main.rs"),
            "// an edit to the reader\n",
        )
        .await?;
        let reader = built("reader").await?;
        report.push(
            CASE,
            format!("under {executor}, an edit to the reader alone reruns the script"),
            "no",
            yes(reader.ran || reader.run != edited.run),
        );
    }
    Ok(())
}

fn yes(said: bool) -> &'static str {
    if said { "yes" } else { "no" }
}

/// what a push that left the reader out for the script's run says it did.
const REFUSED: &str = "succeeded, leaving the reader out for the script's run, not reproducible";

/// what a push of the reader did, read from what it said, so a push that uploaded it, or failed,
/// shows as itself.
fn refused(pushed: &Result<shikumi_push::Pushed, shikumi_push::PushError>) -> String {
    match pushed {
        Ok(pushed) => {
            let said: Vec<String> = pushed.skipped.iter().map(ToString::to_string).collect();
            let named = said.iter().any(|said| {
                said.contains("clock-0.1.0-build-run") && said.contains("isn't reproducible")
            });
            if named {
                REFUSED.to_owned()
            } else {
                format!("uploaded, leaving out [{}]", said.join("; "))
            }
        }
        Err(error) => error.to_string(),
    }
}

/// how many paths a file binary cache at `root` lists.
fn uploaded(root: &Path) -> Result<usize, HarnessError> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(io(root)(error)),
    };
    let mut count = 0;
    for entry in entries {
        let name = entry.map_err(io(root))?.file_name();
        if name.to_string_lossy().ends_with(".narinfo") {
            count += 1;
        }
    }
    Ok(count)
}

/// what one build of the workspace gave: the script run's output and the value it set, read from
/// the directives the run recorded, and what the reader's binary printed.
async fn seen(
    plan: &RustPlan,
    units: &[shikumi_engine::Produced],
    outputs: &[PathBuf],
    build: &str,
) -> Result<Seen, HarnessError> {
    let (unit, set) = set_by(plan, outputs, "clock-0.1.0-build-run", VARIABLE, build)?;
    let binary = plan
        .executables()
        .find(|executable| executable.target == "reader" && !executable.test)
        .ok_or_else(|| {
            let planned: Vec<String> = plan
                .executables()
                .map(|executable| format!("{} (test: {})", executable.target, executable.test))
                .collect();
            HarnessError::Usage(format!(
                "the {build} build planned no reader binary, only: {}",
                planned.join(", ")
            ))
        })?;
    let program = outputs[binary.unit].join(binary.file);
    let printed = shikumi_parallel::process::output(std::process::Command::new(&program))
        .await
        .map_err(io(&program))?;
    Ok(Seen {
        reader: units[binary.unit].output.clone(),
        run: units[unit].output.clone(),
        ran: matches!(units[unit].outcome, Outcome::Ran { .. }),
        set,
        printed: String::from_utf8_lossy(&printed.stdout).into_owned(),
    })
}

/// the place in `plan` of the unit called `name`.
fn unit_named(plan: &RustPlan, name: &str, build: &str) -> Result<usize, HarnessError> {
    plan.units()
        .iter()
        .position(|unit| unit.name == name)
        .ok_or_else(|| HarnessError::Usage(format!("the {build} build planned no {name}")))
}

/// the script run `name`, and what it set `variable` to, read from the directives it recorded.
fn set_by(
    plan: &RustPlan,
    outputs: &[PathBuf],
    name: &str,
    variable: &str,
    build: &str,
) -> Result<(usize, String), HarnessError> {
    let unit = unit_named(plan, name, build)?;
    let directives = shikumi_rust_builder::recorded_from(&outputs[unit], &outputs[unit])
        .map_err(|error| HarnessError::Usage(format!("the {build} build's {name}: {error}")))?;
    let set = directives
        .iter()
        .find_map(|directive| match directive {
            Directive::Env(named, value) if named == variable => Some(value.clone()),
            _ => None,
        })
        .ok_or_else(|| {
            HarnessError::Usage(format!("the {build} build's {name} set no {variable}"))
        })?;
    Ok((unit, set))
}

/// writes the workspace, with the run's salt in the clock's package so every run builds afresh.
async fn write(root: &Path, salt: &str) -> Result<(), HarnessError> {
    let files = WORKSPACE
        .iter()
        .map(|&(path, contents)| (path, contents.to_owned()))
        .chain([("clock/salt", salt.to_owned())])
        .collect();
    write_files(root, files).await
}

async fn append(path: &Path, text: &'static str) -> Result<(), HarnessError> {
    crate::rust::append(path, text.to_owned()).await
}
