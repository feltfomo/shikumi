//! the worktree's ingest owner against a real daemon, for the outputs whose home is the store. each
//! case runs again with a planted fault, an owner that exits before its hold, whose reading has
//! to differ, so a check that can't fail doesn't pass.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use shikumi_engine::Choice;
use shikumi_outputs::Generations;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::report::Report;

use crate::rust::io;

/// beside a case's workspace, a file whose lock, while the case holds it, holds back the owner
/// this harness runs for that workspace, before it takes temporary roots of its own.
pub(crate) const HELD_BACK: &str = "owner-held-back";

/// beside a case's workspace, a file whose presence makes the owner this harness runs for that
/// workspace exit at once, as one killed before its hold would leave things.
const KILLED: &str = "owner-killed";

/// whether the owner this harness runs for the workspace at `worktree` is to exit before it
/// does anything, as a planted fault asks.
pub(crate) fn killed(worktree: &Path) -> bool {
    worktree
        .parent()
        .is_some_and(|work| work.join(KILLED).exists())
}

/// waits, as the owner this harness runs for the workspace at `worktree`, until the case that
/// built it lets it go on. a case holds it back by holding the marker's lock, to collect in the
/// window between a build's return and its owner's hold. this wakes as soon as the lock is let
/// go, or as soon as the case's process ends. an owner of a workspace no case holds back goes on
/// at once.
pub(crate) fn held_back(worktree: &Path) -> Result<(), HarnessError> {
    let Some(work) = worktree.parent() else {
        return Ok(());
    };
    let marker = work.join(HELD_BACK);
    match std::fs::File::open(&marker) {
        Ok(held) => held.lock_shared().map_err(io(&marker)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io(&marker)(error)),
    }
}

/// the store paths the hold of the build whose trace is at `trace` named.
fn held_by(trace: &Path) -> Result<Vec<String>, HarnessError> {
    let text = std::fs::read_to_string(trace).map_err(io(trace))?;
    // a trace the run just wrote is the trace crate's own version, which its own reader takes.
    let lines = shikumi_trace::read(&text)
        .map_err(|error| HarnessError::Usage(format!("{}: {error}", trace.display())))?;
    Ok(shikumi_trace::build_line(&lines)
        .map(|build| build.held.clone())
        .unwrap_or_default())
}

