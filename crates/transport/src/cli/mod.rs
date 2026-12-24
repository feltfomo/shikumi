//! the store transport over the Nix CLI. it's the conformance oracle and the fallback that works
//! wherever a Nix CLI does, so it uses only commands every supported implementation shares and
//! runs as whatever user starts it. which command serves each operation is in
//! docs/architecture/store-transport.md.

mod derivation_json;
mod hold;
mod implementation;
pub(crate) mod process;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use shikumi_derivation::{OutputName, Sha256, StoreDerivation, StoreDir, StorePath};
use shikumi_nixlog::Event;

use self::implementation::Dialect;
use self::process::{Realised, batches, describe, realise, run, stream};
use crate::binary_cache::{CacheEntry, Durability, FileCache};
use crate::jobs::run_all;
use crate::nar::{Lazy, Verified};
use crate::{
    Answer, BuildLog, BuildTarget, Checked, Did, GcRoot, NarReader, PathInfo, SourceNar,
    StoreTransport, Told, TransportError, Trust,
};

pub use self::hold::CliHold;
pub use self::implementation::{Family, Implementation};

/// every `nix` invocation turns the command on. CppNix 2.35.3 and Lix 2.95.4 keep it experimental
/// (src/libutil/args.cc and lix/libutil/args.cc, `Command::experimentalFeature`). Determinate Nix
/// 3.24.2 stabilizes it, and naming an enabled feature again is harmless there
/// (src/libutil/experimental-features.cc, `stabilizedFeatures`).
const NIX_COMMAND: [&str; 2] = ["--extra-experimental-features", "nix-command"];

#[derive(Debug)]
pub struct CliStore {
    store_dir: StoreDir,
    implementation: Implementation,
    dialect: Dialect,
    /// where throwaway binary caches are made. it must be readable by this user only.
    work_dir: PathBuf,
    parallelism: NonZeroUsize,
}

impl CliStore {
    /// detects the implementation on the PATH. `store_dir` must be the store its CLI is
    /// configured for, since every path is computed against it.
    pub async fn connect(store_dir: StoreDir, work_dir: &Path) -> Result<Self, TransportError> {
        let stdout = run("nix", &["--version".to_owned()], None).await?;
        let text = String::from_utf8_lossy(&stdout);
        let implementation = Implementation::parse(&text).ok_or_else(|| {
            TransportError::Unsupported(format!(
                "'nix --version' printed {:?}, which isn't a CppNix, Determinate Nix or Lix version this transport can read",
                text.trim()
            ))
        })?;
        let dialect = implementation.dialect().ok_or_else(|| {
            TransportError::Unsupported(format!(
                "{} {} isn't supported: the transport needs CppNix 2.33 or later, Determinate Nix 3.24 or later, or Lix",
                implementation.family, implementation.version
            ))
        })?;
        let work_dir = std::path::absolute(work_dir).map_err(TransportError::io(work_dir))?;
        Ok(Self {
            store_dir,
            implementation,
            dialect,
            work_dir,
            parallelism: std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        })
    }

    pub fn implementation(&self) -> &Implementation {
        &self.implementation
    }

    pub fn store_dir(&self) -> &StoreDir {
        &self.store_dir
    }

    fn nix_args<'a>(&self, args: impl IntoIterator<Item = &'a str>) -> Vec<String> {
        NIX_COMMAND
            .into_iter()
            .chain(args)
            .map(str::to_owned)
            .collect()
    }

    fn parse_path(&self, command: &str, text: &str) -> Result<StorePath, TransportError> {
        self.store_dir
            .parse(text)
            .map_err(|source| TransportError::output(command, source))
    }

    /// runs `nix-store <flags> <paths>` in batches, several at once, and returns each batch's
    /// stdout in order.
    async fn nix_store_batches(
        &self,
        flags: &[&str],
        paths: &[StorePath],
    ) -> Result<Vec<String>, TransportError> {
        let batches = batches(paths.iter().collect(), |path: &&StorePath| {
            self.store_dir.as_str().len() + 1 + path.base_name().len()
        });
        let jobs = batches
            .iter()
            .map(|batch| {
                let args: Vec<String> = flags
                    .iter()
                    .map(|&flag| flag.to_owned())
                    .chain(batch.iter().map(|path| self.store_dir.display(path)))
                    .collect();
                async move { run("nix-store", &args, None).await }
            })
            .collect();
        Ok(run_all(self.parallelism, jobs)
            .await?
            .into_iter()
            .map(|stdout| String::from_utf8_lossy(&stdout).into_owned())
            .collect())
    }
}

