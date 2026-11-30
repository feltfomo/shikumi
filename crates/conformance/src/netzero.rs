//! a build's trace names exactly the store paths it added, and deleting them leaves the store as it
//! was, under each executor: what every bench job's cleanup rests on, so a campaign ends with the
//! store where it started. a path the store already held isn't the build's to delete, and one it
//! added and didn't name would be left behind.
//!
//! the builds go through a store of their own, closed before anything is compared: a daemon keeps
//! what a connection added under that connection's temporary roots until it closes, and a delete
//! skips what's live.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use shikumi_engine::Choice;
use shikumi_trace::{BuildLine, Trace};
use shikumi_transport::StoreTransport;

use crate::HarnessError;
use crate::engine::{Context, engine, engine_error, fresh};
use crate::report::Report;

/// every valid path in the store, as `nix path-info --all` lists it.
async fn valid() -> Result<BTreeSet<String>, HarnessError> {
    let output = tokio::process::Command::new("nix")
        .args([
            "--extra-experimental-features",
            "nix-command",
            "path-info",
            "--all",
        ])
        .output()
        .await
        .map_err(|source| {
            HarnessError::Usage(format!("can't run 'nix path-info --all': {source}"))
        })?;
    if !output.status.success() {
        return Err(HarnessError::Usage(format!(
            "nix path-info --all failed: {}",
            String::from_utf8_lossy(&output.stderr).trim_end()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().to_owned())
        .collect())
}

/// what one build of a fresh plan under `choice` named as added.
async fn added<T: StoreTransport + Send + Sync + 'static>(
    store: &Arc<T>,
    context: &Context<'_>,
    choice: Choice,
    tag: &str,
) -> Result<Vec<String>, HarnessError> {
    let work = context
        .work_dir
        .join(format!("net-zero-{tag}-{}", context.salt.as_str()));
    let (engine, _) = engine(store, &work, choice).await?;
    let plan = Arc::new(fresh(context.salt, context.system, context.tools, tag));
    let trace = Arc::new(Trace::start());
    let built = engine
        .build(plan, &trace, shikumi_trace::Chain::start())
        .await
        .map_err(engine_error)?;
    drop(built);
    drop(engine);
    trace.build(BuildLine {
        source_bytes_sent: 0,
        output_bytes_sent: 0,
        reused: None,
        added: Vec::new(),
        handed: None,
        copied: None,
        installed: None,
        held: Vec::new(),
        rooted: Vec::new(),
        memory: None,
    });
    let finished = Arc::into_inner(trace)
        .expect("the engine keeps no handle on a trace once its build returns")
        .finish()
        .map_err(engine_error)?;
    Ok(finished
        .end
        .expect("the build line was just set")
        .added()
        .to_vec())
}

/// builds a fresh plan with each executor through `store`, which `close` then closes, and checks
/// that the store gained exactly what the builds named, and is as it was once that's deleted.
pub(crate) async fn run<T, F, C>(
    store: Arc<T>,
    close: F,
    context: &Context<'_>,
    report: &mut Report,
) -> Result<(), HarnessError>
where
    T: StoreTransport + Send + Sync + 'static,
    F: FnOnce(Arc<T>) -> C,
    C: Future<Output = Result<(), HarnessError>>,
{
    let before = valid().await?;
    let mut named = added(&store, context, Choice::Derivations, "derivations").await?;
    named.extend(added(&store, context, Choice::Edit, "owned").await?);
    close(store).await?;
    shikumi_parallel::blocking(|| shikumi_cleanup::settle(&shikumi_cleanup::Workers::of_machine()))
        .await
        .map_err(HarnessError::Usage)?;
    let named: BTreeSet<String> = named.into_iter().collect();
    let gained: BTreeSet<String> = valid().await?.difference(&before).cloned().collect();
    // a failing run names each path it found, so it's read without running again.
    let note = |report: &mut Report, what: &str, paths: Vec<&String>| {
        for path in paths {
            report.note("net-zero", what, path.as_str());
        }
    };
    report.push(
        "net-zero",
        "paths the builds added that their traces don't name, or named that they didn't add",
        "0",
        gained.symmetric_difference(&named).count().to_string(),
    );
    note(
        report,
        "added, not named",
        gained.difference(&named).collect(),
    );
    note(
        report,
        "named, not added",
        named.difference(&gained).collect(),
    );
    shikumi_cleanup::delete_added(named.into_iter().collect())
        .await
        .map_err(HarnessError::Usage)?;
    let after = valid().await?;
    report.push(
        "net-zero",
        "paths the store holds once what the builds named is deleted, beside what it held before",
        "the same",
        if after == before {
            "the same".to_owned()
        } else {
            "different".to_owned()
        },
    );
    note(
        report,
        "left in the store",
        after.difference(&before).collect(),
    );
    note(
        report,
        "gone from the store",
        before.difference(&after).collect(),
    );
    Ok(())
}
