//! roots: what keeps live outputs through the daemon's garbage collection. a manifest is a
//! content-addressed store path whose references are the live outputs, and one indirect root on
//! it keeps all of them, since the collector keeps a rooted path's whole closure. removing the
//! link releases them to the next collection.
//!
//! a large set is a tree of manifests, each naming at most [`FANOUT`] paths, split by the
//! characters of the paths' hash parts. a path's place in the tree depends only on its own hash,
//! so a build that changes a few live outputs changes the few manifests on their way to the top
//! and finds the rest already valid. what an add sends and the daemon stores is the changed
//! manifests. learning which ones changed still renders and hashes every manifest once, which is
//! linear in the set: a manifest's address is its content's hash. only the addresses are kept
//! while the tree is built, and a manifest's bytes are rendered again, identically, only when
//! the daemon lacks it. the hashing and rendering run on the data-parallel pool, a leaf manifest per
//! task.
//!
//! [`Generations`] keeps a bounded number of manifests in one directory, such as a worktree's
//! `.shikumi/roots/`, numbered in the order they were written, each named by a plain link. the
//! directory registers one root, `root`, on a manifest naming the kept generations' tops. the
//! collector walks each root's closure on its own, without the paths other roots already
//! reached (`markAlive` in CppNix 2.35.3 and Lix 2.96.0 `src/libstore/gc.cc`), so a root per
//! generation would have it walk every output the generations share once per generation. one
//! root walks their union once.
//!
//! a lock file in the directory serializes writers, every link appears by a rename, and the new
//! `root` replaces the old one in a rename before an older generation's link goes, so the
//! directory always roots a whole set of generations. a deleted worktree takes its links with it,
//! and the daemon drops the dangling root and collects what only it held at its next collection.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Cursor};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};

use shikumi_derivation::{NarNode, References, SourceAddress, StoreDir, StoreName, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_transport::{
    GcRoot, Hold, SourceNar, StoreTransport, TransportError, is_temporary, make_links,
};

/// the most paths one manifest names. a manifest's references are a row each in the daemon's
/// database and a line each in its NAR, so this bounds what one changed output costs to re-add.
pub const FANOUT: usize = 4096;

/// adds a manifest tree naming `live`, which must all be valid, and roots its top at `link`.
pub async fn root_manifest<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    live: BTreeSet<StorePath>,
    link: &Path,
) -> Result<SourceAddress, TransportError> {
    let (address, hold) = add_manifest(store, dir, live).await?;
    store
        .add_roots(&[GcRoot {
            link: link.to_owned(),
            path: address.path().clone(),
        }])
        .await?;
    drop(hold);
    Ok(address)
}

/// adds a manifest tree naming `live` without rooting it, and returns its top with a hold on the
/// whole tree, which the caller keeps until it has rooted the top. each manifest lists the paths
/// it names one per line, so the same set gives the same tree wherever it's made. only the
/// manifests that aren't valid yet are sent, after one hold that checks the tree's validity, so a
/// manifest found valid and skipped is still there when its parent names it, whoever collects.
///
/// hashing the tree and rendering what's missing run on the data-parallel pool, a leaf manifest
/// per task, and the tree comes out in the same order whichever leaf finishes first. the set is
/// taken by value since that work outlives the call's borrows.
///
/// `live` must be valid, and held by the caller, as a build's outputs are by whatever rooted or
/// held them.
pub async fn add_manifest<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    live: BTreeSet<StorePath>,
) -> Result<(SourceAddress, Hold), TransportError> {
    let tree = {
        let dir = dir.clone();
        shikumi_parallel::run(move || Tree::address(&dir, live)).await
    };
    let paths: Vec<StorePath> = tree.nodes.iter().map(|node| node.path.clone()).collect();
    let (hold, valid) = store.hold(&paths).await?;
    let missing: Vec<usize> = (0..tree.nodes.len())
        .filter(|&i| !valid.contains(&tree.nodes[i].path))
        .collect();
    let (rendered, top) = {
        let dir = dir.clone();
        shikumi_parallel::run(move || {
            let rendered: Vec<(SourceAddress, Vec<u8>)> = missing
                .par_iter()
                .map(|&i| render(&dir, tree.named(i)))
                .collect();
            (rendered, render(&dir, tree.named(tree.top)).0)
        })
        .await
    };
    let sources = rendered
        .into_iter()
        .map(|(address, nar)| SourceNar {
            address,
            nar_size: nar.len() as u64,
            nar: Box::new(Cursor::new(nar)),
        })
        .collect();
    store.add_sources(sources).await?;
    Ok((top, hold))
}