/// what the commands of one call logged.
#[derive(Debug, Default)]
struct Logged {
    /// what each derivation's builder printed, by the `.drv`'s path. one no builder ran for has no
    /// entry.
    built: HashMap<String, BuildLog>,
    /// each store path a substituter gave.
    substituted: HashSet<String>,
}

impl Logged {
    fn read(&mut self, events: Vec<Event>) {
        let mut running = HashMap::new();
        for event in events {
            match event {
                Event::BuildStart { id, derivation } => {
                    self.built.insert(derivation.clone(), BuildLog::default());
                    running.insert(id, derivation);
                }
                Event::LogLine { id, text } => {
                    if let Some(log) = running.get(&id).and_then(|drv| self.built.get_mut(drv)) {
                        log.push(&text);
                    }
                }
                Event::SubstituteStart { path } => {
                    self.substituted.insert(path);
                }
                Event::Stop { .. } | Event::Message(_) | Event::Other => {}
            }
        }
    }

    /// what was done for `target`, and what its builder printed. only its own build's start says it
    /// was built. a store that logged nothing of it had it, or didn't say.
    fn of(&mut self, dir: &StoreDir, target: &BuildTarget, outputs: &Outputs) -> (Did, BuildLog) {
        let derivation = dir.display(&target.derivation).to_string();
        if let Some(log) = self.built.remove(&derivation) {
            return (Did::Built, log);
        }
        let substituted = outputs
            .values()
            .any(|path| self.substituted.contains(&dir.display(path).to_string()));
        let did = if substituted {
            Did::Substituted
        } else {
            Did::Had
        };
        (did, BuildLog::default())
    }
}

type Outputs = BTreeMap<OutputName, StorePath>;

impl StoreTransport for CliStore {
    type Hold = CliHold;

    // the CLI's store is the one its `nix-store` reaches from this machine, as its roots, links
    // made here, already take it to be.
    fn local(&self) -> bool {
        true
    }

    fn operations(&self) -> Option<NonZeroUsize> {
        Some(self.parallelism)
    }

    async fn options(&self) -> Result<crate::ClientOptions, TransportError> {
        crate::ClientOptions::read().await
    }

    // every command is a process of its own, so there's nothing to open ahead of one.
    async fn open(&self) -> Result<(), TransportError> {
        Ok(())
    }

    // the CLI reaches whatever store its configuration names, which may not be the one whose
    // files are at the store directory here.
    fn local_roots(&self) -> Option<crate::LocalRoots> {
        None
    }

    async fn trust(&self) -> Result<Trust, TransportError> {
        let args = self.nix_args(["store", "ping", "--json"]);
        let command = describe("nix", &args);
        let stdout = run("nix", &args, None).await?;
        let value: serde_json::Value = serde_json::from_slice(&stdout)
            .map_err(|error| TransportError::output(&command, error))?;
        // CppNix writes a boolean, and older protocol versions leave the field out.
        match value.get("trusted") {
            None | Some(serde_json::Value::Null) => Ok(Trust::Unknown),
            Some(serde_json::Value::Bool(true)) => Ok(Trust::Trusted),
            Some(serde_json::Value::Bool(false)) => Ok(Trust::Untrusted),
            Some(serde_json::Value::Number(n)) if n.as_u64() == Some(1) => Ok(Trust::Trusted),
            Some(serde_json::Value::Number(n)) if n.as_u64() == Some(0) => Ok(Trust::Untrusted),
            Some(other) => Err(TransportError::output(
                &command,
                format!("'trusted' is {other}"),
            )),
        }
    }

