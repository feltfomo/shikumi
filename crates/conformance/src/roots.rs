//! roots against a real collection. every case adds the paths it expects kept or collected, roots
//! some of them the way the core does, and after every connection is closed one whole-store
//! collection decides them all:
//!
//! - `indirect-root`: live paths rooted through one manifest, with an unrooted control added the
//!   same way in the same batch. the control going proves the collection ran and that nothing
//!   else, such as a connection's temporary roots, held what was added.
//! - `root-generations`: three generations written in one worktree that keeps two, so the oldest's
//!   own paths are collected and the newer two's kept.
//! - `worktree-removal`: a second worktree sharing a path with the first, deleted before the
//!   collection. its dangling root has to go and take only what nothing else roots.
//! - `warm-manifest`: two outputs hit, one hit again later, then the warm set refreshed past the
//!   other's expiry: the refresh expires exactly one, the one hit again stays, the other goes.

use std::collections::BTreeSet;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use shikumi_derivation::{NarNode, References, StoreDir, StorePath};
use shikumi_outputs::{Generations, WarmManifest, add_manifest, root_manifest};
use shikumi_state::{Database, StateDir};
use shikumi_transport::{SourceNar, StoreTransport};

use crate::cutoff::{realise, unit};
use crate::report::Report;
use crate::{HarnessError, Salt};

const MINUTE: i64 = 60_000;

/// one path a case expects kept or collected.
#[derive(Debug)]
struct Expected {
    case: &'static str,
    check: String,
    path: StorePath,
    kept: bool,
}

/// what a run rooted, and what it left unrooted to be collected.
#[derive(Debug, Default)]
pub(crate) struct Rooted {
    expected: Vec<Expected>,
    /// values a case computed while rooting, beside the value it needed, reported with the rest.
    compared: Vec<(&'static str, &'static str, String, String)>,
}

impl Rooted {
    fn expect(
        &mut self,
        case: &'static str,
        check: impl Into<String>,
        path: &StorePath,
        kept: bool,
    ) {
        self.expected.push(Expected {
            case,
            check: check.into(),
            path: path.clone(),
            kept,
        });
    }
}

/// small content-addressed sources for the cases, added in one batch.
struct Sources<'a> {
    dir: &'a StoreDir,
    salt: &'a Salt,
    batch: Vec<SourceNar>,
}

impl Sources<'_> {
    fn add(&mut self, name: &str) -> Result<StorePath, HarnessError> {
        let nar = NarNode::regular(false, format!("{name}\n").into_bytes()).to_nar()?;
        let address =
            self.dir
                .source_address(&self.salt.name(name)?, nar.hash, References::default())?;
        let path = address.path().clone();
        self.batch.push(SourceNar {
            address,
            nar_size: nar.bytes.len() as u64,
            nar: Box::new(Cursor::new(nar.bytes)),
        });
        Ok(path)
    }
}

