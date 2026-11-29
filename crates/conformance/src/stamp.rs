//! the one build time: a build script that has the C compiler stamp `__DATE__` and `__TIME__`
//! into what it sets for rustc, as libmimalloc-sys's does through its C sources. under each
//! executor, from an empty start, the stamp is the date and time `SOURCE_DATE_EPOCH` gives at
//! `shikumi_action::builder::BUILD_TIME`, not the wall clock, so the script's output is the same
//! on every build. the workspace is its own, so the cases that compare the two executors' bytes
//! never see its outputs.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_engine::{Choice, Plan};
use shikumi_rust::Toolchain;
use shikumi_rust_builder::Directive;
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;
use crate::rust::{io, located, lock, plan, rust_engine};

/// the case every check here reports under.
const CASE: &str = "rust-build-time";

/// the variable the build script sets from what the C compiler made of `__DATE__` and `__TIME__`.
const VARIABLE: &str = "SHIKUMI_CONFORMANCE_STAMP";

/// what the C compiler gives `__DATE__` and `__TIME__` at the one build time, 1980-01-01
/// 00:00:00 UTC.
const STAMPED: &str = "\"Jan  1 1980\" \"00:00:00\"";

/// the workspace: one crate whose build script has the C compiler stamp the date.
const WORKSPACE: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"stamp\"]\n",
    ),
    (
        "stamp/Cargo.toml",
        "[package]\nname = \"stamp\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    ),
    (
        "stamp/build.rs",
        "fn main() {\n    let out = std::process::Command::new(\"cc\")\n        .args([\"-E\", \"-P\", \"stamp.c\"])\n        .output()\n        .unwrap();\n    assert!(out.status.success(), \"{}\", String::from_utf8_lossy(&out.stderr));\n    let stamped = String::from_utf8(out.stdout).unwrap();\n    println!(\"cargo:rustc-env=SHIKUMI_CONFORMANCE_STAMP={}\", stamped.trim());\n}\n",
    ),
    ("stamp/stamp.c", "__DATE__ __TIME__\n"),
    (
        "stamp/src/lib.rs",
        "pub const STAMP: &str = env!(\"SHIKUMI_CONFORMANCE_STAMP\");\n",
    ),
];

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
            .join(format!("stamp-{}-{directory}", context.salt.as_str()));
        let root = work.join("ws");
        write(&root, context.salt.as_str()).await?;
        lock(toolchain, &root).await?;
        let sessions = matches!(choice, Choice::Edit).then(|| root.join(".shikumi/roots/sessions"));
        let engine = rust_engine(&store, &work.join("engine"), choice, sessions).await?;
        let plan = plan(context, toolchain, &root).await?;
        let built = engine
            .build(
                plan.clone(),
                &Arc::new(Trace::start()),
                shikumi_trace::Chain::start(),
            )
            .await
            .map_err(engine_error)?;
        let outputs = located(&built, &work.join("engine"), context)?;
        let unit = plan
            .units()
            .iter()
            .position(|unit| unit.name == "stamp-0.1.0-build-run")
            .ok_or_else(|| {
                HarnessError::Usage("the stamp's build planned no script run".to_owned())
            })?;
        report.push(
            CASE,
            format!("under {executor}, the C compiler a build script runs dates its output at the one build time"),
            STAMPED,
            stamped(&outputs[unit])?,
        );
    }
    Ok(())
}

/// what the script run at `output` set [`VARIABLE`] to, read from the directives it recorded.
fn stamped(output: &Path) -> Result<String, HarnessError> {
    let directives = shikumi_rust_builder::recorded_from(output, output)
        .map_err(|error| HarnessError::Usage(format!("the stamp's script run: {error}")))?;
    directives
        .iter()
        .find_map(|directive| match directive {
            Directive::Env(name, value) if name == VARIABLE => Some(value.clone()),
            _ => None,
        })
        .ok_or_else(|| HarnessError::Usage(format!("the stamp's script run set no {VARIABLE}")))
}

/// writes the workspace, with the run's salt in its package so every run builds afresh.
async fn write(root: &Path, salt: &str) -> Result<(), HarnessError> {
    let (root, salt) = (root.to_owned(), salt.to_owned());
    shikumi_parallel::blocking(move || {
        for (path, contents) in WORKSPACE
            .iter()
            .map(|&(path, contents)| (path, contents.to_owned()))
            .chain([("stamp/salt", salt)])
        {
            let target: PathBuf = root.join(path);
            let parent = target.parent().expect("a file is in a directory");
            std::fs::create_dir_all(parent).map_err(io(parent))?;
            std::fs::write(&target, contents).map_err(io(&target))?;
        }
        Ok::<_, HarnessError>(())
    })
    .await
}