    async fn add_derivations(
        &self,
        derivations: &[&StoreDerivation],
    ) -> Result<Vec<StorePath>, TransportError> {
        // `nix derivation add` reads one derivation, so it's a process per derivation, with
        // independent ones added at once. it needs a derivation's inputs registered first, so each
        // waits for its inputs in the batch and nothing else. a derivation can only name inputs
        // synthesized before it, so the batch holds no cycle.
        let index: HashMap<&StorePath, usize> = derivations
            .iter()
            .enumerate()
            .map(|(i, drv)| (drv.path(), i))
            .collect();
        let waits_for: Vec<Vec<usize>> = derivations
            .iter()
            .map(|drv| {
                drv.input_derivations()
                    .filter_map(|(path, _)| index.get(path).copied())
                    .collect()
            })
            .collect();
        let args = self.nix_args(["derivation", "add"]);
        let outputs = shikumi_parallel::batch::tasks(self.parallelism, &waits_for, |i| {
            let json = derivation_json::render(self.dialect, &self.store_dir, derivations[i]);
            let args = args.clone();
            async move { run("nix", &args, Some(json)).await }
        })
        .await?;
        let command = describe("nix", &args);
        outputs
            .iter()
            .map(|stdout| self.parse_path(&command, String::from_utf8_lossy(stdout).trim()))
            .collect()
    }

