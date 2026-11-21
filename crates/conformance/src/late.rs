//! late adds against a real daemon: a staged copy whose bytes changed after it was recorded
//! pending is refused by the store, which is the only check between such a copy and an output the
//! store would accept, so the owner discards it and every pending path above it; a build whose
//! executables can't be put in the worktree warns, succeeds and still hands its last adds over, so
//! a collection right after it takes nothing they need and the next build reuses everything; a
//! collection held into the window between a build's return and its owner's hold takes nothing
//! the build held; one after an owner killed before its hold takes nothing the build printed; and
//! a build whose owner can't start does the owner's work before it returns.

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

/// the log a worktree's owners write to, read on from where a case last read it. an owner writes
/// there what went wrong, a refused keep or publish among it, and otherwise only the count of
/// what the sessions it was handed reused, which ends with [`shikumi_rust::cli::HANDED_REUSE`].
struct OwnerLog {
    path: PathBuf,
    read: usize,
}

impl OwnerLog {
    fn of(generations: &Generations) -> Self {
        Self {
            path: shikumi_rust::owner_log(generations.dir()),
            read: 0,
        }
    }

    /// the lines owners wrote since the last read, but the counts. a log that started again past
    /// its size is read from its start.
    fn since(&mut self) -> Result<Vec<String>, HarnessError> {
        let text = match std::fs::read(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(io(&self.path)(error)),
        };
        let from = if text.len() < self.read { 0 } else { self.read };
        self.read = text.len();
        Ok(String::from_utf8_lossy(&text[from..])
            .lines()
            .filter(|line| {
                !line.trim().is_empty() && !line.ends_with(shikumi_rust::cli::HANDED_REUSE)
            })
            .map(str::to_owned)
            .collect())
    }

