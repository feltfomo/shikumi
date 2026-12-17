//! the case of a workspace built in two worktrees at different paths, whose build script prints
//! paths of the place it runs in, as crates that generate bindings print include and link paths.
//! the second's units get the same outputs as the first's, unit by unit, the script's run and
//! everything downstream of what it printed included. so nothing of either worktree's path
//! reaches a derivation.

use std::path::Path;
use std::sync::Arc;

use shikumi_engine::{Choice, Plan};
use shikumi_rust::Toolchain;
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;
use crate::rust::{lock, plan, rust_engine, write_files};

/// the case every check here reports under.
const CASE: &str = "rust-worktree-paths";

/// the workspace. one crate's build script prints where it runs: its package's manifest
/// directory into a variable its crate compiles in, and its output directory as a link-search
/// path, which the crate reads too. another crate reads the first. the script writes no file
/// naming its output's own path, since the engine refuses an output that refers to itself unless
/// nothing reads it.
const WORKSPACE: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"paths\", \"user\"]\n",
    ),
    (
        "paths/Cargo.toml",
        "[package]\nname = \"paths\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    ),
    (
        "paths/build.rs",
        "fn main() {\n    let dir = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    println!(\"cargo:rustc-env=SHIKUMI_CONFORMANCE_MANIFEST_DIR={dir}\");\n    println!(\"cargo:rustc-link-search=native={out}\");\n    println!(\"cargo:rerun-if-changed=build.rs\");\n}\n",
    ),
    (
        "paths/src/lib.rs",
        "pub const DIR: &str = env!(\"SHIKUMI_CONFORMANCE_MANIFEST_DIR\");\npub const OUT: &str = env!(\"OUT_DIR\");\n",
    ),
    (
        "user/Cargo.toml",
        "[package]\nname = \"user\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\npaths = { path = \"../paths\" }\n",
    ),
    (
        "user/src/lib.rs",
        "pub fn printed() -> (&'static str, &'static str) {\n    (paths::DIR, paths::OUT)\n}\n",
    ),
];

pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("worktree-paths-{}", context.salt.as_str()));
    let salt = context.salt.as_str();
    // the first worktree, a second at a path of another length, and a planted third whose
    // script package holds one file the others don't, so its units have to differ and a
    // comparison that can't tell outputs apart doesn't pass.
    let first = work.join("ws");
    let second = work.join("worktrees").join("another-one").join("ws");
    let planted = work.join("planted").join("ws");
    write(&first, salt, None).await?;
    write(&second, salt, None).await?;
    write(&planted, salt, Some("a file only this copy holds\n")).await?;
    for root in [&first, &second, &planted] {
        lock(toolchain, root).await?;
    }
    let engine = rust_engine(&store, &work.join("engine"), Choice::Edit, None).await?;
    let outputs = |root: &'_ Path| {
        let engine = &engine;
        let root = root.to_owned();
        async move {
            let plan = plan(context, toolchain, &root).await?;
            let built = engine
                .build(
                    plan.clone(),
                    &Arc::new(Trace::start()),
                    shikumi_trace::Chain::start(),
                )
                .await
                .map_err(engine_error)?;
            let named: Vec<(String, String)> = plan
                .units()
                .iter()
                .zip(&built.units)
                .map(|(unit, built)| (unit.name.clone(), built.output.base_name().to_owned()))
                .collect();
            Ok::<_, HarnessError>(named)
        }
    };
    let in_first = outputs(&first).await?;
    let in_second = outputs(&second).await?;
    report.push(
        CASE,
        "units whose outputs differ between the workspace in two worktrees",
        "none",
        Differing::of(&in_first, &in_second).to_string(),
    );
    let in_planted = outputs(&planted).await?;
    report.push(
        CASE,
        "a copy whose script package holds one more file has units whose outputs differ",
        "some",
        match Differing::of(&in_first, &in_planted) {
            Differing::None => "none",
            Differing::OtherUnits | Differing::Units(_) => "some",
        },
    );
    Ok(())
}

/// how one build's units' outputs compare with another's, unit by unit.
enum Differing<'a> {
    /// the two builds named different units.
    OtherUnits,
    None,
    /// the units whose outputs differ.
    Units(Vec<&'a str>),
}

impl<'a> Differing<'a> {
    fn of(first: &'a [(String, String)], other: &[(String, String)]) -> Self {
        if first.len() != other.len() {
            return Self::OtherUnits;
        }
        let units: Vec<&str> = first
            .iter()
            .zip(other)
            .filter(|(a, b)| a != b)
            .map(|((name, _), _)| name.as_str())
            .collect();
        if units.is_empty() {
            Self::None
        } else {
            Self::Units(units)
        }
    }
}

impl std::fmt::Display for Differing<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OtherUnits => f.write_str("other units"),
            Self::None => f.write_str("none"),
            Self::Units(units) => f.write_str(&units.join(", ")),
        }
    }
}

/// the workspace at `root`, salted for the run, with `planted` as one more file of the script's
/// package where it's given.
async fn write(root: &Path, salt: &str, planted: Option<&str>) -> Result<(), HarnessError> {
    let files = WORKSPACE
        .iter()
        .map(|&(path, contents)| (path, contents.to_owned()))
        .chain([("paths/salt", salt.to_owned())])
        .chain(planted.map(|planted| ("paths/planted.txt", planted.to_owned())))
        .collect();
    write_files(root, files).await
}