    async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
        if sources.is_empty() {
            return Ok(());
        }
        let root = tempfile::Builder::new()
            .prefix("shikumi-cache-")
            .tempdir_in(&self.work_dir)
            .map_err(TransportError::io(&self.work_dir))?;
        let paths: Vec<String> = sources
            .iter()
            .map(|source| self.store_dir.display(source.address.path()))
            .collect();
        let entries = sources
            .into_iter()
            .map(|source| CacheEntry {
                info: PathInfo {
                    path: source.address.path().clone(),
                    nar_hash: *source.address.nar_hash(),
                    nar_size: source.nar_size,
                    references: source.address.references().clone(),
                    deriver: None,
                },
                content_address: Some(source.address.content_address()),
                nar: source.nar,
            })
            .collect();
        // no other CLI command adds a NAR with references, since `nix store add` and
        // `nix-store --add` take none. the cache lives only until `nix copy` has read it, below.
        let cache = FileCache::open(root.path(), &self.store_dir, Durability::Flushed).await?;
        cache.put(entries, self.parallelism.get()).await?;
        let from = cache.url();
        // sources that refer to each other have to arrive in order, so the batches run one after
        // another. `nix copy` orders the paths inside one batch by their references itself.
        for batch in batches(paths, String::len) {
            let mut args = self.nix_args(["copy", "--no-recursive", "--from", &from]);
            args.extend(batch);
            run("nix", &args, None).await?;
        }
        let path = root.path().to_owned();
        shikumi_parallel::blocking(move || root.close())
            .await
            .map_err(TransportError::io(&path))
    }

    async fn build(
        &self,
        targets: &[BuildTarget],
        told: Option<Told>,
    ) -> Result<Vec<Answer>, TransportError> {
        // `drv!output` makes `nix-store --realise` print exactly one line per argument, in
        // argument order, on every implementation. that's what lets the lines be matched back.
        let wanted: Vec<(usize, &OutputName, String)> = targets
            .iter()
            .enumerate()
            .flat_map(|(index, target)| {
                target.outputs.iter().map(move |output| {
                    let arg = format!("{}!{output}", self.store_dir.display(&target.derivation));
                    (index, output, arg)
                })
            })
            .collect();
        let batches = batches(wanted, |(_, _, arg)| arg.len());
        let jobs = batches
            .iter()
            .map(|batch| {
                // the common options every implementation's `nix-store` takes. each invocation
                // builds its batch at once, as the worker transport's request does. `nix-store` is
                // itself the client, so it tells the daemon its own configuration for the rest.
                let told = told.map(|told| {
                    [
                        "--cores".to_owned(),
                        told.cores.to_string(),
                        "--max-jobs".to_owned(),
                        batch.len().to_string(),
                    ]
                });
                let args: Vec<String> = told
                    .into_iter()
                    .flatten()
                    .chain(batch.iter().map(|(_, _, arg)| arg.clone()))
                    .collect();
                async move {
                    let Realised { paths, events } = realise(&args).await?;
                    Ok((paths?, events))
                }
            })
            .collect();
        let outputs = run_all(self.parallelism, jobs).await?;
        let mut built = vec![Outputs::new(); targets.len()];
        let mut logged = Logged::default();
        for (batch, (stdout, events)) in batches.into_iter().zip(outputs) {
            logged.read(events);
            let command = "nix-store --realise";
            let text = String::from_utf8_lossy(&stdout);
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() != batch.len() {
                return Err(TransportError::output(
                    command,
                    format!("{} paths for {} outputs", lines.len(), batch.len()),
                ));
            }
            for ((index, output, _), line) in batch.into_iter().zip(lines) {
                built[index].insert(output.clone(), self.parse_path(command, line)?);
            }
        }
        Ok(targets
            .iter()
            .zip(built)
            .map(|(target, outputs)| {
                let (did, log) = logged.of(&self.store_dir, target, &outputs);
                Answer { outputs, did, log }
            })
            .collect())
    }

    async fn check(&self, targets: &[BuildTarget]) -> Result<Vec<Checked>, TransportError> {
        let jobs = targets
            .iter()
            .map(|target| {
                let args: Vec<String> = std::iter::once("--check".to_owned())
                    .chain(target.outputs.iter().map(|output| {
                        format!("{}!{output}", self.store_dir.display(&target.derivation))
                    }))
                    .collect();
                async move {
                    let Realised { paths, events } = realise(&args).await?;
                    match paths {
                        Ok(_) => Ok((true, events)),
                        // a check whose bytes differ fails the command with 104. Lix 2.95.4 exits
                        // 1 with this message instead. the conformance checks hold every
                        // implementation to one of the two.
                        Err(TransportError::Failed { status, stderr, .. })
                            if status.code() == Some(104)
                                || stderr.contains("may not be deterministic") =>
                        {
                            Ok((false, events))
                        }
                        Err(error) => Err(error),
                    }
                }
            })
            .collect();
        let checked = run_all(self.parallelism, jobs).await?;
        Ok(targets
            .iter()
            .zip(checked)
            .map(|(target, (same, events))| {
                let mut logged = Logged::default();
                logged.read(events);
                let (_, log) = logged.of(&self.store_dir, target, &Outputs::new());
                Checked { same, log }
            })
            .collect())
    }

    /// holds through a store server of the hold's own, which takes a temporary root on each path,
    /// valid or not yet, and keeps it until the hold goes. see [`hold`].
    async fn hold(
        &self,
        hold: &CliHold,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        hold.grow(&self.store_dir, paths).await
    }

    async fn query_valid(
        &self,
        paths: &[StorePath],
    ) -> Result<BTreeSet<StorePath>, TransportError> {
        let command = "nix-store --check-validity --print-invalid";
        let mut valid: BTreeSet<StorePath> = paths.iter().cloned().collect();
        for stdout in self
            .nix_store_batches(&["--check-validity", "--print-invalid"], paths)
            .await?
        {
            for line in stdout.lines() {
                valid.remove(&self.parse_path(command, line)?);
            }
        }
        Ok(valid)
    }

    async fn query_path_info(&self, paths: &[StorePath]) -> Result<Vec<PathInfo>, TransportError> {
        let mut found: HashMap<StorePath, PathInfo> = HashMap::with_capacity(paths.len());
        for stdout in self.nix_store_batches(&["--dump-db"], paths).await? {
            for info in self.parse_registrations(&stdout)? {
                found.insert(info.path.clone(), info);
            }
        }
        paths
            .iter()
            .map(|path| {
                found.get(path).cloned().ok_or_else(|| {
                    TransportError::output("nix-store --dump-db", format!("no entry for {path}"))
                })
            })
            .collect()
    }

    fn read_nar(&self, info: &PathInfo) -> NarReader {
        let path = self.store_dir.display(&info.path);
        let args = vec!["--dump".to_owned(), path.clone()];
        let opening = async move {
            stream("nix-store", &args)
                .await
                .map(|streamed| Box::new(streamed) as NarReader)
        };
        Box::new(Verified::new(Lazy::new(Box::pin(opening)), path, info))
    }

    async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
        // `nix-store --realise --add-root` makes the link and registers it with the daemon as an
        // indirect root on every implementation (`IndirectRootStore::addPermRoot` in CppNix
        // 2.35.3 `src/libstore/indirect-root-store.cc`, and in Lix 2.95.4 and 2.96.0
        // `lix/libstore/gc.cc`). it's one root per invocation, since given several paths it
        // numbers the links itself.
        let jobs = roots
            .iter()
            .map(|root| {
                let args = vec![
                    "--realise".to_owned(),
                    self.store_dir.display(&root.path),
                    "--add-root".to_owned(),
                    root.link.to_string_lossy().into_owned(),
                ];
                async move { run("nix-store", &args, None).await.map(drop) }
            })
            .collect();
        run_all(self.parallelism, jobs).await.map(drop)
    }
}

