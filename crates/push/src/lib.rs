//! the push path, the one component every upload to a shared binary cache goes through, and the
//! one that refuses what a shared cache must never hold. docs/architecture/provenance.md, "The
//! push path", says what it refuses, what it leaves out and why.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use shikumi_cache::{CacheError, Recording};
use shikumi_derivation::{StoreDir, StorePath};
use shikumi_state::{Database, Evidence, Provenance, Redistribution, Reproducibility, StateError};
use shikumi_transport::binary_cache::{CacheEntry, FileCache};
use shikumi_transport::{BuildTarget, PathInfo, StoreTransport, TransportError};

/// who can read the cache a push goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Audience {
    /// anyone, so a path marked not redistributable is refused.
    Public,
    /// only the people its owner lets in, such as a company's own cache.
    Private,
}

/// why a push was refused, one entry per path that refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// a path asked for has no provenance record.
    Unrecorded { path: StorePath },
    /// `path`, reached from the pushed `root`, is asserted. it's in the runtime closure, or among
    /// the inputs of the derivation that built a path in it.
    Asserted { path: StorePath, root: StorePath },
    /// `path`, reached from the pushed `root`, may not go to a public cache.
    NotRedistributable { path: StorePath, root: StorePath },
}

#[derive(Debug)]
pub enum PushError {
    /// `confirm` is every asserted output under what was refused, each after those it was built
    /// from. confirming them in that order lifts what `refusals` says is asserted.
    Refused {
        refusals: Vec<Refusal>,
        confirm: Vec<StorePath>,
    },
    /// paths of the closure that were collected after the walk found them and before the push
    /// could hold them, or an input neither the store nor the cache has. nothing is uploaded.
    Gone(Vec<StorePath>),
    State(StateError),
    Transport(TransportError),
    /// Shikumi's cache couldn't give an input the store lacks.
    Cache(CacheError),
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused { refusals, confirm } => {
                f.write_str("refusing the push, and uploading nothing:")?;
                for refusal in refusals {
                    match refusal {
                        Refusal::Unrecorded { path } => write!(
                            f,
                            "\n  '{}' has no provenance record, so nothing vouches for it",
                            path.base_name()
                        )?,
                        Refusal::Asserted { path, root } => write!(
                            f,
                            "\n  '{}', which '{}' needs, is asserted and no sandboxed build has confirmed it",
                            path.base_name(),
                            root.base_name()
                        )?,
                        Refusal::NotRedistributable { path, root } => write!(
                            f,
                            "\n  '{}', which '{}' needs, is marked not redistributable and the cache is public",
                            path.base_name(),
                            root.base_name()
                        )?,
                    }
                }
                if !confirm.is_empty() {
                    f.write_str(
                        "\nto lift that, confirm each of these with a sandboxed build of the \
                         derivation that gave it, in this order, and push again:",
                    )?;
                    for path in confirm {
                        write!(f, "\n  '{}'", path.base_name())?;
                    }
                }
                Ok(())
            }
            Self::Gone(paths) => {
                f.write_str("the push needs these paths, which the store no longer has and nothing else holds, so nothing was uploaded:")?;
                for path in paths {
                    write!(f, "\n  '{}'", path.base_name())?;
                }
                Ok(())
            }
            Self::State(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
            Self::Cache(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PushError {}

impl From<StateError> for PushError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<TransportError> for PushError {
    fn from(error: TransportError) -> Self {
        Self::Transport(error)
    }
}

impl From<CacheError> for PushError {
    fn from(error: CacheError) -> Self {
        match error {
            CacheError::State(error) => Self::State(error),
            CacheError::Transport(error) => Self::Transport(error),
            error => Self::Cache(error),
        }
    }
}

/// what a push did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pushed {
    /// paths in the closure of what was pushed and shared.
    pub closure: usize,
    /// paths the cache didn't list, which were uploaded.
    pub uploaded: usize,
    /// NAR bytes uploaded.
    pub bytes: u64,
    /// each pushed path left out, with what it rests on and why, in the order found.
    pub skipped: Vec<Skipped>,
}

/// a pushed path the push left out, and its closure with it unless another pushed path needs it.
/// it rests on what `derivation` gave, which nothing vouches for as reproducible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub path: StorePath,
    pub derivation: StorePath,
    pub why: Unshared,
}

/// why what a derivation gave isn't shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unshared {
    /// two of its builds gave different bytes, found as the evidence says.
    Irreproducible(Evidence),
    /// it was never built twice, and the store no longer has it to build.
    Unchecked,
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.why {
            Unshared::Irreproducible(evidence) => write!(
                f,
                "'{}' left out: it rests on '{}', which isn't reproducible: its output {}",
                self.path.base_name(),
                self.derivation.base_name(),
                evidence.says()
            ),
            Unshared::Unchecked => write!(
                f,
                "'{}' left out: it rests on '{}', which was never built twice, and the store no longer has it to build",
                self.path.base_name(),
                self.derivation.base_name()
            ),
        }
    }
}

/// where a push finds what its derivations read that the store lacks, and what's recorded of it.
#[derive(Debug, Clone, Copy)]
pub struct Exporting<'a> {
    pub cached: &'a shikumi_cache::Cache,
    pub dir: &'a StoreDir,
}

