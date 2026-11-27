//! the push path: the one component every upload to a shared binary cache goes through, and the
//! one that refuses what a shared cache must never hold. an asserted output is never shared
//! until a sandboxed build confirms its bytes, so a push is refused when anything it would make
//! available rests on one:
//!
//! - a path it pushes with no provenance record, which Shikumi can't vouch for;
//! - an asserted path anywhere in the runtime closure, such as a content-addressed input that
//!   re-addresses an asserted output's bytes, since re-addressing carries the record over;
//! - an asserted path among the inputs of the derivation that built a path in the closure, so a
//!   built output whose producer recorded it built from an asserted input is caught as well;
//! - for a public cache, a path marked not redistributable.
//!
//! a path in the closure without a record is one Shikumi didn't produce, such as a toolchain, and
//! passes. every refusal is reported together, and nothing is uploaded when there's one. what makes
//! an output asserted is in docs/explanation/architecture.md, under Provenance.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;

use shikumi_derivation::StorePath;
use shikumi_state::{Database, Provenance, Redistribution, StateError};
use shikumi_transport::binary_cache::{CacheEntry, FileCache};
use shikumi_transport::{PathInfo, StoreTransport, TransportError};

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
    /// `path`, reached from the pushed `root`, is asserted.
    Asserted { path: StorePath, root: StorePath },
    /// `path`, reached from the pushed `root`, may not go to a public cache.
    NotRedistributable { path: StorePath, root: StorePath },
}

#[derive(Debug)]
pub enum PushError {
    Refused(Vec<Refusal>),
    /// paths of the closure that were collected after the walk found them and before the push
    /// could hold them. nothing is uploaded.
    Gone(Vec<StorePath>),
    State(StateError),
    Transport(TransportError),
}

impl fmt::Display for PushError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusals) => {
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
                Ok(())
            }
            Self::Gone(paths) => {
                f.write_str("the store collected paths of the closure before the push could hold them, so nothing was uploaded:")?;
                for path in paths {
                    write!(f, "\n  '{}'", path.base_name())?;
                }
                Ok(())
            }
            Self::State(error) => error.fmt(f),
            Self::Transport(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PushError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Refused(_) | Self::Gone(_) => None,
            Self::State(error) => Some(error),
            Self::Transport(error) => Some(error),
        }
    }
}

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

/// what a push did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pushed {
    /// paths in the closure of what was pushed.
    pub closure: usize,
    /// paths the cache didn't list, which were uploaded.
    pub uploaded: usize,
    /// NAR bytes uploaded.
    pub bytes: u64,
}

/// pushes `paths` and their closure to `cache`, a local file binary cache, at most `limit` NARs at
/// once, or refuses. the walk costs one path-info query per level of the closure, plus one for the
/// derivations that built it, and one indexed lookup per path in the state database; the upload
/// sends only the paths the cache doesn't list. the closure is held from the walk's end until the
/// upload's, so a collection meanwhile can't take a NAR the push is about to read, and one that took
/// a path before the hold fails the push before anything is uploaded.
pub async fn push<T: StoreTransport>(
    store: &T,
    database: &Database,
    cache: &FileCache,
    audience: Audience,
    paths: &[StorePath],
    limit: usize,
) -> Result<Pushed, PushError> {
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
        return Err(PushError::Refused(refusals));
    }

    let size = closure.entries.len();
    let listed = cache.listed(walked).await?;
    let entries: Vec<CacheEntry> = closure
        .entries
        .into_iter()
        .filter(|(info, _)| !listed.contains(&info.path))
        .map(|(info, _)| CacheEntry {
            nar: store.read_nar(&info),
            info,
            // the daemon's path info doesn't say whether a path is content-addressed, and a
            // substituter takes an unsigned path only when it is. signing is how a cache's
            // paths become trusted, and that's outside the push path.
            content_address: None,
        })
        .collect();
    let uploaded = entries.len();
    let bytes = cache.put(entries, limit).await?;
    Ok(Pushed {
        closure: size,
        uploaded,
        bytes,
    })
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
        store: MemoryStore,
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
            Self {
                database: Database::open(&directory.path().join("state.sqlite")).unwrap(),
                _directory: directory,
                store: MemoryStore::default(),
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
                &self.store,
                &self.database,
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

    fn refusals(result: Result<Pushed, PushError>) -> Vec<Refusal> {
        match result {
            Err(PushError::Refused(refusals)) => refusals,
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
                &world.store,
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
    // is still refused: the derivation's inputs are checked as well as the runtime closure.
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
