//! a crate's download run in Shikumi's own sandbox against a daemon's build of the same derivation.
//! both have to give the same bytes at the same path. the machine serves crates.io's download host
//! itself, so curl has to resolve that name through the machine's resolver and check the server's
//! certificate from inside each sandbox.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use shikumi_derivation::{Sha256, StoreDerivation, StoreDir, StorePath};
use shikumi_engine::{FetchError, Resolver};
use shikumi_rust::Toolchain;
use shikumi_sandbox::Sandbox;
use shikumi_transport::{BuildTarget, StoreTransport};

use crate::HarnessError;
use crate::engine::engine_error;
use crate::report::Report;

/// the crate the machine serves, which nix/conformance.nix lays out under these names.
const NAME: &str = "served";
const VERSION: &str = "1.0.0";
pub(crate) const CASE: &str = "sandbox-fetch";

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> HarnessError + '_ {
    move |error| engine_error(format!("{}: {error}", path.display()))
}

/// every path `drv`'s program may read, each where the store has it.
async fn closure<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    drv: &StoreDerivation,
) -> Result<Vec<(StorePath, PathBuf)>, HarnessError> {
    let mut found: BTreeSet<StorePath> = drv.input_sources().clone();
    let mut asking: Vec<StorePath> = found.iter().cloned().collect();
    while !asking.is_empty() {
        let infos = store.query_path_info(&asking).await?;
        asking = infos
            .into_iter()
            .flat_map(|info| info.references)
            .filter(|reference| found.insert(reference.clone()))
            .collect();
    }
    Ok(found
        .into_iter()
        .map(|path| {
            let at = PathBuf::from(dir.display(&path));
            (path, at)
        })
        .collect())
}

/// fetches `drv` in the sandbox, into a new directory named `into` in the run's work directory
/// `work_dir`.
async fn sandboxed<T: StoreTransport>(
    store: &T,
    (dir, work_dir): (&StoreDir, &Path),
    drv: &StoreDerivation,
    into: &str,
) -> Result<Result<PathBuf, FetchError>, HarnessError> {
    let work = work_dir.join(format!("{CASE}-{into}"));
    let (root, fetched) = (work.join("root"), work.join("fetched"));
    for made in [&root, &fetched] {
        std::fs::create_dir_all(made).map_err(io(made))?;
    }
    let closure = closure(store, dir, drv).await?;
    let sandbox = Sandbox::new(root);
    Ok(shikumi_engine::fetch(
        &sandbox,
        dir,
        drv,
        closure,
        &Resolver::host(),
        &fetched,
        None,
    )
    .await)
}

/// `served` is the store path nix/conformance.nix serves the crate from, which holds the server's
/// certificate as a CA bundle too.
pub(crate) async fn run<T: StoreTransport>(
    store: &T,
    (dir, work_dir): (&StoreDir, &Path),
    toolchain: &Toolchain,
    served: &Path,
    report: &mut Report,
) -> Result<(), HarnessError> {
    let crate_file = served.join(format!("www/crates/{NAME}/{VERSION}/download"));
    let bytes = std::fs::read(&crate_file).map_err(io(&crate_file))?;
    let checksum = Sha256::digest(&bytes).to_hex();
    let trusting = Toolchain {
        cacert: dir.parse(&served.to_string_lossy())?,
        ..toolchain.clone()
    };
    let download = |toolchain: &Toolchain| {
        shikumi_rust::download(dir, toolchain, NAME, VERSION, &checksum).map_err(engine_error)
    };
    let drv = download(&trusting)?;
    // the sandbox goes first, so nothing it reads can be what the daemon's build left.
    let answer = match sandboxed(store, (dir, work_dir), &drv, "trusted").await? {
        Ok(at) => Sha256::digest(&std::fs::read(&at).map_err(io(&at))?).to_hex(),
        Err(error) => error.to_string(),
    };
    report.push(
        CASE,
        "a crate the machine serves, fetched in Shikumi's sandbox",
        checksum.clone(),
        answer,
    );
    store.add_derivations(&[&drv]).await?;
    let built = store
        .build(
            &[BuildTarget {
                derivation: drv.path().clone(),
                outputs: BTreeSet::from([shikumi_action::output().clone()]),
            }],
            None,
        )
        .await?;
    let output = drv
        .output(shikumi_action::OUTPUT)
        .expect("a download has its one output");
    report.push(
        CASE,
        "the path the daemon's build of the same derivation gives",
        dir.display(output),
        built
            .iter()
            .flat_map(|answer| answer.outputs.values())
            .map(|path| dir.display(path))
            .collect::<Vec<_>>()
            .join(" "),
    );
    let at = PathBuf::from(dir.display(output));
    report.push(
        CASE,
        "the bytes the daemon's build gives",
        checksum.clone(),
        Sha256::digest(&std::fs::read(&at).map_err(io(&at))?).to_hex(),
    );
    // the toolchain's own CA bundle doesn't hold the machine's certificate, so the same fetch
    // under it has to be refused. curl's exit 60 is a certificate it can't verify.
    let answer = match sandboxed(store, (dir, work_dir), &download(toolchain)?, "untrusted").await?
    {
        Err(FetchError::Failed {
            exit: shikumi_sandbox::Exit::Code(60),
            ..
        }) => "refused for its certificate".to_owned(),
        Err(error) => error.to_string(),
        Ok(_) => "fetched".to_owned(),
    };
    report.push(
        CASE,
        "the same fetch with a CA bundle that doesn't hold the server's certificate",
        "refused for its certificate",
        answer,
    );
    Ok(())
}
