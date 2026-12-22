//! what a whole build asks of a real daemon before it returns. each of its connections goes through
//! a socket of the case's own, which counts it and passes it on, so a build that does connect goes
//! on as it would.

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use shikumi_engine::Choice;
use shikumi_outputs::Generations;
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;

use crate::HarnessError;
use crate::engine::{Context, engine_error};
use crate::owner::{HELD_BACK, rust_build};
use crate::report::Report;
use crate::rust::io;

const CASE: &str = "unconnected";

/// passes each connection to `listener` on to the daemon at `daemon`, counting it in `count`.
async fn pass_on(listener: UnixListener, daemon: std::path::PathBuf, count: Arc<AtomicUsize>) {
    let mut passing = JoinSet::new();
    while let Ok((mut client, _)) = listener.accept().await {
        count.fetch_add(1, Ordering::SeqCst);
        let daemon = daemon.clone();
        passing.spawn(async move {
            // either side hanging up ends the connection, as it would without this between them.
            if let Ok(mut served) = UnixStream::connect(&daemon).await {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut served).await;
            }
        });
    }
}

/// a cold build, a no-op, an edit, and a no-op after a collection of the whole store, of a package
/// whose binary the store has to hold and none of whose units may list its source. the owner each
/// leaves the store's work to is held back until the build's connections are counted.
pub(crate) async fn run(
    context: &Context<'_>,
    toolchain: &shikumi_rust::Toolchain,
    socket: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let work = context
        .work_dir
        .join(format!("{CASE}-{}", context.salt.as_str()));
    let root = work.join("ws");
    let source = |value: &str| {
        format!(
            "// {}\npub fn one() -> &'static str {{\n    \"{value}\"\n}}\n",
            context.salt.as_str()
        )
    };
    crate::rust::write_files(
        &root,
        vec![
            (
                "Cargo.toml",
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n".to_owned(),
            ),
            ("src/lib.rs", source("one")),
            (
                "src/main.rs",
                "fn main() {\n    println!(\"{}\", app::one());\n}\n".to_owned(),
            ),
        ],
    )
    .await?;
    crate::rust::lock(toolchain, &root).await?;

    let counting = work.join("daemon");
    let listener = UnixListener::bind(&counting).map_err(io(&counting))?;
    let count = Arc::new(AtomicUsize::new(0));
    let mut passing = JoinSet::new();
    passing.spawn(pass_on(listener, socket.to_owned(), count.clone()));

    let owner = std::env::current_exe().map_err(|error| HarnessError::Usage(error.to_string()))?;
    let generations = Generations::for_worktree(&root, NonZeroUsize::MIN);
    let marker = work.join(HELD_BACK);
    for (what, runs) in [
        ("a cold build", "some"),
        ("a no-op", "none"),
        ("an edit", "some"),
        ("a no-op after a collection", "none"),
    ] {
        match what {
            "an edit" => {
                crate::rust::write_files(&root, vec![("src/lib.rs", source("two"))]).await?;
            }
            "a no-op after a collection" => crate::roots::collect(report).await?,
            _ => {}
        }
        let holding = std::fs::File::create(&marker).map_err(io(&marker))?;
        holding.lock().map_err(io(&marker))?;
        let before = count.load(Ordering::SeqCst);
        let built = shikumi_rust::build(rust_build(
            &root,
            toolchain,
            (&counting, &owner),
            Choice::Edit,
            work.join("build.trace"),
        ))
        .await
        .map_err(engine_error)?;
        let connected = count.load(Ordering::SeqCst) - before;
        report.push(
            CASE,
            format!("connections {what} opened before it returned"),
            "0",
            connected.to_string(),
        );
        report.push(
            CASE,
            format!("units {what} ran"),
            runs,
            if built.ran == 0 { "none" } else { "some" },
        );
        drop(built);
        std::fs::remove_file(&marker).map_err(io(&marker))?;
        drop(holding);
        shikumi_engine::wait_for_owner(&generations)
            .await
            .map_err(engine_error)?;
    }
    Ok(())
}