/// pushes `paths` and their closure to `cache`, a local file binary cache, at most `limit` NARs at
/// once, or refuses. docs/architecture/provenance.md, under The push path, says what its walks
/// cost. the upload sends only the paths the cache doesn't list. the closure is held from the
/// walk's end until the upload's, so a collection meanwhile can't take a NAR the push is about to
/// read. a collection that took a path before the hold fails the push before anything is
/// uploaded.
pub async fn push<T: StoreTransport + Send + Sync>(
    store: &Recording<T>,
    exporting: Exporting<'_>,
    cache: &FileCache,
    audience: Audience,
    paths: &[StorePath],
    limit: usize,
) -> Result<Pushed, PushError> {
    let database = &exporting.cached.database;
    let closure = Closure::walk(store, paths).await?;
    // held for the whole push, so every NAR the walk found is still there when it's read.
    let walked: Vec<StorePath> = closure
        .entries
        .iter()
        .map(|(info, _)| info.path.clone())
        .collect();
    let hold = T::Hold::default();
    let valid = store.hold(&hold, &walked).await?;
    if valid.len() < walked.len() {
        return Err(PushError::Gone(
            walked
                .into_iter()
                .filter(|path| !valid.contains(path))
                .collect(),
        ));
    }
    let inputs = derivation_inputs(store, &closure).await?;
    // the walk's results move into the read and back out, rather than being copied for it.
    let (closure, inputs, records) = database
        .read_blocking(move |read| {
            let records = read.outputs(
                closure
                    .entries
                    .iter()
                    .map(|(info, _)| &info.path)
                    .chain(inputs.iter().map(|(path, _)| path)),
            )?;
            Ok((closure, inputs, records))
        })
        .await?;

    let mut refusals = Vec::new();
    for path in paths {
        if !records.contains_key(path) {
            refusals.push(Refusal::Unrecorded { path: path.clone() });
        }
    }
    let reached = closure
        .entries
        .iter()
        .map(|(info, root)| (&info.path, *root))
        .chain(inputs.iter().map(|(path, root)| (path, *root)));
    let mut seen = BTreeSet::new();
    for (path, root) in reached {
        let Some(record) = records.get(path) else {
            continue;
        };
        if !seen.insert(path) {
            continue;
        }
        if record.facts.provenance == Provenance::Asserted {
            refusals.push(Refusal::Asserted {
                path: path.clone(),
                root: paths[root].clone(),
            });
        }
        if audience == Audience::Public && record.facts.redistribution == Redistribution::Forbidden
        {
            refusals.push(Refusal::NotRedistributable {
                path: path.clone(),
                root: paths[root].clone(),
            });
        }
    }
    if !refusals.is_empty() {
        let asserted = refusals
            .iter()
            .filter_map(|refusal| match refusal {
                Refusal::Asserted { path, .. } => Some(path.clone()),
                Refusal::Unrecorded { .. } | Refusal::NotRedistributable { .. } => None,
            })
            .collect();
        let confirm = unconfirmed(store, database, asserted).await?;
        return Err(PushError::Refused { refusals, confirm });
    }
    drop(inputs);
    // each pushed path's own runtime closure, so one resting on a marked derivation is skipped
    // without taking a path another pushed path needs with it.
    let infos: HashMap<&StorePath, &PathInfo> = closure
        .entries
        .iter()
        .map(|(info, _)| (&info.path, info))
        .collect();
    let owned: Vec<BTreeSet<StorePath>> = paths
        .iter()
        .map(|path| {
            let mut reached = BTreeSet::from([path.clone()]);
            let mut level = vec![path];
            while let Some(next) = level.pop() {
                for reference in infos
                    .get(next)
                    .map(|info| &info.references)
                    .into_iter()
                    .flatten()
                {
                    if reached.insert(reference.clone()) {
                        level.push(reference);
                    }
                }
            }
            reached
        })
        .collect();
    let reached: Vec<(StorePath, usize)> = owned
        .iter()
        .enumerate()
        .flat_map(|(root, reached)| reached.iter().map(move |path| (path.clone(), root)))
        .collect();
    let cone = Cone::walk(store, database, reached).await?;
    check(store, exporting, &cone).await?;

    let derivations: BTreeSet<StorePath> = cone
        .derivations
        .iter()
        .map(|(drv, _)| drv.clone())
        .collect();
    let known = database
        .read_blocking(move |read| read.reproducibility(&derivations))
        .await?;
    let mut skipped = Vec::new();
    let mut skips = vec![false; paths.len()];
    for (derivation, root) in &cone.derivations {
        let why = match known.get(derivation) {
            Some(Reproducibility::Reproducible) => continue,
            Some(Reproducibility::Irreproducible(evidence)) => Unshared::Irreproducible(*evidence),
            None => Unshared::Unchecked,
        };
        skips[*root] = true;
        skipped.push(Skipped {
            path: paths[*root].clone(),
            derivation: derivation.clone(),
            why,
        });
    }
    let shared: BTreeSet<&StorePath> = owned
        .iter()
        .zip(&skips)
        .filter(|(_, skip)| !**skip)
        .flat_map(|(reached, _)| reached.iter())
        .collect();

    let size = shared.len();
    let listed = cache.listed(walked).await?;
    let entries: Vec<CacheEntry> = closure
        .entries
        .into_iter()
        .filter(|(info, _)| shared.contains(&info.path) && !listed.contains(&info.path))
        .map(|(info, _)| CacheEntry {
            nar: store.read_nar(&info),
            info,
            // [`PathInfo`] doesn't carry whether a path is content-addressed. an unsigned path that
            // doesn't say so has to be signed before a substituter takes it, outside the push path.
            content_address: None,
        })
        .collect();
    let uploaded = entries.len();
    let bytes = cache.put(entries, limit).await?;
    Ok(Pushed {
        closure: size,
        uploaded,
        bytes,
        skipped,
    })
}