/// a manifest tree by the paths its manifests' contents give and what each names, without the
/// contents: those are rendered again, identically, for the manifests the daemon lacks.
struct Tree {
    /// the live set in path order.
    live: Vec<StorePath>,
    /// every manifest, each after the ones under it.
    nodes: Vec<Node>,
    top: usize,
}

struct Node {
    path: StorePath,
    named: Named,
}

enum Named {
    /// a run of the live set.
    Live(Range<usize>),
    /// the manifests under it, by their index in the tree.
    Nodes(Vec<usize>),
}

impl Tree {
    /// lays the tree out, then hashes its leaves in parallel and the few manifests above them in
    /// order, since each of those needs its children's paths.
    fn address(dir: &StoreDir, live: BTreeSet<StorePath>) -> Self {
        let live: Vec<StorePath> = live.into_iter().collect();
        let mut named = Vec::new();
        let top = plan(&live, 0..live.len(), 0, &mut named);
        let mut paths: Vec<Option<StorePath>> = named
            .par_iter()
            .map(|named| match named {
                Named::Live(range) => Some(path_of(dir, live[range.clone()].iter().collect())),
                Named::Nodes(_) => None,
            })
            .collect();
        for (i, named) in named.iter().enumerate() {
            if let Named::Nodes(children) = named {
                let path = path_of(
                    dir,
                    children
                        .iter()
                        .map(|&child| paths[child].as_ref().expect("a child comes first"))
                        .collect(),
                );
                paths[i] = Some(path);
            }
        }
        let nodes = paths
            .into_iter()
            .zip(named)
            .map(|(path, named)| Node {
                path: path.expect("every manifest is hashed"),
                named,
            })
            .collect();
        Self { live, nodes, top }
    }

    /// what the manifest at `i` names, in the order its content lists them.
    fn named(&self, i: usize) -> Vec<&StorePath> {
        match &self.nodes[i].named {
            Named::Live(range) => self.live[range.clone()].iter().collect(),
            Named::Nodes(children) => children.iter().map(|&j| &self.nodes[j].path).collect(),
        }
    }
}

/// lays out the manifest naming `live[range]`, pushed onto `named` after every manifest under it,
/// and returns its index there. a set too large for one is split into up to 32 by the hash
/// character at `depth`.
fn plan(live: &[StorePath], range: Range<usize>, depth: usize, named: &mut Vec<Named>) -> usize {
    let this = if range.len() <= FANOUT || depth >= shikumi_derivation::HASH_PART_LEN {
        Named::Live(range)
    } else {
        let mut children = Vec::new();
        let mut start = range.start;
        for bucket in live[range]
            .chunk_by(|a, b| a.hash_part().as_bytes()[depth] == b.hash_part().as_bytes()[depth])
        {
            let end = start + bucket.len();
            children.push(plan(live, start..end, depth + 1, named));
            start = end;
        }
        Named::Nodes(children)
    };
    named.push(this);
    named.len() - 1
}

fn path_of(dir: &StoreDir, named: Vec<&StorePath>) -> StorePath {
    render(dir, named).0.path().clone()
}