/// adds every case's paths and roots them under `work_dir`, or with `rooting` false adds the
/// manifests unrooted and refreshes no warm set, to show the checks fail without the roots.
pub(crate) async fn prepare<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    system: &str,
    salt: &Salt,
    work_dir: &Path,
    rooting: bool,
) -> Result<Rooted, HarnessError> {
    let mut rooted = Rooted::default();
    let built = realise(
        store,
        &unit(dir, system, salt, "rooted", "1", "echo rooted > $out", None)?,
    )
    .await?;
    let control_built = realise(
        store,
        &unit(
            dir,
            system,
            salt,
            "control",
            "1",
            "echo control > $out",
            None,
        )?,
    )
    .await?;
    let mut sources = Sources {
        dir,
        salt,
        batch: Vec::new(),
    };
    let source = sources.add("rooted-source")?;
    let control_source = sources.add("control-source")?;
    let generations: Vec<StorePath> = (1..=3)
        .map(|n| sources.add(&format!("generation-{n}")))
        .collect::<Result<_, _>>()?;
    let shared = sources.add("shared")?;
    let removed_only = sources.add("removed-only")?;
    let hit = sources.add("warm-hit")?;
    let expired = sources.add("warm-expired")?;
    store.add_sources(sources.batch).await?;

    // indirect-root: tried first, so a transport that refuses roots refuses here.
    let live = BTreeSet::from([built.clone(), source.clone()]);
    let link = work_dir.join("roots").join(salt.as_str());
    let manifest = if rooting {
        root_manifest(store, dir, live.clone(), &link).await?
    } else {
        add_manifest(store, dir, live.clone(), &T::Hold::default()).await?
    };
    const ROOT: &str = "indirect-root";
    rooted.expect(ROOT, "manifest", manifest.path(), true);
    for path in &live {
        rooted.expect(ROOT, format!("live {}", path.name()), path, true);
    }
    for path in [&control_built, &control_source] {
        rooted.expect(ROOT, format!("unrooted {}", path.name()), path, false);
    }

    // root-generations and worktree-removal: two worktrees, the second deleted.
    let worktrees = work_dir.join(format!("worktrees-{}", salt.as_str()));
    let two = NonZeroUsize::new(2).expect("two isn't zero");
    let kept_tree = Generations::for_worktree(&worktrees.join("kept"), two);
    let removed_tree = Generations::for_worktree(&worktrees.join("removed"), two);
    // made here rather than by the first root, so a run without roots deletes the same tree.
    let made = [kept_tree.dir().to_owned(), removed_tree.dir().to_owned()];
    shikumi_parallel::blocking(move || {
        made.iter()
            .try_for_each(std::fs::create_dir_all)
            .map_err(|error| HarnessError::Usage(format!("making a worktree: {error}")))
    })
    .await?;
    for (n, path) in generations.iter().enumerate() {
        let mut live = BTreeSet::from([path.clone()]);
        if n == generations.len() - 1 {
            live.insert(shared.clone());
        }
        write(store, dir, &kept_tree, &live, rooting).await?;
    }
    write(
        store,
        dir,
        &removed_tree,
        &BTreeSet::from([shared.clone(), removed_only.clone()]),
        rooting,
    )
    .await?;
    let removed = worktrees.join("removed");
    shikumi_parallel::blocking(move || shikumi_tree::remove_tree(&removed))
        .await
        .map_err(|error| HarnessError::Usage(format!("removing a worktree: {error}")))?;
    const GENERATIONS: &str = "root-generations";
    rooted.expect(
        GENERATIONS,
        "the dropped oldest generation's path",
        &generations[0],
        false,
    );
    for path in &generations[1..] {
        rooted.expect(
            GENERATIONS,
            format!("a kept generation's {}", path.name()),
            path,
            true,
        );
    }
    const REMOVAL: &str = "worktree-removal";
    rooted.expect(
        REMOVAL,
        "a path only the removed worktree rooted",
        &removed_only,
        false,
    );
    rooted.expect(
        REMOVAL,
        "a path the other worktree roots too",
        &shared,
        true,
    );

    // warm-manifest: both hit at 0 and rooted at 1 min, one hit again at 15 min, refreshed at
    // 20 min with a 10 min expiry.
    const WARM: &str = "warm-manifest";
    let state = StateDir::new(work_dir.join(format!("state-{}", salt.as_str())));
    let database = Database::open(&state.database())?;
    let warm = WarmManifest::new(database, &state, Duration::from_secs(10 * 60));
    warm.hit(vec![hit.clone(), expired.clone()], 0).await?;
    let expired_count = if rooting {
        warm.refresh(store, dir, MINUTE).await?;
        warm.hit(vec![hit.clone()], 15 * MINUTE).await?;
        let refreshed = warm.refresh(store, dir, 20 * MINUTE).await?;
        refreshed.expired.to_string()
    } else {
        "not refreshed".to_owned()
    };
    rooted.compared.push((
        WARM,
        "outputs the refresh expired",
        "1".to_owned(),
        expired_count,
    ));
    rooted.expect(WARM, "an output hit again before its expiry", &hit, true);
    rooted.expect(
        WARM,
        "an output last hit before its expiry",
        &expired,
        false,
    );
    Ok(rooted)
}

async fn write<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    generations: &Generations,
    live: &BTreeSet<StorePath>,
    rooting: bool,
) -> Result<(), HarnessError> {
    if rooting {
        generations
            .write(store, dir, live.clone(), &T::Hold::default())
            .await?;
    } else {
        add_manifest(store, dir, live.clone(), &T::Hold::default()).await?;
    }
    Ok(())
}

/// checks, after a collection, that every case's paths were kept or collected as expected.
pub(crate) async fn check<T: StoreTransport>(
    store: &T,
    rooted: &Rooted,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let all: Vec<StorePath> = rooted.expected.iter().map(|e| e.path.clone()).collect();
    let valid = store.query_valid(&all).await?;
    for (case, check, needed, computed) in &rooted.compared {
        report.push(*case, *check, needed.clone(), computed.clone());
    }
    let state = |kept: bool| if kept { "kept" } else { "collected" };
    for expected in &rooted.expected {
        report.push(
            expected.case,
            expected.check.clone(),
            state(expected.kept),
            state(valid.contains(&expected.path)),
        );
    }
    Ok(())
}

/// collects garbage over the whole store as this user, through the CLI, which is what a user who
/// isn't trusted would run. the answer to whether such a user may is recorded as a check, since
/// the root cases depend on it.
pub(crate) async fn collect(report: &mut Report) -> Result<(), HarnessError> {
    let output = tokio::process::Command::new("nix-store")
        .arg("--gc")
        .output()
        .await
        .map_err(|source| HarnessError::Usage(format!("can't run 'nix-store --gc': {source}")))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    eprintln!("nix-store --gc: {}", stderr.trim_end());
    report.push(
        "indirect-root",
        "a collection run by this untrusted user",
        "ran",
        if output.status.success() {
            "ran".to_owned()
        } else {
            format!("refused: {}", stderr.trim_end())
        },
    );
    Ok(())
}
