//! late adds against a real daemon: a staged copy whose bytes changed after it was recorded
//! pending is refused by the store, which is the only check between such a copy and an output the
//! store would accept, so the owner discards it and every pending path above it; and a build whose
//! executables can't be put in the worktree warns, succeeds and still hands its last adds over, so
//! a collection right after it takes nothing they need and the next build reuses everything.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{References, StorePath};
use shikumi_engine::{Choice, Discarded};
use shikumi_outputs::Generations;
use shikumi_state::{Database, Pending, Staged};
use shikumi_trace::Trace;
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> HarnessError + '_ {
    move |error| HarnessError::Usage(format!("{}: {error}", path.display()))
}

/// a staged copy: a directory holding `file` with `contents`, recorded under the NAR it has now.
fn staged(
    context: &Context<'_>,
    at: &Path,
    base: &str,
    contents: &str,
    references: &[StorePath],
) -> Result<Pending, HarnessError> {
    std::fs::create_dir_all(at).map_err(io(at))?;
    let file = at.join("file");
    std::fs::write(&file, contents).map_err(io(&file))?;
    let mut hashing = shikumi_derivation::Hashing::new(std::io::sink());
    shikumi_derivation::dump_into(at, &mut hashing).map_err(io(at))?;
    let (nar_hash, nar_size, _) = hashing.finish();
    let name = context.salt.name(base)?;
    let address = context.dir.source_address(
        &name,
        nar_hash,
        References::new(references.iter().cloned().collect()),
    )?;
    Ok(Pending {
        path: address.path().clone(),
        nar_hash,
        nar_size,
        references: references.to_vec(),
        staged: Staged::Output(at.to_owned()),
    })
}

/// the refusal case, through `store`: a changed copy, a copy above it and an unchanged control, all
/// pending for one worktree, which an owner then adds.
pub(crate) async fn refusal<T: StoreTransport + Send + Sync + 'static>(
    store: Arc<T>,
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("late-{}", context.salt.as_str()));
    let roots = work.join("roots");
    let pending = work.join("pending");
    let generations = Generations::new(&roots, NonZeroUsize::MIN);
    generations.begin_pending().map_err(io(&roots))?;
    let database = Database::open(&work.join("state.sqlite"))?;
    let changed = staged(
        context,
        &pending.join("changed"),
        "late-changed",
        "as recorded\n",
        &[],
    )?;
    let above = staged(
        context,
        &pending.join("above"),
        "late-above",
        &format!("uses {}\n", context.dir.display(&changed.path)),
        std::slice::from_ref(&changed.path),
    )?;
    let control = staged(
        context,
        &pending.join("control"),
        "late-control",
        "unchanged\n",
        &[],
    )?;
    // the change a user's program, or a crash part way through a write, leaves.
    let file = pending.join("changed").join("file");
    std::fs::write(&file, "changed after it was recorded\n").map_err(io(&file))?;
    let paths = [
        changed.path.clone(),
        above.path.clone(),
        control.path.clone(),
    ];
    let rows = vec![changed, above, control];
    let at = roots.clone();
    database
        .write_blocking(move |write| write.record_pending(&at, &rows))
        .await?;
    let owner = shikumi_engine::Owner::hold(
        store.clone(),
        database,
        context.dir.clone(),
        &roots,
        vec![work.join("handing")],
    )
    .await
    .map_err(engine_error)?;
    let ingested = owner
        .run(&Trace::start(), &mut shikumi_trace::Chain::start())
        .await
        .map_err(engine_error)?;
    let why = |path: &StorePath| {
        ingested
            .added
            .discarded
            .iter()
            .find(|discard| discard.path == *path)
            .map(|discard| discard.why.clone())
    };
    let named = |found: Option<Discarded>| match found {
        Some(Discarded::Refused(_)) => "refused".to_owned(),
        Some(Discarded::Under(below)) if below == paths[0] => "discarded under it".to_owned(),
        Some(other) => format!("discarded: {other}"),
        None => "not discarded".to_owned(),
    };
    report.push(
        "late-refusal",
        "a staged copy that changed after it was recorded",
        "refused",
        named(why(&paths[0])),
    );
    report.push(
        "late-refusal",
        "a pending path that refers to it",
        "discarded under it",
        named(why(&paths[1])),
    );
    let valid = store.query_valid(&paths).await?;
    let held = |path: &StorePath| {
        if valid.contains(path) {
            "in the store".to_owned()
        } else {
            "not in the store".to_owned()
        }
    };
    report.push(
        "late-refusal",
        "the changed copy's path",
        "not in the store",
        held(&paths[0]),
    );
    report.push(
        "late-refusal",
        "an unchanged copy beside it",
        "in the store",
        held(&paths[2]),
    );
    drop(ingested);
    Ok(())
}

/// a test that reads all of a blob linked into its executable, so the linker keeps it.
const BLOB_TEST: &str = r#"#[cfg(test)]
mod blob {
    #[test]
    fn holds_its_blob() {
        assert_eq!(std::hint::black_box(include_bytes!("blob.bin")).len(), 16 << 20);
    }
}
"#;

/// 16 MiB that don't repeat in any short stretch, so nothing along the way makes them smaller,
/// different for each `seed`.
fn blob_bytes(seed: u64) -> Vec<u8> {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15 ^ (seed + 1);
    (0..16 << 20)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state.to_le_bytes()[0]
        })
        .collect()
}

