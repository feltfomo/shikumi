//! what a daemon does with operations Shikumi doesn't rely on, recorded as notes, and what it does
//! when a client walks away from a build, checked. the whole-store listing the store measurements
//! count with is checked here too, against the CLI's own list, and so are a hold and an open file
//! against a delete.

use std::path::Path;
use std::time::Duration;

use shikumi_derivation::{OutputName, StoreDir};
use shikumi_transport::{BuildTarget, StoreTransport, WorkerStore};

use crate::cutoff::unit;
use crate::report::Report;
use crate::{HarnessError, Salt};

/// how long a builder gets to appear, which includes the daemon setting up its sandbox.
const START: Duration = Duration::from_secs(120);
/// how long a builder gets to stop once its client has hung up.
const STOP: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);

/// what a hold promises, against this implementation's daemon. a delete of a path that's held
/// leaves it valid, and once the hold is dropped the same delete takes it. the hold's connection
/// closes when it's dropped and its daemon worker exits a moment later, which [`deleted`] waits
/// for.
pub(crate) async fn hold<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    salt: &Salt,
    work_dir: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "hold";
    let path = added_elsewhere(dir, &work_dir.join(format!("held-{}", salt.as_str()))).await?;
    let hold = T::Hold::default();
    let valid = store.hold(&hold, std::slice::from_ref(&path)).await?;
    report.push(
        CASE,
        "a path added elsewhere, held",
        "valid",
        validity(valid.contains(&path)),
    );
    // the delete is refused for a live path, in each implementation's own words. what's checked
    // is what it left.
    let _ = nix_store(&["--delete".to_owned(), dir.display(&path)]).await;
    report.push(
        CASE,
        "the held path after a delete",
        "valid",
        validity(is_valid(store, &path).await?),
    );
    drop(hold);
    report.push(
        CASE,
        "the path after the hold is dropped and a delete runs",
        "deleted",
        deleted(store, dir, &path).await?,
    );
    Ok(())
}

/// what a build's open tools rest on, against this implementation's collector. a store path nothing
/// roots, whose directory this process has open, outlives a delete, and once it's closed the same
/// delete takes it.
pub(crate) async fn open<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    salt: &Salt,
    work_dir: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "open-tool";
    let path = added_elsewhere(dir, &work_dir.join(format!("open-{}", salt.as_str()))).await?;
    let at = std::path::PathBuf::from(dir.display(&path));
    let opened = shikumi_parallel::blocking({
        let at = at.clone();
        move || std::fs::File::open(&at).map_err(crate::rust::io(&at))
    })
    .await?;
    let _ = nix_store(&["--delete".to_owned(), dir.display(&path)]).await;
    report.push(
        CASE,
        "a path this process has open, after a delete",
        "valid",
        validity(is_valid(store, &path).await?),
    );
    drop(opened);
    report.push(
        CASE,
        "the path once it's closed and a delete runs",
        "deleted",
        deleted(store, dir, &path).await?,
    );
    Ok(())
}

/// a directory made at `at` and added to the store by a `nix-store` of its own, so no connection of
/// this run has a temporary root on it.
async fn added_elsewhere(
    dir: &StoreDir,
    at: &Path,
) -> Result<shikumi_derivation::StorePath, HarnessError> {
    let text = format!("{}\n", at.display());
    crate::rust::write_files(at, vec![("file", text)]).await?;
    let added = nix_store(&["--add".to_owned(), at.to_string_lossy().into_owned()]).await?;
    Ok(dir.parse(added.trim())?)
}

/// whether deletes of `path` take it within [`STOP`], as the report words it.
async fn deleted<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    path: &shikumi_derivation::StorePath,
) -> Result<&'static str, HarnessError> {
    let started = std::time::Instant::now();
    loop {
        let _ = nix_store(&["--delete".to_owned(), dir.display(path)]).await;
        if !is_valid(store, path).await? {
            return Ok("deleted");
        }
        if started.elapsed() > STOP {
            return Ok("still valid");
        }
        tokio::time::sleep(POLL).await;
    }
}

