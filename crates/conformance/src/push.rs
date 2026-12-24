//! the push path against a real store. a built output and an asserted one, each from a real
//! build, are recorded in a throwaway state database and pushed to a local binary cache. the
//! asserted one has to be refused and stay out of the cache. the built one has to arrive in a
//! form the implementation's own `nix store verify` reads back with the NAR hash the daemon
//! recorded.

use std::path::Path;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_push::{Audience, PushError, push};
use shikumi_state::{Database, Facts, OutputRecord, Provenance, Redistribution};
use shikumi_transport::StoreTransport;
use shikumi_transport::binary_cache::{Durability, FileCache};

use crate::cutoff::{realise, unit};
use crate::report::Report;
use crate::{HarnessError, Salt};

const CASE: &str = "push";

pub(crate) async fn run<T: StoreTransport + Send + Sync>(
    store: &std::sync::Arc<T>,
    dir: &StoreDir,
    system: &str,
    salt: &Salt,
    work_dir: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let built = realise(
        &**store,
        &unit(dir, system, salt, "pushed", "1", "echo pushed > $out", None)?,
    )
    .await?;
    let asserted = realise(
        &**store,
        &unit(
            dir,
            system,
            salt,
            "asserted",
            "1",
            "echo asserted > $out",
            None,
        )?,
    )
    .await?;
    let infos = store
        .query_path_info(&[built.clone(), asserted.clone()])
        .await?;
    let root = work_dir.join(format!("push-{}", salt.as_str()));
    let database = Database::open(&root.join("state.sqlite"))?;
    let records = vec![
        OutputRecord {
            path: built.clone(),
            facts: Facts {
                provenance: Provenance::Built,
                nar_hash: infos[0].nar_hash,
                redistribution: Redistribution::Allowed,
                family: None,
                home: shikumi_state::Home::Store,
            },
        },
        // an output a sandbox built, recorded as one Shikumi's own sandbox produced would be.
        OutputRecord {
            path: asserted.clone(),
            facts: Facts {
                provenance: Provenance::Asserted,
                nar_hash: infos[1].nar_hash,
                redistribution: Redistribution::Allowed,
                family: None,
                home: shikumi_state::Home::Store,
            },
        },
    ];
    database
        .write_blocking(move |write| write.record_outputs(&records))
        .await?;
    let cache = FileCache::open(&root.join("cache"), dir, Durability::Synced).await?;

    let answer = |result: Result<_, PushError>| match result {
        Ok(_) => Ok("uploaded".to_owned()),
        Err(PushError::Refused { .. }) => Ok("refused".to_owned()),
        Err(error) => Err(HarnessError::Push(error)),
    };
    let recording =
        shikumi_cache::Recording::new(store.clone(), database.clone(), shikumi_cache::Adder::Build);
    let cached = shikumi_cache::Cache::new(
        shikumi_cache::CacheDir::new(root.join("shikumi")),
        database.clone(),
    );
    let exporting = shikumi_push::Exporting {
        cached: &cached,
        dir,
    };
    let refused = push(
        &recording,
        exporting,
        &cache,
        Audience::Private,
        std::slice::from_ref(&asserted),
        4,
    )
    .await;
    report.push(CASE, "an asserted output", "refused", answer(refused)?);
    let uploaded = push(
        &recording,
        exporting,
        &cache,
        Audience::Private,
        std::slice::from_ref(&built),
        4,
    )
    .await;
    report.push(CASE, "a built output", "uploaded", answer(uploaded)?);

    report.push(
        CASE,
        "the built output, read back from the cache",
        "verified",
        verify(&cache, dir, &built).await?,
    );
    report.push(
        CASE,
        "the asserted output, looked for in the cache",
        "absent",
        match verify(&cache, dir, &asserted).await?.as_str() {
            "verified" => "present",
            _ => "absent",
        },
    );
    Ok(())
}

/// asks the implementation on the PATH to check `path`'s NAR in the cache against the hash its
/// `.narinfo` gives, without signatures, which the push path doesn't make.
async fn verify(
    cache: &FileCache,
    dir: &StoreDir,
    path: &StorePath,
) -> Result<String, HarnessError> {
    let mut verify = std::process::Command::new("nix");
    verify.args([
        "--extra-experimental-features",
        "nix-command",
        "store",
        "verify",
        "--no-trust",
        "--store",
        &cache.url(),
        &dir.display(path),
    ]);
    let output = shikumi_parallel::process::output(verify)
        .await
        .map_err(|source| HarnessError::Usage(format!("can't run 'nix store verify': {source}")))?;
    if output.status.success() {
        Ok("verified".to_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eprintln!(
            "nix store verify {}: {}",
            path.base_name(),
            stderr.trim_end()
        );
        Ok(format!("failed: {}", stderr.trim_end()))
    }
}