/// a manifest's address and NAR: the paths it names, one per line in the order given, as a
/// regular file whose references are those paths.
fn render(dir: &StoreDir, named: Vec<&StorePath>) -> (SourceAddress, Vec<u8>) {
    let mut contents = String::with_capacity(named.len() * 64);
    for path in &named {
        contents.push_str(&dir.display(path));
        contents.push('\n');
    }
    let nar = NarNode::regular(false, contents.into_bytes())
        .to_nar()
        .expect("a regular file always serializes");
    let address = dir
        .source_address(
            &StoreName::new("shikumi-roots").expect("a valid store name"),
            nar.hash,
            References::new(named.into_iter().cloned().collect()),
        )
        .expect("a manifest's path depends on its references, so it can't be one of them");
    (address, nar.bytes)
}

/// one generation in a [`Generations`] directory: its number, and the link naming its manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub number: u64,
    pub link: PathBuf,
}

/// a directory of numbered root generations, of which the newest `keep` stay.
#[derive(Debug, Clone)]
pub struct Generations {
    dir: PathBuf,
    keep: NonZeroUsize,
}

/// the directory's lock, and the generations it held when it was taken, oldest first.
struct Held {
    lock: File,
    generations: Vec<Linked>,
}

/// a generation with the top manifest its link names, if it names a path in the store directory.
struct Linked {
    generation: Generation,
    top: Option<StorePath>,
}

/// a generations directory as read: its numbered links, oldest first, and the temporaries a
/// writer that died left beside them or beside the root.
#[derive(Debug, Default)]
struct Scan {
    generations: Vec<Generation>,
    stale: Vec<PathBuf>,
}

const PREFIX: &str = "generation-";
const LOCK: &str = "lock";
const ROOT: &str = "root";

impl Generations {
    pub fn new(dir: impl Into<PathBuf>, keep: NonZeroUsize) -> Self {
        Self {
            dir: dir.into(),
            keep,
        }
    }

    /// a worktree's generations, under its `.shikumi/roots/`.
    pub fn for_worktree(worktree: &Path, keep: NonZeroUsize) -> Self {
        Self::new(worktree.join(".shikumi").join("roots"), keep)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// the generations in the directory, oldest first.
    pub fn list(&self) -> Result<Vec<Generation>, TransportError> {
        Ok(self.scan()?.generations)
    }

    /// adds a manifest tree naming `live` as the next generation, roots it with the newest
    /// `keep - 1` before it, and drops the older ones.
    pub async fn write<T: StoreTransport>(
        &self,
        store: &T,
        dir: &StoreDir,
        live: BTreeSet<StorePath>,
    ) -> Result<Generation, TransportError> {
        self.write_observed(store, dir, live, || {}).await
    }

    /// [`Generations::write`], calling `on_wait` if another writer holds the directory's lock
    /// when this one asks for it.
    pub(crate) async fn write_observed<T: StoreTransport>(
        &self,
        store: &T,
        dir: &StoreDir,
        live: BTreeSet<StorePath>,
        on_wait: impl FnOnce() + Send + 'static,
    ) -> Result<Generation, TransportError> {
        // the manifest is added before the lock is taken, since nothing about it depends on the
        // directory. its hold keeps it until it's rooted here.
        let (top, _top_hold) = add_manifest(store, dir, live).await?;
        let held = self.lock(dir, on_wait).await?;
        let number = held
            .generations
            .last()
            .map_or(1, |linked| linked.generation.number + 1);
        let link = self.dir.join(format!("{PREFIX}{number}"));
        let older = held.generations.len().min(self.keep.get() - 1);
        let (dropped, kept) = held.generations.split_at(held.generations.len() - older);
        // a kept generation's manifest is held by the root being replaced, unless it's from a
        // writer that died before rooting it. the hold covers that one: if it's valid it stays so
        // until the new root names it, and if it isn't it roots nothing and goes with the next
        // older ones.
        let kept_tops: Vec<StorePath> = kept
            .iter()
            .filter_map(|linked| linked.top.clone())
            .collect();
        let (_kept_hold, valid) = store.hold(&kept_tops).await?;
        let mut tops: BTreeSet<StorePath> = kept_tops
            .into_iter()
            .filter(|top| valid.contains(top))
            .collect();
        tops.insert(top.path().clone());
        let (root, _root_hold) = add_manifest(store, dir, tops).await?;
        make_links(vec![(link.clone(), dir.display(top.path()))]).await?;
        store
            .add_roots(&[GcRoot {
                link: self.dir.join(ROOT),
                path: root.path().clone(),
            }])
            .await?;
        let dropped: Vec<PathBuf> = dropped
            .iter()
            .map(|linked| linked.generation.link.clone())
            .collect();
        let lock = held.lock;
        tokio::task::spawn_blocking(move || {
            dropped.iter().try_for_each(|link| remove(link))?;
            // released only once the older links are gone, so the next writer counts from here.
            drop(lock);
            Ok::<_, TransportError>(())
        })
        .await
        .expect("removing links doesn't panic")?;
        Ok(Generation { number, link })
    }

    /// takes the directory's lock on the blocking pool, waiting for a writer that holds it, and
    /// reads the generations under it. the lock is the file's, so it's released when that file
    /// closes, a writer that dies included.
    async fn lock(
        &self,
        dir: &StoreDir,
        on_wait: impl FnOnce() + Send + 'static,
    ) -> Result<Held, TransportError> {
        let generations = self.clone();
        let dir = dir.clone();
        tokio::task::spawn_blocking(move || {
            let root = &generations.dir;
            std::fs::create_dir_all(root).map_err(TransportError::io(root))?;
            let path = root.join(LOCK);
            let lock = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(TransportError::io(&path))?;
            match lock.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => {
                    on_wait();
                    lock.lock().map_err(TransportError::io(&path))?;
                }
                Err(std::fs::TryLockError::Error(source)) => {
                    return Err(TransportError::io(&path)(source));
                }
            }
            let Scan {
                generations: found,
                stale,
            } = generations.scan()?;
            // a temporary beside a link can only be from a writer that died holding the lock,
            // since links are made only under it.
            for path in stale {
                remove(&path)?;
            }
            let generations = found
                .into_iter()
                .map(|generation| {
                    let top = target(&dir, &generation.link)?;
                    Ok(Linked { generation, top })
                })
                .collect::<Result<_, TransportError>>()?;
            Ok(Held { lock, generations })
        })
        .await
        .expect("taking a lock doesn't panic")
    }