fn validity(valid: bool) -> &'static str {
    if valid { "valid" } else { "not valid" }
}

async fn is_valid<T: StoreTransport>(
    store: &T,
    path: &shikumi_derivation::StorePath,
) -> Result<bool, HarnessError> {
    Ok(store
        .query_valid(std::slice::from_ref(path))
        .await?
        .contains(path))
}

async fn nix_store(args: &[String]) -> Result<String, HarnessError> {
    let mut command = std::process::Command::new("nix-store");
    command.args(args);
    let output = shikumi_parallel::process::output(command)
        .await
        .map_err(|source| HarnessError::Usage(format!("can't run nix-store: {source}")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(HarnessError::Usage(format!(
            "nix-store {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim_end()
        )))
    }
}

/// the daemon's answers to `BuildDerivation` of an input-addressed derivation, sent whole rather
/// than added, both before and after the `.drv` is in the store, and to `AddPermRoot`.
pub(crate) async fn trust(
    store: &WorkerStore,
    dir: &StoreDir,
    system: &str,
    salt: &Salt,
    work_dir: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "trust-probe";
    let answer = |result: Result<(), shikumi_transport::TransportError>| match result {
        Ok(()) => "accepted".to_owned(),
        Err(error) => format!("refused: {}", first_line(&error.to_string())),
    };
    let drv = unit(dir, system, salt, "probe", "1", "echo probe > $out", None)?;
    report.note(
        CASE,
        "BuildDerivation of an input-addressed derivation not in the store",
        answer(store.build_derivation(&drv).await),
    );
    store.add_derivations(&[&drv]).await?;
    report.note(
        CASE,
        "BuildDerivation of an input-addressed derivation in the store",
        answer(store.build_derivation(&drv).await),
    );
    report.note(
        CASE,
        "AddPermRoot",
        answer(
            store
                .add_perm_root(
                    drv.path(),
                    &work_dir.join(format!("perm-root-{}", salt.as_str())),
                )
                .await,
        ),
    );
    Ok(())
}

fn first_line(text: &str) -> &str {
    // the error's first line ends with the daemon's own message, and the rest is its log.
    text.lines().next().unwrap_or(text)
}

/// a build whose future is dropped while its builder runs. the builder has to keep running while
/// the build is live, and stop once it's dropped, which it does only if the transport hangs up on
/// the daemon.
pub(crate) async fn cancel<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    system: &str,
    salt: &Salt,
    report: &mut Report,
) -> Result<(), HarnessError> {
    const CASE: &str = "cancelled-build";
    // the sandbox has a shell and little else, so the builder spins in it. the marker is in its
    // command line, which is how its processes are found in `/proc`.
    let marker = format!("shikumi-cancel-{}", salt.as_str());
    let script = format!("while :; do :; done # {marker}");
    let drv = unit(dir, system, salt, "cancel", "1", &script, None)?;
    store.add_derivations(&[&drv]).await?;
    let target = [BuildTarget {
        derivation: drv.path().clone(),
        outputs: [OutputName::new("out")?].into(),
    }];
    let (builders, alive) = {
        let build = store.build(&target, None);
        tokio::pin!(build);
        let builders = tokio::select! {
            finished = &mut build => {
                report.push(CASE, "builder", "running", format!("build finished: {finished:?}"));
                return Ok(());
            }
            builders = appear(&marker) => builders?,
        };
        // a builder that dies by itself would make the drop prove nothing.
        tokio::select! {
            finished = &mut build => {
                report.push(CASE, "builder while its build is live", "running", format!("build finished: {finished:?}"));
                return Ok(());
            }
            () = tokio::time::sleep(LIVE) => {}
        }
        let alive = !builders.is_empty() && live(&marker, &builders).await? == builders;
        (builders, alive)
        // leaving this block drops the build, as cancelling a command does.
    };
    report.push(
        CASE,
        "builder",
        "running",
        if builders.is_empty() {
            "never seen"
        } else {
            "running"
        },
    );
    report.push(
        CASE,
        "builder while its build is live",
        "running",
        if alive { "running" } else { "stopped" },
    );
    let stopped = !builders.is_empty() && gone(&marker, &builders).await?;
    report.push(
        CASE,
        "builder after its build is dropped",
        "stopped",
        if stopped { "stopped" } else { "still running" },
    );
    Ok(())
}