    /// a check that `owner`, the owner of a case's build, said nothing went wrong since the last
    /// check but what the case plants: a build hands its keeps and publishes to its owner, so a
    /// refusal of one lands here and nowhere the build's own warnings reach.
    fn checked(
        &mut self,
        report: &mut Report,
        case: &str,
        owner: &str,
        planted: impl Fn(&str) -> bool,
    ) -> Result<(), HarnessError> {
        let said = self.since()?;
        report.warned(
            case,
            format!("what the {owner}'s owner said went wrong"),
            &said,
            planted,
        );
        Ok(())
    }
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
        // the case's own salt names each path, so the store lacks it, as a build that held it
        // would know.
        held: true,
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

/// beside a case's workspace, a file whose presence holds back the owner this harness runs for
/// that workspace, before it takes temporary roots of its own.
const HELD_BACK: &str = "owner-held-back";

/// beside a case's workspace, a file whose presence makes the owner this harness runs for that
/// workspace exit at once, as one killed before its hold would leave things.
const KILLED: &str = "owner-killed";

/// whether the owner this harness runs for the workspace at `worktree` is to exit before it
/// does anything, as a case asks to see what an owner killed before its hold leaves.
pub(crate) fn killed(worktree: &Path) -> bool {
    worktree
        .parent()
        .is_some_and(|work| work.join(KILLED).exists())
}

/// how long an owner waits to be let go before it gives up, longer than any case's build.
const HELD_BACK_FOR: std::time::Duration = std::time::Duration::from_secs(600);

/// waits, as the owner this harness runs for the workspace at `worktree`, until the case that
/// built it lets it go on: a case holds it back to collect in the window between a build's return
/// and its owner's hold. an owner of a workspace no case holds back goes on at once.
pub(crate) fn held_back(worktree: &Path) -> Result<(), HarnessError> {
    let Some(work) = worktree.parent() else {
        return Ok(());
    };
    let marker = work.join(HELD_BACK);
    let deadline = std::time::Instant::now() + HELD_BACK_FOR;
    while marker.exists() {
        if std::time::Instant::now() > deadline {
            return Err(HarnessError::Usage(format!(
                "{} was never removed",
                marker.display()
            )));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(())
}

/// a request for the Rust backend's whole build of the workspace at `root` over `socket`, tests
/// and all, whose owner is `owner`, writing its trace to `trace`.
fn rust_build(
    root: &Path,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    owner: &Path,
    trace: PathBuf,
) -> shikumi_rust::Request {
    shikumi_rust::Request {
        manifest: root.join("Cargo.toml"),
        selection: shikumi_rust::Selection::Tests,
        toolchain: toolchain.clone(),
        socket: socket.to_owned(),
        choice: Choice::Edit,
        slots: NonZeroUsize::new(4).expect("four isn't zero"),
        keep: NonZeroUsize::new(2).expect("two isn't zero"),
        trace: Some(trace),
        rust_project: None,
        owner: Some(owner.to_owned()),
        interrupt: None,
    }
}

/// the window case: a build hands its owner what it left, and the owner is held back before it
/// takes temporary roots of its own while a collection runs. until then, only the daemon
/// connections the build handed the owner keep what the build held, here the outputs it reused,
/// which no generation roots since the case removed them. the next build has to reuse everything
/// and find nothing discarded.
pub(crate) async fn window(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("window-{}", context.salt.as_str()));
    let root = work.join("ws");
    crate::rust::workspace(
        &root,
        &format!("window-{}", context.salt.as_str()),
        toolchain,
    )
    .await?;
    let owner = std::env::current_exe().map_err(|error| HarnessError::Usage(error.to_string()))?;
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    let mut owners = OwnerLog::of(&generations);
    let request = |trace: &str| rust_build(&root, toolchain, socket, &owner, work.join(trace));
    let first = shikumi_rust::build(request("first.trace"))
        .await
        .map_err(engine_error)?;
    report.warned(
        "late-window",
        "warnings from the first build",
        &first.warnings,
        |_| false,
    );
    drop(first);
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-window", "first build", |_| false)?;
    // nothing roots the first build's outputs once the worktree's links go, so the next build's
    // reuse of them is held only by its own hold, and then by the connections it hands over.
    generations.release().map_err(io(generations.dir()))?;
    let lib = root
        .join("crates")
        .join(crate::rust::first_crate(&root)?)
        .join("src")
        .join("lib.rs");
    let text = tokio::fs::read_to_string(&lib).await.map_err(io(&lib))?;
    tokio::fs::write(
        &lib,
        format!("{text}\npub fn window_edit() -> u64 {{ 7 }}\n"),
    )
    .await
    .map_err(io(&lib))?;
    let marker = work.join(HELD_BACK);
    std::fs::write(&marker, "").map_err(io(&marker))?;
    let edited = shikumi_rust::build(request("edited.trace")).await;
    let handed =
        matches!(&edited, Ok(built) if built.generation.is_none() && built.ran < built.units);
    report.push(
        "late-window",
        "an edit's build that reuses what nothing roots and hands its owner the rest",
        "handed over",
        if handed {
            "handed over"
        } else {
            "not handed over"
        },
    );
    // a build that failed fails the check above, which names no warnings to read.
    if let Ok(built) = &edited {
        report.warned(
            "late-window",
            "warnings from the edited build",
            &built.warnings,
            |_| false,
        );
    }
    drop(edited);
    crate::roots::collect(report).await?;
    std::fs::remove_file(&marker).map_err(io(&marker))?;
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-window", "edited build", |_| false)?;
    let next = shikumi_rust::build(request("next.trace"))
        .await
        .map_err(engine_error)?;
    report.push(
        "late-window",
        "units the next build ran after a collection before the owner's hold",
        "0",
        next.ran.to_string(),
    );
    report.warned(
        "late-window",
        "warnings from the next build",
        &next.warnings,
        |_| false,
    );
    report.push(
        "late-window",
        "pending paths the next build found discarded",
        "none",
        if next
            .warnings
            .iter()
            .any(|warning| warning.contains("was pending"))
        {
            "some"
        } else {
            "none"
        },
    );
    drop(next);
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-window", "next build", |_| false)?;
    Ok(())
}

/// the printed case: an edit's build with tests reuses what nothing roots, since the case removed
/// the generations, and prints those executables at their store paths; its owner is killed
/// before its hold. a collection must still take none of what the build printed. the next build's
/// owner writes a generation, and no printed root is left behind.
pub(crate) async fn printed(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("printed-{}", context.salt.as_str()));
    let root = work.join("ws");
    crate::rust::workspace(
        &root,
        &format!("printed-{}", context.salt.as_str()),
        toolchain,
    )
    .await?;
    let owner = std::env::current_exe().map_err(|error| HarnessError::Usage(error.to_string()))?;
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    let mut owners = OwnerLog::of(&generations);
    let request = |trace: &str| rust_build(&root, toolchain, socket, &owner, work.join(trace));
    let first = shikumi_rust::build(request("first.trace"))
        .await
        .map_err(engine_error)?;
    drop(first);
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-printed", "first build", |_| false)?;
    generations.release().map_err(io(generations.dir()))?;
    // the crate nothing depends on, so every other crate's tests are reused.
    let crates = root.join("crates");
    let mut names: Vec<String> = std::fs::read_dir(&crates)
        .map_err(io(&crates))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let top = names
        .last()
        .ok_or_else(|| HarnessError::Usage("the workspace has no crates".to_owned()))?;
    let lib = crates.join(top).join("src").join("lib.rs");
    let text = tokio::fs::read_to_string(&lib).await.map_err(io(&lib))?;
    tokio::fs::write(
        &lib,
        format!("{text}\npub fn printed_edit() -> u64 {{ 7 }}\n"),
    )
    .await
    .map_err(io(&lib))?;
    let marker = work.join(KILLED);
    std::fs::write(&marker, "").map_err(io(&marker))?;
    let edited = shikumi_rust::build(request("edited.trace"))
        .await
        .map_err(engine_error)?;
    let store = context.dir.as_str();
    let printed: Vec<PathBuf> = edited
        .executables
        .iter()
        .map(|executable| executable.path.clone())
        .filter(|path| path.starts_with(store))
        .collect();
    let handed = edited.generation.is_none() && !printed.is_empty();
    report.push(
        "late-printed",
        "an edit's build that hands over and prints executables at their store paths",
        "handed over, printed some",
        if handed {
            "handed over, printed some".to_owned()
        } else {
            format!(
                "generation {}, {} printed",
                if edited.generation.is_some() {
                    "written"
                } else {
                    "owed"
                },
                printed.len()
            )
        },
    );
    drop(edited);
    // the owner exited at once: nothing but the build's printed root keeps what it printed.
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-printed", "edited build", |_| false)?;
    std::fs::remove_file(&marker).map_err(io(&marker))?;
    crate::roots::collect(report).await?;
    let gone = printed.iter().filter(|path| !path.exists()).count();
    report.push(
        "late-printed",
        "printed store paths a collection took after the owner was killed before its hold",
        "0",
        gone.to_string(),
    );
    let next = shikumi_rust::build(request("next.trace"))
        .await
        .map_err(engine_error)?;
    drop(next);
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-printed", "next build", |_| false)?;
    let at = generations.dir().join("printed");
    let left = std::fs::read_dir(&at).map_or(0, |entries| entries.count());
    report.push(
        "late-printed",
        "printed roots left once the next generation was written",
        "0",
        left.to_string(),
    );
    Ok(())
}

/// the ownerless case: a build whose owner program can't start does the owner's work itself
/// before it returns, so it reports the generation it wrote, leaves nothing pending, and the next
/// build reuses everything.
pub(crate) async fn ownerless(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("ownerless-{}", context.salt.as_str()));
    let root = work.join("ws");
    crate::rust::workspace(
        &root,
        &format!("ownerless-{}", context.salt.as_str()),
        toolchain,
    )
    .await?;
    let missing = work.join("no-owner");
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    let request = |trace: &str| rust_build(&root, toolchain, socket, &missing, work.join(trace));
    let built = shikumi_rust::build(request("first.trace"))
        .await
        .map_err(engine_error)?;
    report.push(
        "late-ownerless",
        "the generation a build whose owner can't start reports",
        "written",
        if built.generation.is_some() {
            "written"
        } else {
            "none"
        },
    );
    drop(built);
    report.push(
        "late-ownerless",
        "paths left pending once it returned",
        "none",
        if generations.has_pending() {
            "some"
        } else {
            "none"
        },
    );
    let next = shikumi_rust::build(request("next.trace"))
        .await
        .map_err(engine_error)?;
    report.push(
        "late-ownerless",
        "units the next build ran",
        "0",
        next.ran.to_string(),
    );
    Ok(())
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
    let mut owners = OwnerLog::of(&generations);
    shikumi_engine::wait_for_owner(&generations)
        .await
        .map_err(engine_error)?;
    owners.checked(report, "late-unplaced", "handed-over builds", unplaceable)?;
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
    owners.checked(report, "late-unplaced", "next build", unplaceable)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // a build hands its keeps and publishes to its owner, so a publish refused for want of room
    // is said only in the owner's log. each owner's check reads what it wrote since the last, and
    // fails on anything but the count of what its handed sessions reused.
    #[test]
    fn an_owner_s_refusal_in_its_log_fails_its_check() {
        let directory = tempfile::tempdir().unwrap();
        let mut owners = OwnerLog {
            path: directory.path().join("ingest.log"),
            read: 0,
        };
        let mut report = Report::default();
        owners
            .checked(&mut report, "late", "absent build", |_| false)
            .unwrap();
        let counted = format!("7 {}\n", shikumi_rust::cli::HANDED_REUSE);
        let refused = "c0002-0.1.0-test-lib: publishing a kept session: No space left on device \
                       (os error 28)";
        std::fs::write(&owners.path, &counted).unwrap();
        owners
            .checked(&mut report, "late", "first build", |_| false)
            .unwrap();
        let mut log = std::fs::OpenOptions::new()
            .append(true)
            .open(&owners.path)
            .unwrap();
        std::io::Write::write_all(&mut log, format!("{counted}{refused}\n").as_bytes()).unwrap();
        owners
            .checked(&mut report, "late", "edited build", |_| false)
            .unwrap();
        owners
            .checked(&mut report, "late", "next build", |_| false)
            .unwrap();
        let rendered = report.render();
        for (owner, verdict, said) in [
            ("absent build", "pass", "none"),
            ("first build", "pass", "none"),
            ("edited build", "FAIL", refused),
            ("next build", "pass", "none"),
        ] {
            assert!(
                rendered.contains(&format!(
                    "{verdict}\tlate\twhat the {owner}'s owner said went wrong\tnone\t{said}"
                )),
                "the {owner}'s owner should read {verdict} with {said}: {rendered}"
            );
        }
    }
}