/// the derivations in the action index that what's pushed rests on. that's each one that gave a
/// path the push reached, then each one that gave an input of those, and so on, each with the
/// index of the first pushed path that reached it. a derivation the store no longer has ends its
/// branch, since its inputs can't be read.
struct Cone {
    derivations: Vec<(StorePath, usize)>,
    /// those of them the store still has.
    valid: BTreeSet<StorePath>,
}

impl Cone {
    /// walks level by level. a path the index doesn't hold, such as a toolchain, ends its branch.
    async fn walk<T: StoreTransport>(
        store: &T,
        database: &Database,
        reached: Vec<(StorePath, usize)>,
    ) -> Result<Self, PushError> {
        // a path is walked once for each pushed path that reaches it, so each pushed path's cone
        // is its own.
        let mut seen: HashSet<(StorePath, usize)> = reached.iter().cloned().collect();
        let mut derivations = Vec::new();
        let mut valid = BTreeSet::new();
        let mut level = reached;
        while !level.is_empty() {
            let mut roots_of: HashMap<StorePath, Vec<usize>> = HashMap::new();
            for (path, root) in level {
                roots_of.entry(path).or_default().push(root);
            }
            let lookup: Vec<StorePath> = roots_of.keys().cloned().collect();
            let found = database
                .read_blocking(move |read| read.derivations_of(&lookup))
                .await?;
            let mut drv_roots: HashMap<StorePath, Vec<usize>> = HashMap::new();
            for (output, derivation) in found {
                for &root in &roots_of[&output] {
                    if seen.insert((derivation.clone(), root)) {
                        derivations.push((derivation.clone(), root));
                        drv_roots.entry(derivation.clone()).or_default().push(root);
                    }
                }
            }
            let fresh: Vec<StorePath> = drv_roots.keys().cloned().collect();
            let present: Vec<StorePath> = store.query_valid(&fresh).await?.into_iter().collect();
            valid.extend(present.iter().cloned());
            level = Vec::new();
            for info in store.query_path_info(&present).await? {
                for &root in &drv_roots[&info.path] {
                    for input in &info.references {
                        if seen.insert((input.clone(), root)) {
                            level.push((input.clone(), root));
                        }
                    }
                }
            }
        }
        Ok(Self { derivations, valid })
    }
}

/// every asserted output that `paths`, asserted themselves, rest on, and those paths, each after
/// what it was built from, which is the order confirming them works in. it goes from an output to
/// the inputs of the derivation that gave it, and through a path nothing recorded, such as a node,
/// to what that refers to. it runs only for a refusal, one round of queries for each level down.
async fn unconfirmed<T: StoreTransport>(
    store: &T,
    database: &Database,
    paths: Vec<StorePath>,
) -> Result<Vec<StorePath>, PushError> {
    let mut asserted: HashSet<StorePath> = HashSet::new();
    let mut under: HashMap<StorePath, Vec<StorePath>> = HashMap::new();
    let mut reached: HashSet<StorePath> = paths.iter().cloned().collect();
    let mut level = paths.clone();
    while !level.is_empty() {
        let asked = level.clone();
        let (records, gave) = database
            .read_blocking(move |read| Ok((read.outputs(&asked)?, read.derivations_of(&asked)?)))
            .await?;
        let gave: HashMap<StorePath, StorePath> = gave.into_iter().collect();
        // what's read for each path: the derivation that gave it, or the path itself where nothing
        // recorded it. a built or signed output has nothing under it to confirm.
        let mut read_for: HashMap<StorePath, Vec<StorePath>> = HashMap::new();
        for path in level {
            let record = records.get(&path);
            if record.is_some_and(|record| record.facts.provenance != Provenance::Asserted) {
                continue;
            }
            if record.is_some() {
                asserted.insert(path.clone());
            }
            let from = gave.get(&path).unwrap_or(&path).clone();
            read_for.entry(from).or_default().push(path);
        }
        let from: Vec<StorePath> = read_for.keys().cloned().collect();
        let valid: Vec<StorePath> = store.query_valid(&from).await?.into_iter().collect();
        level = Vec::new();
        for info in store.query_path_info(&valid).await? {
            for path in &read_for[&info.path] {
                let inputs = info.references.iter().filter(|input| *input != path);
                under.insert(path.clone(), inputs.cloned().collect());
            }
            for input in info.references {
                if reached.insert(input.clone()) {
                    level.push(input);
                }
            }
        }
    }
    let mut ordered = Vec::with_capacity(asserted.len());
    let mut entered: HashSet<StorePath> = HashSet::new();
    // each path twice: first to put what's under it before it, then to take its own place.
    let mut stack: Vec<(StorePath, bool)> =
        paths.into_iter().rev().map(|path| (path, false)).collect();
    while let Some((path, under_it_done)) = stack.pop() {
        if under_it_done {
            if asserted.contains(&path) {
                ordered.push(path);
            }
        } else if entered.insert(path.clone()) {
            let inputs = under.remove(&path).unwrap_or_default();
            stack.push((path, true));
            stack.extend(inputs.into_iter().map(|input| (input, false)));
        }
    }
    Ok(ordered)
}