/// what `nix-store` with `args` says of `paths`, its output and its errors as it gave them.
async fn nix_store(args: &[&str], paths: &[String]) -> Result<String, HarnessError> {
    if paths.is_empty() {
        return Ok(String::new());
    }
    let mut command = std::process::Command::new("nix-store");
    command.args(args).args(paths);
    let output = shikumi_parallel::process::output(command)
        .await
        .map_err(|source| HarnessError::Usage(format!("can't run 'nix-store': {source}")))?;
    Ok(format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

/// a request for the Rust backend's whole build of the workspace at `root` over `socket`, tests
/// and all, run as `choice` says, whose owner is `owner`, writing its trace to `trace`.
pub(crate) fn rust_build(
    root: &Path,
    toolchain: &shikumi_rust::Toolchain,
    (socket, owner): (&Path, &Path),
    choice: Choice,
    trace: PathBuf,
) -> shikumi_rust::Request {
    shikumi_rust::Request {
        manifest: root.join("Cargo.toml"),
        selection: shikumi_rust::Selection::Tests,
        toolchain: toolchain.clone(),
        socket: socket.to_owned(),
        choice,
        slots: NonZeroUsize::new(4).expect("four isn't zero"),
        cores: NonZeroUsize::new(4).expect("four isn't zero"),
        keep: NonZeroUsize::new(2).expect("two isn't zero"),
        trace: Some(trace),
        rust_project: None,
        owner: Some(owner.to_owned()),
        interrupt: None,
        machine: shikumi_rust::Machine::here(),
    }
}

/// a case's workspace, under a name of its own in the run's work directory.
async fn workspace(
    context: &Context<'_>,
    name: &str,
    toolchain: &shikumi_rust::Toolchain,
) -> Result<(PathBuf, PathBuf), HarnessError> {
    let tag = format!("{name}-{}", context.salt.as_str());
    let work = context.work_dir.join(&tag);
    let root = work.join("ws");
    crate::rust::workspace(&root, &tag, toolchain).await?;
    Ok((work, root))
}

/// the window case. the workspace is built as derivations, so the home of every output salted for
/// the case is the store, and then nothing roots them. an edit's build in the owned sandbox reuses
/// them, held only by its own hold, and hands its owner that hold with the generation to write. the
/// owner is held back before its own hold while a collection runs. the next build has to reuse
/// everything. the planted fault is an owner that exits before its hold, which lets the collection
/// take what the build reused, so the next build runs it again.
pub(crate) async fn window(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "owner-window";
    let owner = std::env::current_exe().map_err(|error| HarnessError::Usage(error.to_string()))?;
    for (name, marker, expected) in [
        ("window", HELD_BACK, "none"),
        ("window-killed", KILLED, "some"),
    ] {
        let (work, root) = workspace(context, name, toolchain).await?;
        let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
        let request = |choice: Choice, trace: &str| {
            rust_build(&root, toolchain, (socket, &owner), choice, work.join(trace))
        };
        let first = shikumi_rust::build(request(Choice::Derivations, "first.trace"))
            .await
            .map_err(engine_error)?;
        report.warned(
            CASE,
            format!("warnings from {name}'s first build"),
            &first.warnings,
            // an earlier case's workspace has crates of the same bytes, whose derivations the
            // store has built already, so this build can't say what they could see, or what's built
            // from them.
            |warning| {
                warning.contains("the store had it already")
                    || warning.contains("something it was built from can't be shared yet")
            },
        );
        drop(first);
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
        // nothing roots the first build's outputs once the worktree's links go, so the edit's
        // reuse of them is held only by its own hold, and then by the connections it hands over.
        generations.release().map_err(io(generations.dir()))?;
        // the edit is to a crate nothing depends on, so the edit's build reuses every other
        // crate's output, each salted for this case. an edit to the hub would leave it reusing
        // only its build script's outputs, which every workspace here shares and the other
        // case's generation roots, so no collection could take them.
        let lib = root
            .join("crates")
            .join(crate::rust::top_crate(&root)?)
            .join("src")
            .join("lib.rs");
        crate::rust::append(&lib, "\npub fn window_edit() -> u64 { 7 }\n".to_owned()).await?;
        let at = work.join(marker);
        let holding = std::fs::File::create(&at).map_err(io(&at))?;
        if marker == HELD_BACK {
            holding.lock().map_err(io(&at))?;
        }
        let edited = shikumi_rust::build(request(Choice::Edit, "edited.trace")).await;
        let handed =
            matches!(&edited, Ok(built) if built.generation.is_none() && built.ran < built.units);
        report.push(
            CASE,
            format!("{name}: an edit's build that reuses the store's outputs and hands its owner the rest"),
            "handed over",
            if handed {
                "handed over"
            } else {
                "not handed over"
            },
        );
        if let Ok(built) = &edited {
            report.warned(
                CASE,
                format!("warnings from {name}'s edited build"),
                &built.warnings,
                |_| false,
            );
        }
        drop(edited);
        // what the edit's hold named, which a collection in the window may take only once no
        // owner holds it, is said beside what the store says of it, so a reading that doesn't
        // differ between the two cases shows why.
        let held = held_by(&work.join("edited.trace"))?;
        eprintln!(
            "{CASE}: {name}: the edit's hold named {} store paths; their roots before the \
             collection:\n{}",
            held.len(),
            nix_store(&["--query", "--roots"], &held).await?
        );
        crate::roots::collect(report).await?;
        eprintln!(
            "{CASE}: {name}: of those, the collection took:\n{}",
            nix_store(&["--check-validity", "--print-invalid"], &held).await?
        );
        if marker == HELD_BACK {
            std::fs::remove_file(&at).map_err(io(&at))?;
            drop(holding);
        }
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
        if marker == KILLED {
            std::fs::remove_file(&at).map_err(io(&at))?;
        }
        let next = shikumi_rust::build(request(Choice::Edit, "next.trace"))
            .await
            .map_err(engine_error)?;
        report.push(
            CASE,
            format!("{name}: units the next build ran after a collection before the owner's hold"),
            expected,
            if next.ran == 0 { "none" } else { "some" },
        );
        report.warned(
            CASE,
            format!("warnings from {name}'s next build"),
            &next.warnings,
            |_| false,
        );
        drop(next);
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
    }
    Ok(())
}

/// the ownerless case. a build whose owner program can't start does the owner's work itself
/// before it returns, so it reports the generation it wrote, leaves no set named for an owner,
/// and the next build reuses everything. the planted fault is an owner that starts and exits
/// before doing anything, which leaves the generation unwritten and the set named.
pub(crate) async fn ownerless(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "owner-ownerless";
    let this = std::env::current_exe().map_err(|error| HarnessError::Usage(error.to_string()))?;
    for (name, planted) in [("ownerless", false), ("ownerless-killed", true)] {
        let (work, root) = workspace(context, name, toolchain).await?;
        let owner = if planted {
            let at = work.join(KILLED);
            std::fs::write(&at, "").map_err(io(&at))?;
            this.clone()
        } else {
            work.join("no-owner")
        };
        let (written, named) = if planted {
            ("none", "some")
        } else {
            ("written", "none")
        };
        let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
        let request = |trace: &str| {
            rust_build(
                &root,
                toolchain,
                (socket, &owner),
                Choice::Edit,
                work.join(trace),
            )
        };
        let built = shikumi_rust::build(request("first.trace"))
            .await
            .map_err(engine_error)?;
        report.push(
            CASE,
            format!("{name}: the generation the build reports"),
            written,
            if built.generation.is_some() {
                "written"
            } else {
                "none"
            },
        );
        drop(built);
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
        report.push(
            CASE,
            format!("{name}: a set left named for an owner once it returned"),
            named,
            if generations.has_pending() {
                "some"
            } else {
                "none"
            },
        );
        if !planted {
            let next = shikumi_rust::build(request("next.trace"))
                .await
                .map_err(engine_error)?;
            report.push(
                CASE,
                format!("{name}: units the next build ran"),
                "0",
                next.ran.to_string(),
            );
        }
    }
    Ok(())
}