/// whether `warning` is one late-unplaced plants: an executable that couldn't be put in the place
/// it made unwritable. one that couldn't be put there for another reason, such as a full disk,
/// isn't the case's, and fails it.
fn unplaceable(warning: &str) -> bool {
    warning.contains("isn't at") && warning.contains("Permission denied")
}

/// the end-to-end case through the Rust backend's whole build over `socket`: nothing can be made in
/// the worktree's place for executables, so none can be put there, and the build's owner is this
/// harness's own `ingest`.
pub(crate) async fn unplaced(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("unplaced-{}", context.salt.as_str()));
    let root = work.join("ws");
    let salt = format!("unplaced-{}", context.salt.as_str());
    crate::rust::workspace(&root, &salt, toolchain).await?;
    // every test executable holds a blob, large enough that whichever links last is still being
    // added when the units are done, so the build hands an executable over.
    let crates = root.join("crates");
    let mut blobs = Vec::new();
    let mut entries = tokio::fs::read_dir(&crates).await.map_err(io(&crates))?;
    while let Some(krate) = entries.next_entry().await.map_err(io(&crates))? {
        let src = krate.path().join("src");
        let lib = src.join("lib.rs");
        let text = tokio::fs::read_to_string(&lib).await.map_err(io(&lib))?;
        tokio::fs::write(&lib, format!("{text}\n{BLOB_TEST}"))
            .await
            .map_err(io(&lib))?;
        blobs.push(src.join("blob.bin"));
    }
    // the integration test executable holds its crate's blob too.
    let runtime = crates
        .join(crate::rust::first_crate(&root)?)
        .join("tests")
        .join("runtime.rs");
    let text = tokio::fs::read_to_string(&runtime)
        .await
        .map_err(io(&runtime))?;
    let held = BLOB_TEST.replace("\"blob.bin\"", "\"../src/blob.bin\"");
    tokio::fs::write(&runtime, format!("{text}\n{held}"))
        .await
        .map_err(io(&runtime))?;
    let bin = root.join(".shikumi").join("bin");
    // a directory nothing can be made in, so every install there fails while the build can
    // still read it.
    tokio::fs::create_dir_all(&bin).await.map_err(io(&bin))?;
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o555);
    tokio::fs::set_permissions(&bin, mode)
        .await
        .map_err(io(&bin))?;
    let owner = std::env::current_exe().map_err(|error| HarnessError::Usage(error.to_string()))?;
    let request = |trace: PathBuf| shikumi_rust::Request {
        manifest: root.join("Cargo.toml"),
        selection: shikumi_rust::Selection::Tests,
        toolchain: toolchain.clone(),
        socket: socket.to_owned(),
        choice: Choice::Edit,
        slots: NonZeroUsize::new(4).expect("four isn't zero"),
        keep: NonZeroUsize::new(2).expect("two isn't zero"),
        trace: Some(trace),
        rust_project: None,
        owner: Some(owner.clone()),
        interrupt: None,
    };
    // whether an executable's output is still being added when the units are done is still the
    // daemon's timing, so the case builds again with new blobs until a build hands one over,
    // whose install fails and says so, a few times at most; what it checks rests only on that
    // build.
    let unplaced = |built: &shikumi_rust::Report| {
        built.pending > 0 && built.warnings.iter().any(|warning| unplaceable(warning))
    };
    let mut handed = None;
    for attempt in 0..8_u64 {
        // new blobs give every test executable new bytes, so each build links them all again.
        let bytes = blob_bytes(attempt);
        for blob in &blobs {
            tokio::fs::write(blob, &bytes).await.map_err(io(blob))?;
        }
        let built = shikumi_rust::build(request(work.join(format!("build-{attempt}.trace"))))
            .await
            .map_err(engine_error)?;
        eprintln!(
            "late-unplaced: build {attempt} handed {} paths over, warned {:?}",
            built.pending, built.warnings
        );
        report.warned(
            "late-unplaced",
            format!("warnings from build {attempt} but the executables it couldn't place"),
            &built.warnings,
            unplaceable,
        );
        if unplaced(&built) {
            handed = Some(built);
            break;
        }
    }
    let Some(built) = handed else {
        report.push(
            "late-unplaced",
            "a build that hands an executable over and warns it isn't placed, in eight tries",
            "handed over",
            "never handed over",
        );
        return Ok(());
    };
    let in_bin = built
        .executables
        .iter()
        .filter(|executable| executable.path.starts_with(&bin))
        .count();
    report.push(
        "late-unplaced",
        "executables put where they can't go",
        "none, each at its store path",
        if in_bin == 0 {
            "none, each at its store path".to_owned()
        } else {
            format!("{in_bin} of them")
        },
    );
    drop(built);
    // a collection while the owner may still be adding what the build handed it.
    crate::roots::collect(report).await?;
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    let next = shikumi_rust::build(request(work.join("next.trace")))
        .await
        .map_err(engine_error)?;
    report.push(
        "late-unplaced",
        "units the next build ran after the collection",
        "0",
        next.ran.to_string(),
    );
    report.warned(
        "late-unplaced",
        "warnings from the next build",
        &next.warnings,
        |_| false,
    );
    report.push(
        "late-unplaced",
        "pending paths the next build found discarded",
        "none",
        if next
            .warnings
            .iter()
            .any(|warning| warning.contains("was pending"))
        {
            "some".to_owned()
        } else {
            "none".to_owned()
        },
    );
    drop(next);
    // the next build's own owner, if it started one, is done before the run's collection.
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    Ok(())
}