impl CliStore {
    /// reads `nix-store --dump-db` output: per path, its absolute path, the NAR hash in hex, the
    /// NAR size, the deriver or an empty line, the reference count and the references. the format
    /// is `makeValidityRegistration` in CppNix 2.35.3 `src/libstore/store-api.cc`, unchanged in
    /// Lix 2.95.4.
    fn parse_registrations(&self, text: &str) -> Result<Vec<PathInfo>, TransportError> {
        let command = "nix-store --dump-db";
        let truncated = || TransportError::output(command, "a registration ends early");
        let mut lines = text.lines();
        let mut out = Vec::new();
        while let Some(path) = lines.next() {
            let path = self.parse_path(command, path)?;
            let nar_hash = Sha256::parse_hex(lines.next().ok_or_else(truncated)?)
                .map_err(|source| TransportError::output(command, source))?;
            let nar_size = lines
                .next()
                .ok_or_else(truncated)?
                .parse()
                .map_err(|error| TransportError::output(command, error))?;
            let deriver = match lines.next().ok_or_else(truncated)? {
                "" => None,
                deriver => Some(self.parse_path(command, deriver)?),
            };
            let count: usize = lines
                .next()
                .ok_or_else(truncated)?
                .parse()
                .map_err(|error| TransportError::output(command, error))?;
            let references = (0..count)
                .map(|_| self.parse_path(command, lines.next().ok_or_else(truncated)?))
                .collect::<Result<_, _>>()?;
            out.push(PathInfo {
                path,
                nar_hash,
                nar_size,
                references,
                deriver,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> CliStore {
        CliStore {
            store_dir: StoreDir::default(),
            implementation: Implementation::parse("nix (Nix) 2.35.3").unwrap(),
            dialect: Dialect::V4,
            work_dir: PathBuf::from("/tmp"),
            parallelism: NonZeroUsize::MIN,
        }
    }

    #[test]
    fn dump_db_registrations_parse_with_and_without_derivers() {
        let a = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a";
        let b = "/nix/store/1mdqa9w1p6cmli6976v4wi0sw9r4p5pr-b";
        let drv = "/nix/store/2mdqa9w1p6cmli6976v4wi0sw9r4p5pr-b.drv";
        let hash = Sha256::digest(b"").to_hex();
        let text = format!("{a}\n{hash}\n120\n\n0\n{b}\n{hash}\n8\n{drv}\n2\n{a}\n{b}\n");
        let infos = store().parse_registrations(&text).unwrap();
        assert_eq!(infos.len(), 2);
        assert_eq!(infos[0].nar_size, 120);
        assert_eq!(infos[0].deriver, None);
        assert!(infos[0].references.is_empty());
        assert_eq!(infos[1].deriver.as_ref().unwrap().name(), "b.drv");
        assert_eq!(infos[1].references.len(), 2);
    }

    #[test]
    fn a_truncated_registration_is_an_error() {
        let a = "/nix/store/0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-a";
        let text = format!("{a}\n{}\n120\n\n2\n{a}\n", Sha256::digest(b"").to_hex());
        assert!(matches!(
            store().parse_registrations(&text),
            Err(TransportError::Output { .. })
        ));
    }
}