/// how long a builder has to stay up while its build is live.
const LIVE: Duration = Duration::from_secs(2);

/// waits up to `START` for processes holding `marker` and returns them, or none.
async fn appear(marker: &str) -> Result<Vec<u32>, HarnessError> {
    let deadline = tokio::time::Instant::now() + START;
    loop {
        let found = scan(marker).await?;
        if !found.is_empty() || tokio::time::Instant::now() >= deadline {
            return Ok(found);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// waits up to `STOP` until none of `builders` still holds `marker`, seen on two scans in a row
/// so one that races a process starting or a slow `/proc` can't pass.
async fn gone(marker: &str, builders: &[u32]) -> Result<bool, HarnessError> {
    let deadline = tokio::time::Instant::now() + STOP;
    let mut misses = 0;
    loop {
        if live(marker, builders).await?.is_empty() {
            misses += 1;
            if misses == 2 {
                return Ok(true);
            }
        } else {
            misses = 0;
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// those of `builders` still running with `marker`, so a reused process id doesn't count.
async fn live(marker: &str, builders: &[u32]) -> Result<Vec<u32>, HarnessError> {
    let running = scan(marker).await?;
    Ok(builders
        .iter()
        .copied()
        .filter(|pid| running.contains(pid))
        .collect())
}

/// the processes whose command line holds `marker`. a builder runs as a build user in its own
/// namespaces, but its process is still listed in this machine's `/proc`. an unreadable `/proc`
/// is an error, since it would otherwise read as every builder having stopped.
pub(crate) async fn scan(marker: &str) -> Result<Vec<u32>, HarnessError> {
    let marker = marker.to_owned();
    shikumi_parallel::blocking(move || {
        let entries = std::fs::read_dir("/proc")
            .map_err(|error| HarnessError::Usage(format!("can't list /proc: {error}")))?;
        let mut found: Vec<u32> = entries
            .flatten()
            .filter_map(|entry| {
                let pid: u32 = entry.file_name().to_str()?.parse().ok()?;
                let cmdline = std::fs::read(entry.path().join("cmdline")).ok()?;
                String::from_utf8_lossy(&cmdline)
                    .contains(&marker)
                    .then_some(pid)
            })
            .collect();
        found.sort_unstable();
        Ok(found)
    })
    .await
}

/// the daemon's whole-store list, `QueryAllValidPaths`, against `nix path-info --all`, which the
/// CLI builds from the same query. nothing else runs in the VM, so the store doesn't change between
/// the two.
pub(crate) async fn all_valid(
    store: &WorkerStore,
    dir: &StoreDir,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let listed: std::collections::BTreeSet<_> =
        store.query_all_valid().await?.into_iter().collect();
    let mut listing = std::process::Command::new("nix");
    listing.args([
        "--extra-experimental-features",
        "nix-command",
        "path-info",
        "--all",
    ]);
    let output = shikumi_parallel::process::output(listing)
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
    let cli = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| dir.parse(line.trim()))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    let differ = listed.symmetric_difference(&cli).count();
    report.push(
        "all-valid",
        "paths the daemon lists that the CLI doesn't, or the other way",
        "0",
        differ.to_string(),
    );
    report.note("all-valid", "valid paths", listed.len().to_string());
    Ok(())
}