    /// what the directory holds.
    fn scan(&self) -> Result<Scan, TransportError> {
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Scan::default());
            }
            Err(error) => return Err(TransportError::io(&self.dir)(error)),
        };
        let mut generations = Vec::new();
        let mut stale = Vec::new();
        for entry in entries {
            let entry = entry.map_err(TransportError::io(&self.dir))?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(number) = name
                .strip_prefix(PREFIX)
                .and_then(|rest| rest.parse::<u64>().ok())
            {
                generations.push(Generation {
                    number,
                    link: entry.path(),
                });
            } else if (name.starts_with(PREFIX) || name.starts_with(ROOT)) && is_temporary(name) {
                stale.push(entry.path());
            }
        }
        generations.sort_unstable_by_key(|generation| generation.number);
        Ok(Scan { generations, stale })
    }
}

/// the store path a generation's link names, if it names one in `dir`.
fn target(dir: &StoreDir, link: &Path) -> Result<Option<StorePath>, TransportError> {
    let target = std::fs::read_link(link).map_err(TransportError::io(link))?;
    Ok(target.to_str().and_then(|text| dir.parse(text).ok()))
}

fn remove(path: &Path) -> Result<(), TransportError> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(TransportError::io(path)(error))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use shikumi_derivation::{OutputName, StoreDerivation};
    use shikumi_transport::{BuildTarget, MemoryStore, NarReader, PathInfo, Trust};
    use tokio::sync::Notify;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// a valid path with no references, named `name`, whose hash part comes from `seed`.
    fn output(store: &MemoryStore, name: &str, seed: u64) -> StorePath {
        let nar = NarNode::regular(false, format!("{name} {seed}\n").into_bytes())
            .to_nar()
            .unwrap();
        let path = StoreDir::default()
            .source_address(
                &StoreName::new(name).unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap()
            .path()
            .clone();
        store.insert(path.clone(), BTreeSet::new(), nar.bytes);
        path
    }

    fn outputs(store: &MemoryStore, name: &str, count: u64) -> BTreeSet<StorePath> {
        (0..count).map(|seed| output(store, name, seed)).collect()
    }

    fn keep(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    // what the conformance checks and the earlier one-manifest root rely on: a set that fits in
    // one manifest is one path whose references are exactly the set.
    #[test]
    fn a_small_set_is_one_manifest_naming_it() {
        let store = MemoryStore::default();
        let live = outputs(&store, "unit", 3);
        let top = runtime()
            .block_on(add_manifest(&store, &StoreDir::default(), live.clone()))
            .unwrap()
            .0;
        assert_eq!(top.references(), &live);
        assert_eq!(store.len(), 4);
    }

    // a change to one output of a large set re-adds the manifests on its way to the top, not
    // the whole tree.
    #[test]
    fn a_large_set_is_a_tree_and_one_change_re_adds_little() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let mut live = outputs(&store, "unit", (FANOUT * 3) as u64);
        let runtime = runtime();
        let first = runtime
            .block_on(add_manifest(&store, &dir, live.clone()))
            .unwrap()
            .0;
        let tree_bytes = store.received();
        assert!(first.references().len() <= FANOUT);
        assert!(first.references().len() > 1, "a set over FANOUT is split");

        let changed = live.pop_first().unwrap();
        live.insert(output(&store, "changed", 0));
        let before = store.received();
        let second = runtime
            .block_on(add_manifest(&store, &dir, live.clone()))
            .unwrap()
            .0;
        assert_ne!(first, second);
        let sent = store.received() - before;
        assert!(
            sent * 8 < tree_bytes,
            "one changed output re-sent {sent} of the tree's {tree_bytes} bytes"
        );

        // the tree still roots exactly the set: everything else is collected.
        let roots = tempfile::tempdir().unwrap();
        runtime
            .block_on(root_manifest(
                &store,
                &dir,
                live.clone(),
                &roots.path().join("root"),
            ))
            .unwrap();
        store.collect_garbage();
        assert!(!store.holds(&changed));
        assert!(live.iter().all(|path| store.holds(path)));
    }

    // the tree is a contract: the same set gives the same manifests anywhere. the leaves are
    // hashed in parallel, so this checks the result against the tree made one manifest at a
    // time, depth first, as its definition reads.
    #[test]
    fn the_parallel_tree_is_the_tree_its_definition_gives() {
        fn serial(dir: &StoreDir, live: &[&StorePath], depth: usize) -> StorePath {
            let named: Vec<StorePath> = if live.len() <= FANOUT {
                live.iter().map(|path| (*path).clone()).collect()
            } else {
                live.chunk_by(|a, b| {
                    a.hash_part().as_bytes()[depth] == b.hash_part().as_bytes()[depth]
                })
                .map(|bucket| serial(dir, bucket, depth + 1))
                .collect()
            };
            render(dir, named.iter().collect()).0.path().clone()
        }
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let live = outputs(&store, "unit", (FANOUT * 5) as u64);
        let expected = serial(&dir, &live.iter().collect::<Vec<_>>(), 0);
        let top = runtime()
            .block_on(add_manifest(&store, &dir, live))
            .unwrap()
            .0;
        assert_eq!(top.path(), &expected);
    }

    #[test]
    fn generations_are_bounded_and_the_dropped_ones_are_collectable() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let worktree = tempfile::tempdir().unwrap();
        let generations = Generations::for_worktree(worktree.path(), keep(2));
        let runtime = runtime();
        let sets: Vec<BTreeSet<StorePath>> = (0..4)
            .map(|build| outputs(&store, &format!("build{build}"), 2))
            .collect();
        for (build, live) in sets.iter().enumerate() {
            let generation = runtime
                .block_on(generations.write(&store, &dir, live.clone()))
                .unwrap();
            assert_eq!(generation.number, build as u64 + 1);
        }
        let numbers: Vec<u64> = generations
            .list()
            .unwrap()
            .iter()
            .map(|g| g.number)
            .collect();
        assert_eq!(numbers, vec![3, 4]);
        store.collect_garbage();
        for (build, live) in sets.iter().enumerate() {
            let kept = build >= 2;
            assert!(
                live.iter().all(|path| store.holds(path) == kept),
                "build {build}'s outputs should be {}",
                if kept { "kept" } else { "collected" }
            );
        }
    }

    #[test]
    fn a_deleted_worktree_leaves_a_root_the_next_collection_drops() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let (kept_tree, removed_tree) =
            (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let shared = output(&store, "shared", 0);
        let mut kept = outputs(&store, "kept", 2);
        let mut removed = outputs(&store, "removed", 2);
        kept.insert(shared.clone());
        removed.insert(shared.clone());
        let runtime = runtime();
        for (tree, live) in [(&kept_tree, &kept), (&removed_tree, &removed)] {
            runtime
                .block_on(Generations::for_worktree(tree.path(), keep(1)).write(
                    &store,
                    &dir,
                    live.clone(),
                ))
                .unwrap();
        }
        let gone = removed_tree.path().to_owned();
        removed_tree.close().unwrap();
        assert!(!gone.exists());
        store.collect_garbage();
        assert!(kept.iter().all(|path| store.holds(path)));
        assert!(
            removed
                .iter()
                .filter(|path| **path != shared)
                .all(|path| !store.holds(path))
        );
        assert_eq!(
            store.roots().len(),
            1,
            "the kept worktree has one root, and the deleted one's is dropped"
        );
    }

    /// a store that stops in `add_roots` until it's released, which is inside the generations'
    /// lock, after the generation's number is chosen.
    struct Paused<'a> {
        store: &'a MemoryStore,
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl StoreTransport for Paused<'_> {
        async fn trust(&self) -> Result<Trust, TransportError> {
            self.store.trust().await
        }

        async fn add_derivations(
            &self,
            derivations: &[&StoreDerivation],
        ) -> Result<Vec<StorePath>, TransportError> {
            self.store.add_derivations(derivations).await
        }

        async fn add_sources(&self, sources: Vec<SourceNar>) -> Result<(), TransportError> {
            self.store.add_sources(sources).await
        }

        async fn build(
            &self,
            targets: &[BuildTarget],
        ) -> Result<Vec<BTreeMap<OutputName, StorePath>>, TransportError> {
            self.store.build(targets).await
        }

        async fn hold(
            &self,
            paths: &[StorePath],
        ) -> Result<(Hold, BTreeSet<StorePath>), TransportError> {
            self.store.hold(paths).await
        }

        async fn query_valid(
            &self,
            paths: &[StorePath],
        ) -> Result<BTreeSet<StorePath>, TransportError> {
            self.store.query_valid(paths).await
        }

        async fn query_path_info(
            &self,
            paths: &[StorePath],
        ) -> Result<Vec<PathInfo>, TransportError> {
            self.store.query_path_info(paths).await
        }

        fn read_nar(&self, info: &PathInfo) -> NarReader {
            self.store.read_nar(info)
        }

        async fn add_roots(&self, roots: &[GcRoot]) -> Result<(), TransportError> {
            self.entered.notify_one();
            self.release.notified().await;
            self.store.add_roots(roots).await
        }
    }

    // the interleaving that loses a generation without the lock: the first writer has chosen
    // its number and not yet made its link when the second looks. with the lock, the second
    // waits, says so, and takes the next number; without it, both would take 1 and one link
    // would replace the other. every link left must name a whole, rooted manifest.
    #[test]
    fn a_concurrent_writer_waits_and_neither_generation_is_lost_or_torn() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let worktree = tempfile::tempdir().unwrap();
        let generations = Generations::for_worktree(worktree.path(), keep(2));
        let first_set = outputs(&store, "first", 2);
        let second_set = outputs(&store, "second", 2);
        let paused = Paused {
            store: &store,
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        };
        let waited = Arc::new(Notify::new());
        let runtime = runtime();
        let (first, (waited_on_lock, second)) = runtime.block_on(async {
            let first = generations.write(&paused, &dir, first_set.clone());
            let second = async {
                paused.entered.notified().await;
                let signal = waited.clone();
                let writing =
                    generations.write_observed(&store, &dir, second_set.clone(), move || {
                        signal.notify_one()
                    });
                tokio::pin!(writing);
                // the second writer either waits on the lock, or, without one, finishes while
                // the first is still paused. the first is let go either way, so this fails
                // rather than hangs.
                let waited_on_lock = tokio::select! {
                    () = waited.notified() => true,
                    written = &mut writing => {
                        paused.release.notify_one();
                        return (false, written);
                    }
                };
                paused.release.notify_one();
                (waited_on_lock, writing.await)
            };
            tokio::join!(first, second)
        });
        assert!(
            waited_on_lock,
            "the second writer didn't wait for the first's lock"
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!((first.number, second.number), (1, 2));

        let list = generations.list().unwrap();
        assert_eq!(list.len(), 2, "a generation was lost: {list:?}");
        for (generation, live) in list.iter().zip([&first_set, &second_set]) {
            // the memory store checks every NAR against its address as it's added, so a valid
            // manifest is a whole one.
            let manifest = target(&dir, &generation.link).unwrap().unwrap();
            let info = &runtime
                .block_on(store.query_path_info(std::slice::from_ref(&manifest)))
                .unwrap()[0];
            assert_eq!(&info.references, live, "{generation:?} names another set");
        }
        // one root names both generations' manifests, so the collector walks them once.
        assert_eq!(store.roots().len(), 1);
        let root = target(&dir, &generations.dir().join(ROOT))
            .unwrap()
            .unwrap();
        let root_info = &runtime
            .block_on(store.query_path_info(std::slice::from_ref(&root)))
            .unwrap()[0];
        let tops: BTreeSet<StorePath> = list
            .iter()
            .map(|generation| target(&dir, &generation.link).unwrap().unwrap())
            .collect();
        assert_eq!(root_info.references, tops);
    }

    /// roots each path on its own, as a caller that holds its outputs some other way does.
    fn root_each(store: &MemoryStore, paths: &BTreeSet<StorePath>, links: &Path) {
        let roots: Vec<GcRoot> = paths
            .iter()
            .map(|path| GcRoot {
                link: links.join(path.base_name()),
                path: path.clone(),
            })
            .collect();
        runtime().block_on(store.add_roots(&roots)).unwrap();
    }

    // an unchanged manifest found valid is skipped, and another user's collection takes it before
    // its parent is added: it was unrooted, such as a dropped generation's. the add has to keep
    // what it found, not fail on it.
    #[test]
    fn a_collection_between_the_validity_check_and_the_parent_s_add_takes_nothing_it_found() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let links = tempfile::tempdir().unwrap();
        let mut live = outputs(&store, "unit", (FANOUT * 3) as u64);
        let changed = output(&store, "changed", 0);
        root_each(&store, &live, links.path());
        root_each(&store, &BTreeSet::from([changed.clone()]), links.path());
        let runtime = runtime();
        runtime
            .block_on(add_manifest(&store, &dir, live.clone()))
            .unwrap();

        live.pop_first();
        live.insert(changed);
        store.collect_after_next_query();
        let top = runtime.block_on(add_manifest(&store, &dir, live.clone()));
        let (top, _hold) = top.expect("the add failed on a manifest it had found valid");
        let info = &runtime
            .block_on(store.query_path_info(std::slice::from_ref(top.path())))
            .unwrap()[0];
        let missing: Vec<&StorePath> = info
            .references
            .iter()
            .filter(|path| !store.holds(path))
            .collect();
        assert!(
            missing.is_empty(),
            "the top names collected manifests: {missing:?}"
        );
    }
}