/// the build-twice check of `derivations` alone, as a push runs it over what it rests on, with
/// nothing walked and nothing uploaded, recording what it finds in `database`. returns the outputs
/// its builds gave, which its caller names as added when they weren't there before.
pub async fn check_reproducibility<T: StoreTransport + Send + Sync>(
    store: &Recording<T>,
    exporting: Exporting<'_>,
    derivations: &[StorePath],
) -> Result<Vec<StorePath>, PushError> {
    let valid = store.query_valid(derivations).await?;
    let cone = Cone {
        derivations: derivations.iter().map(|drv| (drv.clone(), 0)).collect(),
        valid,
    };
    check(store, exporting, &cone).await
}

/// puts in the store each input `derivations` name that it lacks and Shikumi's cache has, held in
/// `hold`. an input neither has fails the check by name, where the daemon would refuse the build
/// without one.
async fn export_inputs<T: StoreTransport + Send + Sync>(
    store: &Recording<T>,
    exporting: Exporting<'_>,
    derivations: &[StorePath],
    hold: &T::Hold,
) -> Result<(), PushError> {
    let inputs: BTreeSet<StorePath> = store
        .query_path_info(derivations)
        .await?
        .into_iter()
        .flat_map(|info| info.references)
        // the daemon builds what another derivation gives.
        .filter(|input| !input.name().ends_with(".drv"))
        .collect();
    let shikumi_cache::Published { missing, .. } = shikumi_cache::publish(
        store,
        (exporting.cached, exporting.dir),
        hold,
        inputs.into_iter().collect(),
    )
    .await?;
    if missing.is_empty() {
        Ok(())
    } else {
        Err(PushError::Gone(missing))
    }
}

/// the build-twice check, for each derivation in `cone` the database has no reproducibility for,
/// whose `.drv` the store still has. docs/architecture/provenance.md, "Reproducibility", says how
/// it builds each again and what it costs.
async fn check<T: StoreTransport + Send + Sync>(
    store: &Recording<T>,
    exporting: Exporting<'_>,
    cone: &Cone,
) -> Result<Vec<StorePath>, PushError> {
    let database = &exporting.cached.database;
    let all: Vec<StorePath> = cone
        .derivations
        .iter()
        .map(|(drv, _)| drv.clone())
        .collect();
    let (known, actions) = database
        .read_blocking(move |read| Ok((read.reproducibility(&all)?, read.actions(&all)?)))
        .await?;
    // a derivation more than one pushed path rests on is checked once.
    let unchecked: Vec<StorePath> = cone
        .derivations
        .iter()
        .map(|(drv, _)| drv)
        .filter(|drv| !known.contains_key(*drv) && cone.valid.contains(*drv))
        .filter(|drv| actions.contains_key(*drv))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if unchecked.is_empty() {
        return Ok(Vec::new());
    }
    let recorded_outputs: Vec<StorePath> =
        unchecked.iter().map(|drv| actions[drv].clone()).collect();
    let records = database
        .read_blocking(move |read| read.outputs(&recorded_outputs))
        .await?;
    let targets: Vec<BuildTarget> = unchecked
        .iter()
        .map(|drv| BuildTarget {
            derivation: drv.clone(),
            outputs: BTreeSet::from([shikumi_action::output().clone()]),
        })
        .collect();
    // held until both builds are done.
    let hold = T::Hold::default();
    export_inputs(store, exporting, &unchecked, &hold).await?;
    // a build's outputs have had their rows since the `.drv` it builds was added.
    let built = store.build(&targets, None).await?;
    let outputs: Vec<StorePath> = built
        .iter()
        .map(|answer| answer.outputs[shikumi_action::output()].clone())
        .collect();
    let infos = store.query_path_info(&outputs).await?;
    let hashes: HashMap<StorePath, shikumi_derivation::Sha256> = infos
        .into_iter()
        .map(|info| (info.path, info.nar_hash))
        .collect();
    let mut differed = Vec::new();
    let mut again = Vec::new();
    for ((drv, target), output) in unchecked.iter().zip(targets).zip(&outputs) {
        let recorded = records
            .get(&actions[drv])
            .map(|record| record.facts.nar_hash);
        if recorded.is_some_and(|recorded| hashes.get(output) != Some(&recorded)) {
            differed.push(drv.clone());
        } else {
            again.push((drv.clone(), target));
        }
    }
    let targets: Vec<BuildTarget> = again.iter().map(|(_, target)| target.clone()).collect();
    let checked = store.check(&targets).await?;
    let mut reproducible = Vec::new();
    for ((drv, _), checked) in again.into_iter().zip(checked) {
        if checked.same {
            reproducible.push(drv);
        } else {
            differed.push(drv);
        }
    }
    database
        .write_blocking(move |write| {
            for drv in &differed {
                write.mark_irreproducible(drv, Evidence::Checked)?;
            }
            for drv in &reproducible {
                write.record_reproducible(drv)?;
            }
            Ok(())
        })
        .await?;
    Ok(outputs)
}

