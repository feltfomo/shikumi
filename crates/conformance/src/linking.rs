//! what links against a library that rebuilt, each case saying what it holds where it's made. each
//! builds a workspace of its own in the owned sandbox, with the toolchain it's given.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_engine::{Choice, Plan};
use shikumi_rust::{RustPlan, Toolchain};
use shikumi_state::Database;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;
use crate::rust::{
    append, first_error, io, lock, plan, rust_engine, sessions_of, three_crates, work_dir,
    write_files,
};

/// the case a library's rebuild reports under.
const PATHS: &str = "rust-stable-paths";

/// the case a pair split across two compiles reports under.
const PAIRS: &str = "rust-whole-pairs";

pub(crate) async fn run<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    stable_paths(&store, context, toolchain, report).await?;
    whole_pairs(&store, context, toolchain, report).await
}

/// a library whose private function's body an edit changes, so it rebuilds at a new store path with
/// the same interface, and an executable of many modules linking it. rustc hashes every
/// dependency's path into each codegen unit of a crate that links when debug info is on, and the
/// dev profile has it on (`used_crate_source`, read through
/// `collect_debugger_visualizers_transitive`, `rustc_codegen_ssa/src/base.rs`, at 1.99.0 and
/// 1.100.0). with each library named at a path keyed by its unit, the executable's session keeps
/// the codegen units the edit didn't reach.
async fn stable_paths<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = work_dir(context, PATHS, toolchain);
    let root = work.join("ws");
    let mut main = String::new();
    for module in 0..16 {
        main.push_str(&format!(
            "mod m{module} {{\n    #[inline(never)]\n    pub fn f(x: u64) -> u64 {{\n        x.wrapping_mul({}) ^ {module}\n    }}\n}}\n",
            module + 3
        ));
    }
    main.push_str("fn main() {\n    let mut x = hub::hub();\n");
    for module in 0..16 {
        main.push_str(&format!("    x = m{module}::f(x);\n"));
    }
    main.push_str("    println!(\"{x}\");\n}\n");
    write_files(
        &root,
        vec![
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"3\"\nmembers = [\"hub\", \"app\"]\n".to_owned(),
            ),
            (
                "hub/Cargo.toml",
                "[package]\nname = \"hub\"\nversion = \"0.1.0\"\nedition = \"2024\"\n".to_owned(),
            ),
            (
                "hub/src/lib.rs",
                "pub fn hub() -> u64 {\n    private()\n}\n\n#[inline(never)]\nfn private() -> u64 {\n    1\n}\n"
                    .to_owned(),
            ),
            ("hub/salt", context.salt.as_str().to_owned()),
            (
                "app/Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nhub = { path = \"../hub\" }\n"
                    .to_owned(),
            ),
            ("app/src/main.rs", main),
        ],
    )
    .await?;
    lock(toolchain, &root).await?;
    let engine_dir = work.join("engine");
    let sessions = sessions_of(&engine_dir, &root);
    let slots = sessions.dir.clone();
    let engine = rust_engine(store, &engine_dir, Choice::Edit, Some(sessions)).await?;
    build(&engine, plan(context, toolchain, &root).await?).await?;
    let before = objects(&slots, "app").await?;
    let lib = root.join("hub/src/lib.rs");
    let text = std::fs::read_to_string(&lib).map_err(io(&lib))?;
    std::fs::write(&lib, text.replace("    1\n}", "    2\n}")).map_err(io(&lib))?;
    build(&engine, plan(context, toolchain, &root).await?).await?;
    let after = objects(&slots, "app").await?;
    let kept = after.iter().filter(|inode| before.contains(inode)).count();
    report.note(
        PATHS,
        "the executable's codegen units, before and after the library rebuilt",
        format!("{} and {}, {kept} kept", before.len(), after.len()),
    );
    // only `main` calls the library, so a stable path leaves the units of the sixteen modules as
    // they were, most of the executable's. at the library's store path every unit is made again
    // and none is kept.
    report.push(
        PATHS,
        "codegen units of an executable its library's rebuild at a new store path left in its session",
        "more than half of them",
        if after.is_empty() {
            "none, with no session".to_owned()
        } else if kept * 2 > after.len() {
            "more than half of them".to_owned()
        } else {
            format!("{kept} of {}", after.len())
        },
    );
    Ok(())
}

