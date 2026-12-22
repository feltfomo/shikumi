//! whether a warm build's output that differs from a fresh build's of the same source costs
//! Shikumi a cutoff, at ripgrep e7b0f89. that's the parent of 61a9fd8229, whose comment edit to
//! grep-searcher leaves grep_printer's warm `.rmeta` different from a fresh one under Cargo. the
//! workspace is built cold and seeded, the edit built warm, and the edited source built fresh by
//! the derivation executor, the one whose outputs are built. a unit's output is content-addressed,
//! so two builds' outputs differ exactly where their paths do.
//!
//! the case holds that both builds plan the same units. a warm output that differs from the fresh
//! one makes each dependent's action differ from the one a byte-equal output would give, so a
//! build that takes the fresh output in its place, as confirmation does, runs those dependents
//! again. the case notes each such output and its dependents, since what to do about that cost is
//! the design of a seeded output's replacement, which isn't built yet.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_engine::{Choice, Plan};
use shikumi_rust::{RustPlan, Selection, Toolchain};
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;
use crate::rust::{build, io, rust_engine, sessions_of, work_dir};

const CASE: &str = "warm-rmeta";

/// the file 61a9fd8229 edits, from the workspace's root, and its two comment fixes.
const EDITED: &str = "crates/searcher/src/searcher/mod.rs";
const BEFORE: &str = "immediately quick without searching anything";
const AFTER: &str = "immediately quit without searching anything";

/// the fixture as the VM has it: ripgrep's source, and its registry crates, as Cargo's directory
/// source and as a directory of links to their `.crate` files in the store.
#[derive(Debug)]
pub(crate) struct Ripgrep<'a> {
    pub(crate) source: &'a Path,
    pub(crate) vendor: &'a Path,
    pub(crate) crates: &'a Path,
}

pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    ripgrep: &Ripgrep<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = work_dir(context, CASE, toolchain);
    let (warm_root, fresh_root) = (work.join("warm/ripgrep"), work.join("fresh/ripgrep"));
    for root in [&warm_root, &fresh_root] {
        checkout(ripgrep, root).await?;
    }

    let warm_work = work.join("warm/engine");
    crate::rust::bring(&warm_work, crates(context, ripgrep.crates)?).await?;
    let warm = rust_engine(
        store,
        &warm_work,
        Choice::Edit,
        Some(sessions_of(&warm_work, &warm_root)),
    )
    .await?;
    build(&warm, plan(context, toolchain, &warm_root).await?).await?;
    edit(&warm_root).await?;
    edit(&fresh_root).await?;
    let warm_plan = plan(context, toolchain, &warm_root).await?;
    let warmed = build(&warm, warm_plan.clone()).await?;
    let fresh = rust_engine(store, &work.join("fresh/engine"), Choice::Derivations, None).await?;
    let fresh_plan = plan(context, toolchain, &fresh_root).await?;
    let freshly = build(&fresh, fresh_plan.clone()).await?;

    let by_name = |plan: &RustPlan, built: &[shikumi_engine::Produced]| {
        plan.units()
            .iter()
            .zip(built)
            .map(|(unit, produced)| (unit.name.clone(), produced.output.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let (warm_outputs, fresh_outputs) = (
        by_name(&warm_plan, &warmed.units),
        by_name(&fresh_plan, &freshly.units),
    );
    report.push(
        CASE,
        "both builds plan the same units",
        names(&warm_outputs),
        names(&fresh_outputs),
    );
    let differing: BTreeSet<&String> = warm_outputs
        .iter()
        .filter(|(name, output)| {
            fresh_outputs
                .get(*name)
                .is_some_and(|fresh| fresh != *output)
        })
        .map(|(name, _)| name)
        .collect();
    let printer: Vec<&String> = warm_outputs
        .keys()
        .filter(|name| name.contains("grep_printer") || name.contains("grep-printer"))
        .collect();
    report.note(
        CASE,
        "grep_printer's units whose warm output differs from the fresh one",
        printer
            .iter()
            .filter(|name| differing.contains(*name))
            .map(|name| name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    );
    // each differing unit's dependents in the plan, which a byte-equal output would have left
    // alone.
    let dependents = dependents(&warm_plan);
    let costly: Vec<String> = differing
        .iter()
        .filter_map(|name| {
            let reached = dependents.get(name.as_str())?;
            (!reached.is_empty()).then(|| {
                format!(
                    "{name}, whose dependents {} run again",
                    reached.iter().cloned().collect::<Vec<_>>().join(", ")
                )
            })
        })
        .collect();
    report.note(
        CASE,
        "warm outputs that differ from the fresh build's, with the dependents a replacement runs again",
        if costly.is_empty() {
            "none".to_owned()
        } else {
            costly.join("; ")
        },
    );
    Ok(())
}

/// the unit names in `outputs`, one a line.
fn names(outputs: &BTreeMap<String, shikumi_derivation::StorePath>) -> String {
    outputs.keys().cloned().collect::<Vec<_>>().join("\n")
}

/// each unit's direct dependents in `plan`, by name.
fn dependents(plan: &RustPlan) -> BTreeMap<String, BTreeSet<String>> {
    let units = plan.units();
    let mut dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for unit in units {
        for &dependency in &unit.inputs {
            dependents
                .entry(units[dependency].name.clone())
                .or_default()
                .insert(unit.name.clone());
        }
    }
    dependents
}

/// the workspace's default targets, as `shikumi build` plans them, run from the workspace.
async fn plan(
    context: &Context<'_>,
    toolchain: &Toolchain,
    root: &Path,
) -> Result<Arc<RustPlan>, HarnessError> {
    let plan = shikumi_rust::plan(
        context.dir,
        toolchain,
        &root.join("Cargo.toml"),
        Selection::Default,
        Choice::Edit,
        &shikumi_rust::Caller::current()
            .map_err(engine_error)?
            .at(root),
        (&Trace::start(), &shikumi_rust::Machine::here().boot),
    )
    .await
    .map_err(engine_error)?;
    Ok(Arc::new(plan))
}

/// each `.crate` file the links in `dir` name, beside its store path, which is the one Shikumi's
/// download of it has.
fn crates(
    context: &Context<'_>,
    dir: &Path,
) -> Result<Vec<(shikumi_derivation::StorePath, PathBuf)>, HarnessError> {
    std::fs::read_dir(dir)
        .map_err(io(dir))?
        .map(|entry| {
            let link = entry.map_err(io(dir))?.path();
            let file = std::fs::read_link(&link).map_err(io(&link))?;
            let path = context.dir.parse(&file.to_string_lossy())?;
            Ok((path, file))
        })
        .collect()
}

/// a writable copy of ripgrep's source at `root`, its config also pointing Cargo at the vendored
/// crates, so planning resolves offline.
async fn checkout(ripgrep: &Ripgrep<'_>, root: &Path) -> Result<(), HarnessError> {
    let (source, vendor, root) = (
        ripgrep.source.to_owned(),
        ripgrep.vendor.to_owned(),
        root.to_owned(),
    );
    shikumi_parallel::blocking(move || {
        copy(&source, &root)?;
        let config = root.join(".cargo/config.toml");
        let mut text = std::fs::read_to_string(&config).map_err(io(&config))?;
        text.push_str(&format!(
            "\n[source.crates-io]\nreplace-with = \"vendored\"\n\n[source.vendored]\ndirectory = \"{}\"\n",
            vendor.display()
        ));
        std::fs::write(&config, text).map_err(io(&config))
    })
    .await
}

/// 61a9fd8229's edit, both comment fixes, refused unless both are made.
async fn edit(root: &Path) -> Result<(), HarnessError> {
    let path = root.join(EDITED);
    shikumi_parallel::blocking(move || {
        let text = std::fs::read_to_string(&path).map_err(io(&path))?;
        if text.matches(BEFORE).count() != 2 {
            return Err(engine_error(format!(
                "{} doesn't hold 61a9fd8229's two comments to fix",
                path.display()
            )));
        }
        std::fs::write(&path, text.replace(BEFORE, AFTER)).map_err(io(&path))
    })
    .await
}

/// `from`'s tree copied to `to`, every file and directory writable by its owner.
fn copy(from: &Path, to: &Path) -> Result<(), HarnessError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(to).map_err(io(to))?;
    for entry in std::fs::read_dir(from).map_err(io(from))? {
        let entry = entry.map_err(io(from))?;
        let (source, target): (PathBuf, PathBuf) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type().map_err(io(&source))?;
        if kind.is_dir() {
            copy(&source, &target)?;
        } else if kind.is_symlink() {
            let link = std::fs::read_link(&source).map_err(io(&source))?;
            std::os::unix::fs::symlink(link, &target).map_err(io(&target))?;
        } else {
            std::fs::copy(&source, &target).map_err(io(&target))?;
            let mut permissions = std::fs::metadata(&target)
                .map_err(io(&target))?
                .permissions();
            permissions.set_mode(permissions.mode() | 0o200);
            std::fs::set_permissions(&target, permissions).map_err(io(&target))?;
        }
    }
    Ok(())
}