/// the runtime closure of the paths pushed, in the order the walk reached them, each with the
/// index of the first pushed path that reached it, for a refusal to name.
struct Closure {
    entries: Vec<(PathInfo, usize)>,
}

impl Closure {
    /// walks the references breadth first, one path-info query per level.
    async fn walk<T: StoreTransport>(store: &T, paths: &[StorePath]) -> Result<Self, PushError> {
        // every path the walk has reached, queried or not. a level's infos come back in the
        // order it was asked for, so a path's place in `entries` is the order it was reached in.
        let mut reached: HashSet<StorePath> = HashSet::new();
        let mut entries = Vec::new();
        let mut level: Vec<(StorePath, usize)> = Vec::new();
        for (root, path) in paths.iter().enumerate() {
            if reached.insert(path.clone()) {
                level.push((path.clone(), root));
            }
        }
        while !level.is_empty() {
            let (batch, roots): (Vec<StorePath>, Vec<usize>) =
                std::mem::take(&mut level).into_iter().unzip();
            let infos = store.query_path_info(&batch).await?;
            for (info, root) in infos.into_iter().zip(roots) {
                for reference in &info.references {
                    if reached.insert(reference.clone()) {
                        level.push((reference.clone(), root));
                    }
                }
                entries.push((info, root));
            }
        }
        Ok(Self { entries })
    }
}