/// a library `a`, a library `b` compiled against `a`'s metadata, and an executable linking both.
/// a comment-only edit to `a` builds seeded, and rustc keeps `a`'s earlier metadata, whose crate
/// hash at 1.100.0 covers the source as it was. then `a`'s codegen output is lost, with the
/// worktree's sessions, as a store collection or a cache bound can take one output of a pair. on
/// its own, the codegen unit would run from an empty start beside the metadata unit's found
/// output. the executable would then link that rlib with `b`, built against the other metadata,
/// which rustc refuses (E0460). the pair runs as one instead, and the executable links.
async fn whole_pairs<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &Context<'_>,
    toolchain: &Toolchain,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = work_dir(context, PAIRS, toolchain);
    let root = work.join("ws");
    three_crates(
        &root,
        context,
        "pub fn a() -> u64 {\n    41\n}\n".to_owned(),
        toolchain,
    )
    .await?;
    let engine_dir = work.join("engine");
    let sessions = sessions_of(&engine_dir, &root);
    let slots = sessions.dir.clone();
    let engine = rust_engine(store, &engine_dir, Choice::Edit, Some(sessions)).await?;
    build(&engine, plan(context, toolchain, &root).await?).await?;
    append(
        &root.join("a/src/lib.rs"),
        "// a trailing comment\n".to_owned(),
    )
    .await?;
    let edited = plan(context, toolchain, &root).await?;
    let seeded = build(&engine, edited.clone()).await?;
    // `a`'s codegen output goes from both indexes, as a lost output's entries go when a build
    // finds it gone, and the worktree's sessions go with it.
    let codegen = edited
        .units()
        .iter()
        .position(|unit| unit.name == "a-0.1.0-codegen")
        .ok_or_else(|| HarnessError::Usage("the plan has no codegen unit for a".to_owned()))?;
    let inputs: Vec<_> = edited.units()[codegen]
        .inputs
        .iter()
        .map(|&input| seeded[input].clone())
        .collect();
    let action = edited.action(codegen, &inputs).map_err(engine_error)?;
    let derivation = action
        .derivation(context.dir)
        .map_err(|error| HarnessError::Usage(format!("a's codegen derivation: {error}")))?
        .path()
        .clone();
    let output = seeded[codegen].clone();
    let key = edited.source_reads_key(codegen, &inputs, &action);
    let database = Database::open(&engine_dir.join("state.sqlite"))?;
    database
        .write_blocking(move |write| {
            write.forget_actions(&[(derivation, output.clone())])?;
            match key {
                Some(key) => write.forget_source_reads(&[(key, output)]),
                None => Ok(()),
            }
        })
        .await?;
    let removed = slots.clone();
    shikumi_parallel::blocking(move || shikumi_tree::remove_tree(&removed))
        .await
        .map_err(io(&slots))?;
    let built = build(&engine, edited).await;
    report.push(
        PAIRS,
        "a build after a library's codegen output was lost beside its found metadata, with no session left",
        "built",
        match built {
            Ok(_) => "built".to_owned(),
            Err(error) => first_error(&error.to_string()),
        },
    );
    Ok(())
}

/// builds `plan` with `engine`, and gives each unit's output in plan order.
async fn build<T: StoreTransport + Send + Sync + 'static>(
    engine: &shikumi_engine::Engine<T>,
    plan: Arc<RustPlan>,
) -> Result<Vec<shikumi_derivation::StorePath>, HarnessError> {
    let built = crate::rust::build(engine, plan).await?;
    Ok(built.units.iter().map(|unit| unit.output.clone()).collect())
}

/// the inodes of the object files in the newest finished session of crate `name` among the
/// worktree's `slots`. a codegen unit rustc kept from its session is the session's file, linked,
/// so its inode stays. rustc 1.99.0 keeps the session before the newest beside it, whose own files
/// would read as kept. so only the newest is read, as rustc picks it. that's by the time in its
/// name, `s-<time>-<random>-<hash>`, base 36, with a session still `-working` passed over
/// (`rustc_incremental/src/persist/fs.rs`, `extract_timestamp_from_session_dir`, at 1.99.0 and
/// 1.100.0).
async fn objects(slots: &Path, name: &str) -> Result<HashSet<u64>, HarnessError> {
    let (slots, prefix) = (slots.to_owned(), format!("{name}-"));
    shikumi_parallel::blocking(move || {
        let listed = |dir: &Path| -> Result<Vec<std::fs::DirEntry>, HarnessError> {
            std::fs::read_dir(dir)
                .map_err(io(dir))?
                .map(|entry| entry.map_err(io(dir)))
                .collect()
        };
        let mut newest: Option<(u128, PathBuf)> = None;
        for slot in listed(&slots)? {
            let session = slot.path().join("session");
            if !session.is_dir() {
                continue;
            }
            for krate in listed(&session)? {
                if !krate.file_name().to_string_lossy().starts_with(&prefix) {
                    continue;
                }
                let path = krate.path();
                if let Some((time, found)) =
                    shikumi_rust_builder::newest_finished(&path).map_err(io(&path))?
                    && newest.as_ref().is_none_or(|(at, _)| time > *at)
                {
                    newest = Some((time, found));
                }
            }
        }
        let mut inodes = HashSet::new();
        if let Some((_, session)) = newest {
            for entry in listed(&session)? {
                let path = entry.path();
                if path.extension().is_some_and(|extension| extension == "o") {
                    inodes.insert(entry.metadata().map_err(io(&path))?.ino());
                }
            }
        }
        Ok::<_, HarnessError>(inodes)
    })
    .await
}