/// the direct inputs of the derivations that built paths in the closure and are still in the
/// store, each with the index of the pushed path it's checked for.
async fn derivation_inputs<T: StoreTransport>(
    store: &T,
    closure: &Closure,
) -> Result<Vec<(StorePath, usize)>, PushError> {
    let mut root_of: HashMap<&StorePath, usize> = HashMap::new();
    for (info, root) in &closure.entries {
        if let Some(deriver) = &info.deriver {
            root_of.entry(deriver).or_insert(*root);
        }
    }
    let derivers: Vec<StorePath> = root_of.keys().map(|path| (*path).clone()).collect();
    let valid: Vec<StorePath> = store.query_valid(&derivers).await?.into_iter().collect();
    let infos = store.query_path_info(&valid).await?;
    Ok(infos
        .into_iter()
        .flat_map(|info| {
            let root = root_of[&info.path];
            info.references.into_iter().map(move |input| (input, root))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use shikumi_derivation::{NarNode, References, Sha256, StoreDir, StoreName};
    use shikumi_state::{Facts, OutputRecord};
    use shikumi_transport::binary_cache::Durability;
    use shikumi_transport::{MemoryHold, MemoryStore};

    use super::*;

    struct World {
        _directory: tempfile::TempDir,
        store: std::sync::Arc<MemoryStore>,
        recording: Recording<MemoryStore>,
        cached: shikumi_cache::Cache,
        database: Database,
        cache: FileCache,
        runtime: tokio::runtime::Runtime,
    }

    impl World {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let cache = runtime
                .block_on(FileCache::open(
                    &directory.path().join("cache"),
                    &StoreDir::default(),
                    Durability::Synced,
                ))
                .unwrap();
            let store = std::sync::Arc::new(MemoryStore::default());
            let database = Database::open(&directory.path().join("state.sqlite")).unwrap();
            Self {
                recording: Recording::new(
                    store.clone(),
                    database.clone(),
                    shikumi_cache::Adder::Build,
                ),
                cached: shikumi_cache::Cache::new(
                    shikumi_cache::CacheDir::new(directory.path().join("shikumi")),
                    database.clone(),
                ),
                database,
                _directory: directory,
                store,
                cache,
                runtime,
            }
        }

        /// a valid path naming `references`, built by `deriver`, recorded with `provenance` or
        /// not recorded at all.
        fn path(
            &self,
            name: &str,
            references: &[&StorePath],
            deriver: Option<&StorePath>,
            provenance: Option<Provenance>,
        ) -> StorePath {
            let nar = NarNode::regular(false, name.as_bytes().to_vec())
                .to_nar()
                .unwrap();
            let references: BTreeSet<StorePath> = references.iter().map(|p| (*p).clone()).collect();
            let path = StoreDir::default()
                .source_address(
                    &StoreName::new(name).unwrap(),
                    nar.hash,
                    References::new(references.clone()),
                )
                .unwrap()
                .path()
                .clone();
            self.store
                .insert_built(path.clone(), references, deriver.cloned(), nar.bytes);
            if let Some(provenance) = provenance {
                self.record(&path, provenance, Redistribution::Allowed);
            }
            path
        }

        fn record(&self, path: &StorePath, provenance: Provenance, redistribution: Redistribution) {
            let nar_hash: Sha256 = self
                .runtime
                .block_on(self.store.query_path_info(std::slice::from_ref(path)))
                .unwrap()[0]
                .nar_hash;
            let record = OutputRecord {
                path: path.clone(),
                facts: Facts {
                    provenance,
                    nar_hash,
                    redistribution,
                    family: None,
                    home: shikumi_state::Home::Store,
                },
            };
            self.database
                .write(move |write| write.record_outputs(&[record]))
                .unwrap();
        }

        fn push(&self, audience: Audience, paths: &[&StorePath]) -> Result<Pushed, PushError> {
            let paths: Vec<StorePath> = paths.iter().map(|p| (*p).clone()).collect();
            self.runtime.block_on(push(
                &self.recording,
                Exporting {
                    cached: &self.cached,
                    dir: &StoreDir::default(),
                },
                &self.cache,
                audience,
                &paths,
                4,
            ))
        }

        /// what the cache lists, read from its directory rather than through the push path.
        fn listed(&self) -> BTreeSet<String> {
            std::fs::read_dir(self.cache.root())
                .unwrap()
                .filter_map(|entry| {
                    let name = entry.unwrap().file_name().into_string().unwrap();
                    name.strip_suffix(".narinfo").map(str::to_owned)
                })
                .collect()
        }
    }

    impl World {
        /// a derivation with an `out`, reading `inputs`, added to the store.
        fn derivation(
            &self,
            name: &str,
            inputs: &[&StorePath],
        ) -> shikumi_derivation::StoreDerivation {
            let mut drv = shikumi_derivation::Derivation::new(
                StoreName::new(name).unwrap(),
                shikumi_derivation::Outputs::InputAddressed(BTreeSet::from([
                    shikumi_action::output().clone(),
                ])),
                "x86_64-linux",
                "/bin/sh",
            );
            for input in inputs {
                drv.input_source((*input).clone());
            }
            let drv = StoreDir::default().synthesize(drv).unwrap();
            self.runtime
                .block_on(self.store.add_derivations(&[&drv]))
                .unwrap();
            drv
        }

        /// what a build of `drv` gave, as its action recorded it: a valid content-addressed path
        /// whose bytes are the ones this store's builds give `drv`, recorded `provenance`.
        fn built(
            &self,
            drv: &shikumi_derivation::StoreDerivation,
            name: &str,
            provenance: Provenance,
        ) -> StorePath {
            let output = self.output(name, drv.path().to_string().into_bytes(), provenance);
            self.action(drv, &output, provenance);
            output
        }

        fn output(&self, name: &str, bytes: Vec<u8>, provenance: Provenance) -> StorePath {
            let nar = NarNode::regular(false, bytes).to_nar().unwrap();
            let path = StoreDir::default()
                .source_address(
                    &StoreName::new(name).unwrap(),
                    nar.hash,
                    References::new(BTreeSet::new()),
                )
                .unwrap()
                .path()
                .clone();
            self.store
                .insert_built(path.clone(), BTreeSet::new(), None, nar.bytes);
            self.record(&path, provenance, Redistribution::Allowed);
            path
        }

        fn action(
            &self,
            drv: &shikumi_derivation::StoreDerivation,
            output: &StorePath,
            provenance: Provenance,
        ) {
            let entry = shikumi_state::Binding {
                derivation: drv.path().clone(),
                output: output.clone(),
                origin: shikumi_state::Origin::of_output(provenance),
            };
            self.database
                .write(move |write| write.record_actions(&[entry]))
                .unwrap();
        }

        fn reproducibility(
            &self,
            drv: &shikumi_derivation::StoreDerivation,
        ) -> Option<Reproducibility> {
            let drv = drv.path().clone();
            self.database
                .read(move |read| read.reproducibility([&drv]))
                .unwrap()
                .into_values()
                .next()
        }
    }

    // a push of a unit resting on a derivation whose two builds gave different bytes, beside one
    // that doesn't, uploads the other and leaves the first out, naming the derivation and why,
    // and succeeds. a marked unit costs a shared cache only what rests on it.
    #[test]
    fn a_push_leaves_out_only_what_rests_on_a_derivation_that_rebuilt_differently() {
        let world = World::new();
        let clock = world.derivation("clock", &[]);
        let first = world.built(&clock, "clock-first", Provenance::Built);
        let second = world.output("clock-second", b"another run".to_vec(), Provenance::Built);
        world.action(&clock, &second, Provenance::Built);
        let reader = world.derivation("reader", &[&first]);
        let read = world.built(&reader, "reader-out", Provenance::Built);
        let library = world.derivation("library", &[]);
        let lib = world.built(&library, "library-out", Provenance::Built);
        let pushed = world.push(Audience::Private, &[&read, &lib]).unwrap();
        assert_eq!(
            pushed.skipped,
            vec![Skipped {
                path: read.clone(),
                derivation: clock.path().clone(),
                why: Unshared::Irreproducible(Evidence::Rebuilt),
            }]
        );
        assert_eq!(
            world.listed(),
            BTreeSet::from([lib.hash_part().to_owned()]),
            "the push didn't upload exactly the unit that rests on nothing marked"
        );
    }

    // the push builds each derivation it rests on twice, once. one whose second build differs is
    // marked and what rests on it is left out. a push after builds nothing again and still leaves
    // it out.
    #[test]
    fn the_check_marks_a_derivation_that_builds_differently_once_and_for_good() {
        let world = World::new();
        let clock = world.derivation("clock", &[]);
        let first = world.built(&clock, "clock-out", Provenance::Built);
        world.store.rebuilds_differently(clock.path());
        let reader = world.derivation("reader", &[&first]);
        let read = world.built(&reader, "reader-out", Provenance::Built);
        let skipped = vec![Skipped {
            path: read.clone(),
            derivation: clock.path().clone(),
            why: Unshared::Irreproducible(Evidence::Checked),
        }];
        let pushed = world.push(Audience::Private, &[&read]).unwrap();
        assert_eq!((pushed.skipped, pushed.uploaded), (skipped.clone(), 0));
        assert_eq!(
            world.reproducibility(&reader),
            Some(Reproducibility::Reproducible)
        );
        let builds = world.store.calls(shikumi_transport::Operation::Build);
        let again = world.push(Audience::Private, &[&read]).unwrap();
        assert_eq!(again.skipped, skipped);
        assert_eq!(
            world.store.calls(shikumi_transport::Operation::Build),
            builds,
            "a derivation already checked was built again"
        );
    }

    // a refusal names every asserted output under what was pushed, those the push itself never
    // reached included, each after what it was built from, since a confirmation rests on its inputs
    // being confirmed. once they're built, taken in that order, the same push goes through.
    #[test]
    fn a_refusal_says_what_to_confirm_and_in_what_order() {
        let world = World::new();
        let bottom = world.derivation("bottom", &[]);
        let bottom_out = world.built(&bottom, "bottom-out", Provenance::Asserted);
        // a node, which nothing records, between the two.
        let node = world.path("node", &[&bottom_out], None, None);
        let middle = world.derivation("middle", &[&node]);
        let middle_out = world.built(&middle, "middle-out", Provenance::Asserted);
        let top = world.derivation("top", &[&middle_out]);
        let top_out = world.built(&top, "top-out", Provenance::Asserted);
        let Err(refused) = world.push(Audience::Private, &[&top_out]) else {
            panic!("an asserted output was pushed");
        };
        let said = refused.to_string();
        let PushError::Refused { confirm, .. } = refused else {
            panic!("the push failed another way: {said}");
        };
        assert_eq!(confirm, [bottom_out, middle_out, top_out.clone()]);
        assert!(
            said.ends_with(&format!(
                "push again:\n  '{}'\n  '{}'\n  '{}'",
                confirm[0].base_name(),
                confirm[1].base_name(),
                confirm[2].base_name()
            )),
            "{said}"
        );
        for path in &confirm {
            world.record(path, Provenance::Built, Redistribution::Allowed);
        }
        assert_eq!(
            world.push(Audience::Private, &[&top_out]).unwrap().skipped,
            []
        );
    }

    // a push whose derivations all build the same bytes twice uploads, and the next push of it
    // builds nothing.
    #[test]
    fn a_reproducible_push_goes_through_and_is_checked_once() {
        let world = World::new();
        let library = world.derivation("library", &[]);
        let built = world.built(&library, "library-out", Provenance::Built);
        let pushed = world.push(Audience::Private, &[&built]).unwrap();
        assert_eq!(pushed.uploaded, 1);
        assert_eq!(
            world.reproducibility(&library),
            Some(Reproducibility::Reproducible)
        );
        let builds = world.store.calls(shikumi_transport::Operation::Build);
        world.push(Audience::Private, &[&built]).unwrap();
        assert_eq!(
            world.store.calls(shikumi_transport::Operation::Build),
            builds
        );
    }

    // a seeded unit's asserted output, which a confirmation found other bytes than its cold build
    // gives, and that cold build's output after it, mark nothing. a seeded run differs by design.
    // the cold build's output is pushed.
    #[test]
    fn a_seeded_unit_confirmed_with_other_bytes_is_not_marked() {
        let world = World::new();
        let unit = world.derivation("unit", &[]);
        let seeded = world.output("unit-seeded", b"seeded".to_vec(), Provenance::Asserted);
        world.action(&unit, &seeded, Provenance::Asserted);
        let cold = world.built(&unit, "unit-cold", Provenance::Built);
        world.push(Audience::Private, &[&cold]).unwrap();
        assert_eq!(
            world.reproducibility(&unit),
            Some(Reproducibility::Reproducible)
        );
    }

    fn refusals(result: Result<Pushed, PushError>) -> Vec<Refusal> {
        match result {
            Err(PushError::Refused { refusals, .. }) => refusals,
            other => panic!("the push should have been refused, and it gave {other:?}"),
        }
    }

    #[test]
    fn an_asserted_output_is_refused_and_nothing_reaches_the_cache() {
        let world = World::new();
        let asserted = world.path("asserted", &[], None, Some(Provenance::Asserted));
        let refused = refusals(world.push(Audience::Private, &[&asserted]));
        assert_eq!(
            refused,
            vec![Refusal::Asserted {
                path: asserted.clone(),
                root: asserted
            }]
        );
        assert!(world.listed().is_empty(), "an asserted output was uploaded");
    }

    #[test]
    fn a_built_output_goes_through_with_its_closure() {
        let world = World::new();
        let toolchain = world.path("toolchain", &[], None, None);
        let built = world.path("built", &[&toolchain], None, Some(Provenance::Built));
        let pushed = world.push(Audience::Public, &[&built]).unwrap();
        assert_eq!((pushed.closure, pushed.uploaded), (2, 2));
        assert_eq!(
            world.listed(),
            [&built, &toolchain]
                .iter()
                .map(|p| p.hash_part().to_owned())
                .collect()
        );
        let nar = std::fs::read(
            world
                .cache
                .root()
                .join("nar")
                .join(format!("{}.nar", built.hash_part())),
        )
        .unwrap();
        assert_eq!(
            nar,
            NarNode::regular(false, b"built".to_vec())
                .to_nar()
                .unwrap()
                .bytes
        );

        // a second push finds both listed and sends nothing.
        let again = world.push(Audience::Public, &[&built]).unwrap();
        assert_eq!((again.uploaded, again.bytes), (0, 0));
    }

    // the check builds each derivation again, and the daemon builds from what the store has. an
    // input it has lost goes back first from Shikumi's cache, with its row, and one nothing has is
    // named.
    #[test]
    fn a_push_gives_back_an_input_its_check_builds_from() {
        let world = World::new();
        let input = world.path("fetched", &[], None, None);
        let drv = world.derivation("built", &[&input]);
        let output = world.built(&drv, "built", Provenance::Built);
        world.store.remove(&input);
        let lost = world.push(Audience::Private, &[&output]).unwrap_err();
        assert!(matches!(&lost, PushError::Gone(paths) if *paths == [input.clone()]));
        let copy = world._directory.path().join("copy");
        std::fs::write(&copy, "fetched").unwrap();
        let row = shikumi_cache::testing::record_at(&world.database, &copy, &input);
        assert_eq!(row.path, input);
        world.push(Audience::Private, &[&output]).unwrap();
        assert!(world.store.holds(&input));
        let recorded = world.database.read(shikumi_cache::store_paths).unwrap();
        assert!(recorded.contains(&input));
    }

    // an asserted output re-addressed into a content-addressed input, through re-addressing
    // itself, so a built output referring to that input is refused for it.
    #[test]
    fn a_closure_holding_a_readdressed_asserted_output_is_refused() {
        let world = World::new();
        // an input-addressed output, so its content-addressed path is another path.
        let asserted = StorePath::from_base_name("0mdqa9w1p6cmli6976v4wi0sw9r4p5pr-unit").unwrap();
        world.store.insert(
            asserted.clone(),
            BTreeSet::new(),
            NarNode::regular(false, b"unit".to_vec())
                .to_nar()
                .unwrap()
                .bytes,
        );
        world.record(&asserted, Provenance::Asserted, Redistribution::Allowed);
        let readdressed = world
            .runtime
            .block_on(shikumi_outputs::readdress(
                &*world.store,
                &StoreDir::default(),
                &world.database,
                std::slice::from_ref(&asserted),
                &MemoryHold::default(),
            ))
            .unwrap()
            .remove(0)
            .address
            .path()
            .clone();
        let built = world.path("dependent", &[&readdressed], None, Some(Provenance::Built));
        let refused = refusals(world.push(Audience::Private, &[&built]));
        assert_eq!(
            refused,
            vec![Refusal::Asserted {
                path: readdressed,
                root: built
            }]
        );
        assert!(world.listed().is_empty());
    }

    // a built output whose derivation read an asserted input, recorded built against the rule,
    // is still refused. the derivation's inputs are checked as well as the runtime closure.
    #[test]
    fn a_built_output_of_a_derivation_with_an_asserted_input_is_refused() {
        let world = World::new();
        let input = world.path("asserted-input", &[], None, Some(Provenance::Asserted));
        let derivation = world.path("unit.drv", &[&input], None, None);
        let built = world.path("unit-out", &[], Some(&derivation), Some(Provenance::Built));
        let refused = refusals(world.push(Audience::Private, &[&built]));
        assert_eq!(
            refused,
            vec![Refusal::Asserted {
                path: input,
                root: built
            }]
        );
        assert!(world.listed().is_empty());
    }

    #[test]
    fn an_unrecorded_path_is_refused() {
        let world = World::new();
        let unknown = world.path("unknown", &[], None, None);
        assert_eq!(
            refusals(world.push(Audience::Private, &[&unknown])),
            vec![Refusal::Unrecorded { path: unknown }]
        );
    }

    #[test]
    fn a_marked_output_stays_out_of_a_public_cache_only() {
        let world = World::new();
        let jar = world.path("licensed.jar", &[], None, None);
        world.record(&jar, Provenance::Built, Redistribution::Forbidden);
        let built = world.path("app", &[&jar], None, Some(Provenance::Built));
        assert_eq!(
            refusals(world.push(Audience::Public, &[&built])),
            vec![Refusal::NotRedistributable {
                path: jar,
                root: built.clone()
            }]
        );
        assert!(world.listed().is_empty());
        assert_eq!(
            world.push(Audience::Private, &[&built]).unwrap().uploaded,
            2
        );
    }

    // another user's collection landing while the push works. the pushed path is unrooted, as
    // a fresh build's output is until its generation roots it, and the collection runs right
    // after the push's first validity check.
    #[test]
    fn a_collection_during_a_push_takes_nothing_it_uploads() {
        let world = World::new();
        let toolchain = world.path("toolchain", &[], None, None);
        let built = world.path("built", &[&toolchain], None, Some(Provenance::Built));
        world.store.collect_after_next_query();
        let pushed = world.push(Audience::Private, &[&built]);
        assert!(
            matches!(pushed, Ok(Pushed { uploaded: 2, .. })),
            "the push lost paths to the collection: {pushed:?}"
        );
        assert_eq!(world.listed().len(), 2);
    }
}
