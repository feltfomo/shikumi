//! roots: what keeps live outputs through the daemon's garbage collection. this owns manifests,
//! the trees a large set splits into, and [`Generations`], a directory's bounded set of rooted
//! manifests. a manifest is a content-addressed store path whose references are the live outputs,
//! so one indirect root on it keeps their whole closure, and removing the link releases them to the
//! next collection. how the tree is split, why a directory registers one root, how writers keep it
//! whole and what a deleted worktree leaves behind are in docs/explanation/architecture.md, under
//! Caches and roots.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::io::{self, Cursor};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::{Path, PathBuf};

use shikumi_derivation::{NarNode, References, SourceAddress, StoreDir, StoreName, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_transport::{
    GcRoot, SourceNar, StoreTransport, TransportError, is_temporary, make_links,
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
    let hold = T::Hold::default();
    let address = add_manifest(store, dir, live, &hold).await?;
    store
        .add_roots(&[GcRoot {
            link: link.to_owned(),
            path: address.path().clone(),
        }])
        .await?;
    drop(hold);
    Ok(address)
}

/// adds a manifest tree naming `live` without rooting it, and returns its top. the whole tree goes
/// into `hold`, which the caller keeps until it has rooted the top. each manifest lists the paths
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
    hold: &T::Hold,
) -> Result<SourceAddress, TransportError> {
    let tree = Tree::of(dir, live).await;
    add_tree(store, dir, tree, hold, &mut Vec::new()).await
}

/// [`add_manifest`] for a tree already addressed, saying in `added` each manifest it sent.
async fn add_tree<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    tree: Tree,
    hold: &T::Hold,
    added: &mut Vec<StorePath>,
) -> Result<SourceAddress, TransportError> {
    let missing = hold_tree(store, &tree, hold).await?;
    add_missing(store, dir, tree, missing, added).await
}

/// holds every manifest of `tree` in `hold`, in one hold, and returns the ones the store lacks.
async fn hold_tree<T: StoreTransport>(
    store: &T,
    tree: &Tree,
    hold: &T::Hold,
) -> Result<Vec<usize>, TransportError> {
    let paths: Vec<StorePath> = tree.nodes.iter().map(|node| node.path.clone()).collect();
    let valid = store.hold(hold, &paths).await?;
    Ok((0..tree.nodes.len())
        .filter(|&i| !valid.contains(&tree.nodes[i].path))
        .collect())
}

/// adds the manifests of `tree` that [`hold_tree`] found `missing`, in one add, saying in `added`
/// each it sent, and returns the tree's top.
async fn add_missing<T: StoreTransport>(
    store: &T,
    dir: &StoreDir,
    tree: Tree,
    missing: Vec<usize>,
    added: &mut Vec<StorePath>,
) -> Result<SourceAddress, TransportError> {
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
    added.extend(rendered.iter().map(|(address, _)| address.path().clone()));
    let sources = rendered
        .into_iter()
        .map(|(address, nar)| SourceNar {
            address,
            nar_size: nar.len() as u64,
            nar: Box::new(Cursor::new(nar)),
        })
        .collect();
    store.add_sources(sources).await?;
    Ok(top)
}

/// a manifest tree by the paths its manifests' contents give and what each names, without the
/// contents: those are rendered again, identically, for the manifests the daemon lacks.
pub(crate) struct Tree {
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
    /// the tree naming `live`, addressed on the data-parallel pool.
    pub(crate) async fn of(dir: &StoreDir, live: BTreeSet<StorePath>) -> Self {
        let dir = dir.clone();
        shikumi_parallel::run(move || Self::address(&dir, live)).await
    }

    /// the path of the tree's top manifest, which names the whole set.
    pub(crate) fn top(&self) -> &StorePath {
        &self.nodes[self.top].path
    }

    /// the set the tree names, in path order.
    pub(crate) fn live(&self) -> &[StorePath] {
        &self.live
    }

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

/// what a build roots: its units' outputs, and the warm state's snapshots it keeps live. a
/// generation keeps which of its paths are snapshots beside its link, so the next build, a no-op
/// among them, roots the same ones without asking the store which they are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rooted {
    outputs: BTreeSet<StorePath>,
    snapshots: BTreeSet<StorePath>,
    /// those of its outputs and snapshots whose home is Shikumi's own cache: listed beside the
    /// generation, where eviction finds them and the guards stat them, and never held, added or
    /// rooted in the store. always within [`Rooted::live`], which every way of making or
    /// changing a set keeps.
    local: BTreeSet<StorePath>,
}

impl Rooted {
    /// what a build roots whose units made `outputs` and published the snapshots `published`, of
    /// units whose snapshots are named `names`, when the newest generation rooted the snapshots
    /// `had`: those, and each of `had` named for one of its units that published none. so a
    /// unit's snapshot stays rooted until the unit publishes another or leaves the plan. each
    /// path `in_cache` says is the cache's is local.
    pub fn new(
        outputs: BTreeSet<StorePath>,
        published: BTreeSet<StorePath>,
        had: &BTreeSet<StorePath>,
        names: &BTreeSet<StoreName>,
        in_cache: impl Fn(&StorePath) -> bool,
    ) -> Self {
        let names: BTreeSet<&str> = names.iter().map(StoreName::as_str).collect();
        let replaced: BTreeSet<&str> = published.iter().map(StorePath::name).collect();
        let kept: Vec<StorePath> = had
            .iter()
            .filter(|snapshot| {
                names.contains(snapshot.name()) && !replaced.contains(snapshot.name())
            })
            .cloned()
            .collect();
        let mut snapshots = published;
        snapshots.extend(kept);
        let mut rooted = Self {
            outputs,
            snapshots,
            local: BTreeSet::new(),
        };
        rooted.local = rooted.live().into_iter().filter(in_cache).collect();
        rooted
    }

    /// a set whose home is the store throughout: `outputs` alone.
    pub fn in_store(outputs: BTreeSet<StorePath>) -> Self {
        Self {
            outputs,
            ..Self::default()
        }
    }

    /// a set as its lists read back, `local` cut to the paths it roots.
    pub fn listed(
        outputs: BTreeSet<StorePath>,
        snapshots: BTreeSet<StorePath>,
        local: BTreeSet<StorePath>,
    ) -> Self {
        let local = local
            .into_iter()
            .filter(|path| outputs.contains(path) || snapshots.contains(path))
            .collect();
        Self {
            outputs,
            snapshots,
            local,
        }
    }

    pub fn outputs(&self) -> &BTreeSet<StorePath> {
        &self.outputs
    }

    pub fn snapshots(&self) -> &BTreeSet<StorePath> {
        &self.snapshots
    }

    /// the paths it keeps live whose home is the cache.
    pub fn local(&self) -> &BTreeSet<StorePath> {
        &self.local
    }

    /// adds `snapshots`, whose home is the cache.
    pub fn add_cached_snapshots(&mut self, snapshots: impl IntoIterator<Item = StorePath>) {
        for snapshot in snapshots {
            self.snapshots.insert(snapshot.clone());
            self.local.insert(snapshot);
        }
    }

    /// keeps every local path and each other one `held` says the store still has.
    pub fn retain_held(&mut self, held: impl Fn(&StorePath) -> bool) {
        let local = &self.local;
        self.outputs
            .retain(|path| local.contains(path) || held(path));
        self.snapshots
            .retain(|path| local.contains(path) || held(path));
    }

    /// every path it keeps live, wherever its home is.
    pub fn live(&self) -> BTreeSet<StorePath> {
        self.outputs.union(&self.snapshots).cloned().collect()
    }

    /// the paths whose home is the store, which its store tree names and its root keeps.
    pub fn store_part(&self) -> BTreeSet<StorePath> {
        self.live().difference(&self.local).cloned().collect()
    }
}

/// whether a generation write may ask the store, and what it asks with.
pub enum Asking<'a, T: StoreTransport> {
    /// by files alone, as a build writes its own: nothing where the store would have to be
    /// asked, which is the build's owner's to write.
    Files,
    /// through the store where it has to, for a caller that already held some of
    /// [`Generations::rooting`]'s paths in `hold` and found `valid` of them valid, so what it
    /// found isn't asked again.
    Store {
        store: &'a T,
        hold: &'a T::Hold,
        valid: &'a BTreeSet<StorePath>,
    },
}

impl<T: StoreTransport> std::fmt::Debug for Asking<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Files => "Files",
            Self::Store { .. } => "Store",
        })
    }
}

/// how a generation was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrittenBy {
    /// the newest generation already rooted the same set, so nothing was written. `asked` when
    /// finding that held its manifests, or registered its root again, through the store.
    Unchanged { asked: bool },
    /// by files alone: its store tree's top and the root over the tops that stay were the ones
    /// the directory already named, so it's a link to the same manifest and its lists.
    Files,
    /// the store was asked: its store tree was held and added, and the root registered.
    Store,
}

impl WrittenBy {
    /// whether the write made any request of the store.
    pub fn asked_store(self) -> bool {
        match self {
            Self::Unchanged { asked } => asked,
            Self::Files => false,
            Self::Store => true,
        }
    }
}

/// a generation written: it, the manifests the write added to the store, none unless the store
/// was asked, and how it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub generation: Generation,
    pub added: Vec<StorePath>,
    pub by: WrittenBy,
}

/// a generation linked under the directory's lock, with the older ones it drops and the lock,
/// which goes only once they're gone, so the next writer counts from here.
struct Linking {
    generation: Generation,
    dropped: Vec<PathBuf>,
    lock: File,
}

impl Linking {
    /// drops the older generations and lets the lock go: the write is `by`, and added `added`.
    async fn finish(self, added: Vec<StorePath>, by: WrittenBy) -> Result<Written, TransportError> {
        let Self {
            generation,
            dropped,
            lock,
        } = self;
        shikumi_parallel::blocking(move || {
            dropped.iter().try_for_each(|link| remove(link))?;
            drop(lock);
            Ok::<_, TransportError>(())
        })
        .await?;
        Ok(Written {
            generation,
            added,
            by,
        })
    }
}

/// one generation in a [`Generations`] directory: its number, and the link naming its manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Generation {
    pub number: u64,
    pub link: PathBuf,
}

/// a directory of numbered root generations, of which the newest `keep` stay. the directory
/// registers one root, on a manifest naming the kept generations' tops: the collector walks each
/// root's closure on its own, without the paths other roots already reached (`markAlive` in CppNix
/// 2.35.3 and Lix 2.96.0 `src/libstore/gc.cc`), so a root per generation would walk every output
/// the generations share once per generation, where one walks their union once.
#[derive(Debug, Clone)]
pub struct Generations {
    dir: PathBuf,
    keep: NonZeroUsize,
}

/// the directory's lock, and what the directory held when it was taken: the generations, oldest
/// first, and the manifest `root` names, if it names one in the store directory.
pub(crate) struct Held {
    lock: File,
    pub(crate) generations: Vec<Linked>,
    pub(crate) root: Option<StorePath>,
}

/// a generation with the top manifest its link names, if it names a path in the store directory.
pub(crate) struct Linked {
    pub(crate) generation: Generation,
    pub(crate) top: Option<StorePath>,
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
/// a generation's snapshots, by its number: their base names, a line each, written whole before
/// its link, so a link names a generation whose list is there. a generation without one roots
/// none.
const SNAPSHOTS: &str = "snapshots-";
/// a generation's identity and local paths, by its number: the base name of the manifest path its
/// whole set gives, store paths and local outputs alike, then a line for each of the set's paths
/// whose home is the cache, written whole under the lock with its snapshot list. a generation
/// without one is from before the cache, whose whole set was in the store, so its identity is its
/// link's top and it has no local paths.
const LOCAL: &str = "local-";
/// the links that root what a build printed for the person, a link per build, until the
/// directory's next generation is written.
const PRINTED: &str = "printed";

/// what a build printed for the person, on its way to a root of its own among a directory's
/// printed links, made by [`Generations::printed`]. its steps, [`PrintedRoot::hold`],
/// [`PrintedRoot::add`] and [`PrintedRoot::root`], come in that order, so a caller can time each.
pub struct PrintedRoot {
    /// the manifest tree over the printed set, until [`PrintedRoot::add`] has sent it.
    tree: Option<Tree>,
    link: PathBuf,
    /// the tree's manifests the store lacked when [`PrintedRoot::hold`] held them.
    missing: Vec<usize>,
    top: Option<SourceAddress>,
}

impl fmt::Debug for PrintedRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrintedRoot")
            .field("link", &self.link)
            .field("missing", &self.missing.len())
            .finish_non_exhaustive()
    }
}

impl PrintedRoot {
    /// holds the tree's manifests in `hold`, which the caller keeps until [`PrintedRoot::root`]
    /// has rooted the top, and finds which the store lacks.
    pub async fn hold<T: StoreTransport>(
        &mut self,
        store: &T,
        hold: &T::Hold,
    ) -> Result<(), TransportError> {
        let tree = self
            .tree
            .as_ref()
            .expect("a printed root is held before it's added");
        self.missing = hold_tree(store, tree, hold).await?;
        Ok(())
    }

    /// adds the manifests the store lacked, and returns them.
    pub async fn add<T: StoreTransport>(
        &mut self,
        store: &T,
        dir: &StoreDir,
    ) -> Result<Vec<StorePath>, TransportError> {
        let tree = self.tree.take().expect("a printed root is added once");
        let mut added = Vec::new();
        let missing = std::mem::take(&mut self.missing);
        self.top = Some(add_missing(store, dir, tree, missing, &mut added).await?);
        Ok(added)
    }

    /// roots the tree's top at the printed root's link.
    pub async fn root<T: StoreTransport>(self, store: &T) -> Result<(), TransportError> {
        let top = self.top.expect("a printed root is rooted once it's added");
        store
            .add_roots(&[GcRoot {
                link: self.link,
                path: top.path().clone(),
            }])
            .await
    }
}

impl Generations {
    /// a root over `printed`, which has to be valid and held by the caller, at a link named
    /// `name` among the directory's printed links, ready for its steps. nothing else writes the
    /// link, so builds that do this at once never touch each other's;
    /// [`Generations::clear_printed`] removes it.
    pub async fn printed(
        &self,
        dir: &StoreDir,
        printed: BTreeSet<StorePath>,
        name: &str,
    ) -> io::Result<PrintedRoot> {
        let at = self.dir.join(PRINTED);
        shikumi_parallel::blocking({
            let at = at.clone();
            move || std::fs::create_dir_all(at)
        })
        .await?;
        Ok(PrintedRoot {
            tree: Some(Tree::of(dir, printed).await),
            link: at.join(name),
            missing: Vec::new(),
            top: None,
        })
    }

    /// removes every link the directory holds, each generation's, the one it registers over them
    /// and every printed one, so nothing the worktree's builds made stays rooted by it. its other
    /// files, such as its lock, stay.
    pub fn release(&self) -> io::Result<()> {
        for dir in [self.dir.clone(), self.dir.join(PRINTED)] {
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in entries {
                let path = entry?.path();
                if !path.symlink_metadata()?.is_symlink() {
                    continue;
                }
                match std::fs::remove_file(&path) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// removes every printed link the directory has, whoever made it.
    pub fn clear_printed(&self) -> io::Result<()> {
        let at = self.dir.join(PRINTED);
        let entries = match std::fs::read_dir(&at) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            match std::fs::remove_file(entry?.path()) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }

    pub fn new(dir: impl Into<PathBuf>, keep: NonZeroUsize) -> Self {
        Self {
            dir: dir.into(),
            keep,
        }
    }

    /// a worktree's generations, under its `.shikumi/roots/`.
    pub fn for_worktree(worktree: &Path, keep: NonZeroUsize) -> Self {
        Self::new(crate::worktree_dir(worktree).join("roots"), keep)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// how many generations the directory keeps.
    pub fn keep(&self) -> NonZeroUsize {
        self.keep
    }

    /// the generations in the directory, oldest first.
    pub fn list(&self) -> Result<Vec<Generation>, TransportError> {
        Ok(self.scan()?.generations)
    }

    /// adds a manifest tree naming `live` as the next generation, roots it with the newest
    /// `keep - 1` before it, and drops the older ones. `live` must be valid and held by the
    /// caller, and the tree and the kept generations' manifests go into the same `hold`, so a
    /// build roots its outputs without a connection of its own.
    pub async fn write<T: StoreTransport>(
        &self,
        store: &T,
        dir: &StoreDir,
        live: BTreeSet<StorePath>,
        hold: &T::Hold,
    ) -> Result<Generation, TransportError> {
        let asking = Asking::Store {
            store,
            hold,
            valid: &BTreeSet::new(),
        };
        let written = self
            .write_rooted(dir, &Rooted::in_store(live), asking, |_| {})
            .await?;
        Ok(written
            .expect("a write that may ask the store writes a generation")
            .generation)
    }

    /// the snapshots the newest generation roots, read without the lock, as
    /// [`Generations::rooting`] is.
    pub fn snapshots(&self) -> BTreeSet<StorePath> {
        self.scan()
            .ok()
            .and_then(|scan| scan.generations.last().map(|newest| newest.number))
            .map_or_else(BTreeSet::new, |number| self.snapshots_of(number))
    }

    /// the newest generation's identity, and the paths of its set whose home is the cache, read
    /// without the lock: what the no-op guards compare and stat. a generation from before the
    /// cache, with no list, is identified by its top and has no local paths.
    pub fn newest_identity(&self, dir: &StoreDir) -> Option<(StorePath, BTreeSet<StorePath>)> {
        let newest = self.scan().ok()?.generations.pop()?;
        self.identity_of(dir, &newest)
    }

    /// generation `generation`'s identity and local paths, as [`Generations::newest_identity`]
    /// reads them.
    pub(crate) fn identity_of(
        &self,
        dir: &StoreDir,
        generation: &Generation,
    ) -> Option<(StorePath, BTreeSet<StorePath>)> {
        match self.local_list(generation.number) {
            Ok(Some(local)) => Some(local),
            Ok(None) => {
                let top = target(dir, &generation.link).ok()??;
                Some((top, BTreeSet::new()))
            }
            Err(()) => None,
        }
    }

    /// every local path a kept generation lists, or the set a build named for its owner does,
    /// which eviction leaves alone: a build's just-made outputs are named before the owner writes
    /// them. a list that can't be read keeps nothing from eviction, and costs its outputs a
    /// rebuild at most.
    pub fn kept_local(&self) -> BTreeSet<StorePath> {
        let named = self
            .pending()
            .ok()
            .flatten()
            .and_then(|pending| pending.rooted)
            .map(|rooted| rooted.local)
            .unwrap_or_default();
        let Ok(scan) = self.scan() else {
            return named;
        };
        scan.generations
            .iter()
            .filter_map(|generation| self.local_list(generation.number).ok().flatten())
            .flat_map(|(_, local)| local)
            .chain(named)
            .collect()
    }

    /// generation `number`'s identity and local paths as its list has them, none for a
    /// generation from before the cache, which has no list; an error where the list doesn't read
    /// as one [`local_list`] wrote.
    fn local_list(&self, number: u64) -> Result<Option<(StorePath, BTreeSet<StorePath>)>, ()> {
        let text = match std::fs::read_to_string(self.dir.join(format!("{LOCAL}{number}"))) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        let mut lines = text.lines();
        let identity = StorePath::from_base_name(lines.next().ok_or(())?).map_err(drop)?;
        Ok(Some((identity, listed(lines).map_err(drop)?)))
    }

    /// the snapshots generation `number` roots, none where its list is missing or unreadable,
    /// which a build then roots as if it had none, and lists again.
    pub(crate) fn snapshots_of(&self, number: u64) -> BTreeSet<StorePath> {
        let Ok(text) = std::fs::read_to_string(self.dir.join(format!("{SNAPSHOTS}{number}")))
        else {
            return BTreeSet::new();
        };
        listed(text.lines()).unwrap_or_default()
    }

    /// the manifests the directory's links name now: each generation's top and what `root`
    /// names. a writer holds them before it decides whether the directory changes, so a caller
    /// that asks the store about other paths first can ask about these in the same query. read
    /// without the lock, so a writer that moves them meanwhile leaves the write to ask again.
    pub fn rooting(&self, dir: &StoreDir) -> Vec<StorePath> {
        let Ok(scan) = self.scan() else {
            return Vec::new();
        };
        scan.generations
            .iter()
            .map(|generation| generation.link.clone())
            .chain([self.dir.join(ROOT)])
            .filter_map(|link| target(dir, &link).ok().flatten())
            .collect()
    }

    /// writes `rooted` as the directory's next generation, by files alone where its store part
    /// stays, and through the store otherwise where `asking` lets it; none where it doesn't.
    /// `on_wait` is called if another writer holds the directory's lock when this one asks for
    /// it, as [`shikumi_state::lock::take`] calls it.
    pub async fn write_rooted<T: StoreTransport, H: shikumi_state::lock::Held>(
        &self,
        dir: &StoreDir,
        rooted: &Rooted,
        asking: Asking<'_, T>,
        on_wait: impl FnOnce(&Path) -> H + Send + 'static,
    ) -> Result<Option<Written>, TransportError> {
        // a build that roots what the newest generation roots adds nothing, which only the
        // directory, read under its lock, can say. so a changed build adds its tree with the lock
        // held, and another writer of the same directory waits through that hold and those adds.
        let identity = Tree::of(dir, rooted.live()).await.top().clone();
        let tree = Tree::of(dir, rooted.store_part()).await;
        let held = self.lock(dir, on_wait).await?;
        let unchanged = match &asking {
            Asking::Files => self
                .newest(dir, &held, (&identity, tree.top()))
                .await
                .map(|newest| (newest, false)),
            Asking::Store { store, hold, valid } => {
                self.unchanged(*store, dir, &held, (&identity, tree.top()), hold, valid)
                    .await?
            }
        };
        if let Some((newest, asked)) = unchanged {
            return Ok(Some(Written {
                generation: newest,
                added: Vec::new(),
                by: WrittenBy::Unchanged { asked },
            }));
        }
        if self.root_stays(dir, &held, tree.top()).await.is_some() {
            let top = tree.top().clone();
            let linking = self.link(dir, held, &top, (&identity, rooted)).await?;
            return linking.finish(Vec::new(), WrittenBy::Files).await.map(Some);
        }
        let Asking::Store { store, hold, valid } = asking else {
            return Ok(None);
        };
        let mut added = Vec::new();
        // the hold keeps the tree until it's rooted here.
        let top = add_tree(store, dir, tree, hold, &mut added).await?;
        let (_, kept) = self.split(&held.generations);
        let mut tops = named(kept, top.path());
        // a kept generation's manifest is held by the root being replaced, unless it's from a
        // writer that died before rooting it. the hold covers that one: if it's valid it stays so
        // until the new root names it, and if it isn't it roots nothing and goes with the next
        // older ones.
        let asked: Vec<StorePath> = tops.iter().cloned().collect();
        let valid = held_valid(store, hold, asked, valid).await?;
        tops.retain(|named| valid.contains(named));
        let root = add_tree(store, dir, Tree::of(dir, tops).await, hold, &mut added).await?;
        let linking = self
            .link(dir, held, top.path(), (&identity, rooted))
            .await?;
        // the new root replaces the old one before any older generation's link goes, so the
        // directory roots a whole set of generations at every moment.
        store
            .add_roots(&[GcRoot {
                link: self.dir.join(ROOT),
                path: root.path().clone(),
            }])
            .await?;
        linking.finish(added, WrittenBy::Store).await.map(Some)
    }

    /// the root the directory registers, when a generation whose store tree's top is `top`
    /// leaves it as it is: the newest generation's top is `top`, and the root over the tops that
    /// would stay is the one the link names. a root is made from a set of tops, so generations
    /// whose store tops are one path give one root, whatever else differs between them.
    async fn root_stays(&self, dir: &StoreDir, held: &Held, top: &StorePath) -> Option<StorePath> {
        let (newest, root) = (held.generations.last()?, held.root.as_ref()?);
        if newest.top.as_ref() != Some(top) {
            return None;
        }
        let (_, kept) = self.split(&held.generations);
        (Tree::of(dir, named(kept, top)).await.top() == root).then(|| root.clone())
    }

    /// writes the next generation as a link to `top`, with its lists, under `held`, and returns
    /// it with what's left to do: dropping the generations past the keep count, which
    /// [`Linking::finish`] does once the directory's root names the tops that stay.
    async fn link(
        &self,
        dir: &StoreDir,
        held: Held,
        top: &StorePath,
        (identity, rooted): (&StorePath, &Rooted),
    ) -> Result<Linking, TransportError> {
        let number = held
            .generations
            .last()
            .map_or(1, |linked| linked.generation.number + 1);
        let link = self.dir.join(format!("{PREFIX}{number}"));
        let (dropped, _) = self.split(&held.generations);
        let dropped: Vec<PathBuf> = dropped
            .iter()
            .flat_map(|linked| {
                let number = linked.generation.number;
                [
                    linked.generation.link.clone(),
                    self.dir.join(format!("{SNAPSHOTS}{number}")),
                    self.dir.join(format!("{LOCAL}{number}")),
                ]
            })
            .collect();
        let snapshots = self.dir.join(format!("{SNAPSHOTS}{number}"));
        let local = self.dir.join(format!("{LOCAL}{number}"));
        let snapshot_text = list(&rooted.snapshots);
        let local_text = local_list(identity, &rooted.local);
        shikumi_parallel::blocking(move || {
            replace(&snapshots, snapshot_text.as_bytes())?;
            replace(&local, local_text.as_bytes())
        })
        .await?;
        make_links(vec![(link.clone(), dir.display(top))]).await?;
        Ok(Linking {
            generation: Generation { number, link },
            dropped,
            lock: held.lock,
        })
    }

    /// `generations`, oldest first, as a root written beside a newer one splits them: the older
    /// ones it drops, then the newest `keep - 1` it keeps.
    pub(crate) fn split<'a>(&self, generations: &'a [Linked]) -> (&'a [Linked], &'a [Linked]) {
        let older = generations.len().min(self.keep.get() - 1);
        generations.split_at(generations.len() - older)
    }

    /// the newest generation, when writing a new one would change nothing the directory roots,
    /// with its root registered again if the daemon's registration doesn't point back at it, and
    /// whether finding that asked the store. a manifest's path is named for the set it lists, so
    /// comparing paths compares sets, and a valid manifest's closure is whole in the store. a
    /// build's snapshots are in its set beside its outputs.
    async fn unchanged<T: StoreTransport>(
        &self,
        store: &T,
        dir: &StoreDir,
        held: &Held,
        (identity, top): (&StorePath, &StorePath),
        hold: &T::Hold,
        valid: &BTreeSet<StorePath>,
    ) -> Result<Option<(Generation, bool)>, TransportError> {
        let Some(newest) = self.newest(dir, held, (identity, top)).await else {
            return Ok(None);
        };
        let root = held
            .root
            .as_ref()
            .expect("an unchanged directory has a root");
        let asked = vec![top.clone(), root.clone()];
        let holding = !asked.iter().all(|path| valid.contains(path));
        let valid = held_valid(store, hold, asked, valid).await?;
        if !(valid.contains(top) && valid.contains(root)) {
            return Ok(None);
        }
        // a worktree moved or copied keeps its link, but the daemon's registration names where
        // the link was made, so the next collection would drop it and take what it roots. a
        // store whose registrations can't be read here is never asked to register again.
        let link = self.root_link()?;
        let registered = match store.local_roots() {
            Some(local) => {
                let link = link.clone();
                shikumi_parallel::blocking(move || local.registered(&link)).await
            }
            None => true,
        };
        if !registered {
            store
                .add_roots(&[GcRoot {
                    link,
                    path: root.clone(),
                }])
                .await?;
        }
        Ok(Some((newest, holding || !registered)))
    }

    /// the newest generation, when its identity is `identity` and its top `top`, the directory
    /// has none to drop and `root` names exactly the kept generations' tops: what's on disk is
    /// what a write of the same set would leave there.
    async fn newest(
        &self,
        dir: &StoreDir,
        held: &Held,
        (identity, top): (&StorePath, &StorePath),
    ) -> Option<Generation> {
        let (Some((newest, before)), Some(root)) = (held.generations.split_last(), &held.root)
        else {
            return None;
        };
        let (stale, kept) = self.split(before);
        // a write would drop the stale ones, which is a change.
        if newest.top.as_ref() != Some(top) || !stale.is_empty() {
            return None;
        }
        if self
            .identity_of(dir, &newest.generation)
            .map(|(id, _)| id)
            .as_ref()
            != Some(identity)
        {
            return None;
        }
        (Tree::of(dir, named(kept, top)).await.top() == root).then(|| newest.generation.clone())
    }

    /// the link the directory registers, as the transport makes it: absolute.
    pub(crate) fn root_link(&self) -> Result<PathBuf, TransportError> {
        let link = self.dir.join(ROOT);
        std::path::absolute(&link).map_err(TransportError::io(&link))
    }

    /// takes the directory's lock on the blocking pool, waiting for a writer that holds it, and
    /// reads the generations under it. the lock is the file's, so it's released when that file
    /// closes, a writer that dies included.
    pub(crate) async fn lock<H: shikumi_state::lock::Held>(
        &self,
        dir: &StoreDir,
        on_wait: impl FnOnce(&Path) -> H + Send + 'static,
    ) -> Result<Held, TransportError> {
        let generations = self.clone();
        let dir = dir.clone();
        shikumi_parallel::blocking(move || {
            let root = &generations.dir;
            std::fs::create_dir_all(root).map_err(TransportError::io(root))?;
            let path = root.join(LOCK);
            let lock =
                shikumi_state::lock::take(&path, on_wait).map_err(TransportError::io(&path))?;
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
            let root = target(&dir, &root.join(ROOT))?;
            Ok(Held {
                lock,
                generations,
                root,
            })
        })
        .await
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
            } else if [PREFIX, ROOT, SNAPSHOTS, LOCAL]
                .iter()
                .any(|kind| name.starts_with(kind))
                && is_temporary(name)
            {
                stale.push(entry.path());
            }
        }
        generations.sort_unstable_by_key(|generation| generation.number);
        Ok(Scan { generations, stale })
    }
}

/// which of `asked` are valid under `hold`: what the caller found, when it held every one of
/// them in `hold` already and found them valid, and otherwise what holding them now finds.
async fn held_valid<T: StoreTransport>(
    store: &T,
    hold: &T::Hold,
    asked: Vec<StorePath>,
    valid: &BTreeSet<StorePath>,
) -> Result<BTreeSet<StorePath>, TransportError> {
    if asked.iter().all(|path| valid.contains(path)) {
        return Ok(asked.into_iter().collect());
    }
    store.hold(hold, &asked).await
}

/// the manifests a root names when it keeps `kept` beside the generation whose top is `top`.
pub(crate) fn named(kept: &[Linked], top: &StorePath) -> BTreeSet<StorePath> {
    kept.iter()
        .filter_map(|linked| linked.top.as_ref())
        .chain([top])
        .cloned()
        .collect()
}

/// the store path the link at `link` names, if there's a link and it names one in `dir`.
fn target(dir: &StoreDir, link: &Path) -> Result<Option<StorePath>, TransportError> {
    let target = match std::fs::read_link(link) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(TransportError::io(link)(error)),
    };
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

/// a set of store paths as a listing beside the generations holds it: a base name a line.
pub(crate) fn list(paths: &BTreeSet<StorePath>) -> String {
    paths
        .iter()
        .map(|path| format!("{}\n", path.base_name()))
        .collect()
}

/// a generation's local list as [`Generations::local_list`] reads it: the identity's base name,
/// then each local path's.
fn local_list(identity: &StorePath, local: &BTreeSet<StorePath>) -> String {
    format!("{}\n{}", identity.base_name(), list(local))
}

/// the store paths a listing's `lines` name, or the first line that names none.
pub(crate) fn listed<'a>(
    lines: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeSet<StorePath>, String> {
    lines
        .into_iter()
        .map(|line| StorePath::from_base_name(line).map_err(|error| format!("{line:?}: {error}")))
        .collect()
}

/// writes `bytes` at `path` whole: to a temporary beside it, named for this process, renamed over
/// it, so a writer that dies leaves the old file or the new one, and a temporary it left is found
/// by its name. nothing is synced: what's written here is rebuilt, or read as nothing, when an
/// unclean end of the system leaves it torn, as each reader says.
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> Result<(), TransportError> {
    let dir = path.parent().expect("a listing is in its directory");
    let name = path.file_name().expect("a listing has a name");
    let mut temporary_name = name.to_owned();
    temporary_name.push(format!(".tmp-{}-0", std::process::id()));
    let temporary = dir.join(temporary_name);
    let written = (|| {
        let mut file = File::create(&temporary)?;
        std::io::Write::write_all(&mut file, bytes)?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    written.map_err(TransportError::io(path))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use shikumi_transport::{MemoryHold, MemoryStore, Operation};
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

    // a build keeps rooting a unit's snapshot until the unit publishes another or leaves the
    // plan, so the newest generation's snapshots never outnumber the plan's units.
    #[test]
    fn a_snapshot_stays_rooted_until_its_unit_replaces_it_or_leaves() {
        let path = |hash: char, name: &str| {
            let base = format!("{}-{name}", hash.to_string().repeat(32));
            StorePath::from_base_name(&base).unwrap()
        };
        let names: BTreeSet<StoreName> = ["a-session", "b-session"]
            .map(|name| StoreName::new(name).unwrap())
            .into();
        let had = BTreeSet::from([
            path('0', "a-session"),
            path('0', "b-session"),
            path('0', "gone-session"),
        ]);
        let outputs = BTreeSet::from([path('1', "a"), path('1', "b")]);
        let published = BTreeSet::from([path('1', "b-session")]);
        let rooted = Rooted::new(outputs.clone(), published, &had, &names, |_| false);
        assert_eq!(
            rooted.snapshots,
            BTreeSet::from([path('0', "a-session"), path('1', "b-session")])
        );
        assert_eq!(rooted.live().len(), 4);
        assert_eq!(rooted.outputs, outputs);
    }

    // what the conformance checks and the earlier one-manifest root rely on: a set that fits in
    // one manifest is one path whose references are exactly the set.
    #[test]
    fn a_small_set_is_one_manifest_naming_it() {
        let store = MemoryStore::default();
        let live = outputs(&store, "unit", 3);
        let top = runtime()
            .block_on(add_manifest(
                &store,
                &StoreDir::default(),
                live.clone(),
                &MemoryHold::default(),
            ))
            .unwrap();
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
            .block_on(add_manifest(
                &store,
                &dir,
                live.clone(),
                &MemoryHold::default(),
            ))
            .unwrap();
        let tree_bytes = store.received();
        assert!(first.references().len() <= FANOUT);
        assert!(first.references().len() > 1, "a set over FANOUT is split");

        let changed = live.pop_first().unwrap();
        live.insert(output(&store, "changed", 0));
        let before = store.received();
        let second = runtime
            .block_on(add_manifest(
                &store,
                &dir,
                live.clone(),
                &MemoryHold::default(),
            ))
            .unwrap();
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
            .block_on(add_manifest(&store, &dir, live, &MemoryHold::default()))
            .unwrap();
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
                .block_on(generations.write(&store, &dir, live.clone(), &MemoryHold::default()))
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

    // a set whose store part is the newest generation's, whatever its local outputs, is written by
    // files alone: a new generation with no store call, identified by the whole set; the same set
    // again adds nothing; and a set whose store part grew is refused there, left to a write
    // through the store.
    #[test]
    fn a_set_whose_store_part_stays_is_written_by_files_alone() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let worktree = tempfile::tempdir().unwrap();
        let generations = Generations::for_worktree(worktree.path(), keep(2));
        let runtime = runtime();
        let stored = outputs(&store, "stored", 2);
        // a local output is a path the store never holds.
        let local = |seed: u64| {
            let other = MemoryStore::default();
            output(&other, "local", seed)
        };
        let rooted = |local: BTreeSet<StorePath>| {
            Rooted::listed(
                stored.union(&local).cloned().collect(),
                BTreeSet::new(),
                local,
            )
        };
        let hold = MemoryHold::default();
        let none = BTreeSet::new();
        let write = |rooted: Rooted| {
            let asking = Asking::Store {
                store: &store,
                hold: &hold,
                valid: &none,
            };
            runtime
                .block_on(generations.write_rooted(&dir, &rooted, asking, |_| {}))
                .unwrap()
                .unwrap()
        };
        let by_files = |rooted: &Rooted| {
            runtime
                .block_on(generations.write_rooted(
                    &dir,
                    rooted,
                    Asking::<MemoryStore>::Files,
                    |_| {},
                ))
                .unwrap()
        };
        let first = write(rooted(BTreeSet::from([local(0)])));
        assert_eq!((first.generation.number, first.by), (1, WrittenBy::Store));
        let calls = |store: &MemoryStore| {
            [Operation::AddSources, Operation::AddRoots, Operation::Hold].map(|op| store.calls(op))
        };
        let before = calls(&store);
        let written = by_files(&rooted(BTreeSet::from([local(1)])))
            .expect("an unchanged store part is the build's to write");
        assert_eq!(
            (written.generation.number, written.by),
            (2, WrittenBy::Files)
        );
        assert_eq!(
            calls(&store),
            before,
            "a write by files alone asked the store"
        );
        let (identity, listed) = generations.newest_identity(&dir).unwrap();
        assert_eq!(listed, BTreeSet::from([local(1)]));
        let top = std::fs::read_link(&first.generation.link).unwrap();
        assert_ne!(
            std::path::PathBuf::from(dir.display(&identity)),
            top,
            "a set with a local path is identified by its store part alone"
        );
        let again = by_files(&rooted(BTreeSet::from([local(1)]))).unwrap();
        assert_eq!(
            (again.generation.number, again.by),
            (2, WrittenBy::Unchanged { asked: false })
        );
        // the same set through the store, by a caller that held none of the manifests, holds
        // them to find it unchanged: a request of the store, which the write says.
        let held = write(rooted(BTreeSet::from([local(1)])));
        assert_eq!(
            (held.generation.number, held.by),
            (2, WrittenBy::Unchanged { asked: true })
        );
        let mut grown = rooted(BTreeSet::new());
        grown.outputs.insert(output(&store, "grown", 0));
        let refused = by_files(&grown);
        assert_eq!(
            refused, None,
            "a changed store part was written without the store"
        );
        store.collect_garbage();
        assert!(stored.iter().all(|path| store.holds(path)));
    }

    #[test]
    fn an_unchanged_build_adds_no_generation_and_a_changed_one_does() {
        let store = MemoryStore::default();
        let dir = StoreDir::default();
        let worktree = tempfile::tempdir().unwrap();
        let generations = Generations::for_worktree(worktree.path(), keep(2));
        let runtime = runtime();
        let first = outputs(&store, "first", 3);
        let write = |live: &BTreeSet<StorePath>| {
            runtime
                .block_on(generations.write(&store, &dir, live.clone(), &MemoryHold::default()))
                .unwrap()
                .number
        };
        assert_eq!(write(&first), 1);
        assert_eq!(write(&first), 1, "a first rerun adds nothing");
        let mut changed = first.clone();
        changed.insert(output(&store, "changed", 0));
        assert_eq!(write(&changed), 2);
        assert_eq!(
            write(&changed),
            2,
            "a rerun with two generations kept adds nothing"
        );
        assert_eq!(
            write(&first),
            3,
            "going back to an older set is a new generation"
        );
        let root = generations.dir().join(ROOT);
        std::fs::remove_file(&root).unwrap();
        std::os::unix::fs::symlink(dir.display(changed.first().unwrap()), &root).unwrap();
        assert_eq!(
            write(&first),
            4,
            "a root that doesn't name the kept generations' manifest is written again"
        );
        let numbers: Vec<u64> = generations
            .list()
            .unwrap()
            .iter()
            .map(|g| g.number)
            .collect();
        assert_eq!(numbers, [3, 4]);
        store.collect_garbage();
        assert!(first.iter().all(|path| store.holds(path)));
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
                    &MemoryHold::default(),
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
        // the first writer's root waits inside the generations' lock, after its number is chosen.
        let paused = store.pause(Operation::AddRoots);
        let waited = Arc::new(Notify::new());
        let runtime = runtime();
        let (first, (waited_on_lock, second)) = runtime.block_on(async {
            let (first_hold, second_hold) = (MemoryHold::default(), MemoryHold::default());
            let none = BTreeSet::new();
            let first = generations.write(&store, &dir, first_set.clone(), &first_hold);
            let second = async {
                paused.entered.notified().await;
                let signal = waited.clone();
                let rooted = Rooted::in_store(second_set.clone());
                let asking = Asking::Store {
                    store: &store,
                    hold: &second_hold,
                    valid: &none,
                };
                let writing = generations
                    .write_rooted(&dir, &rooted, asking, move |_: &Path| signal.notify_one());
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
        let (first, second) = (first.unwrap(), second.unwrap().unwrap());
        assert_eq!((first.number, second.generation.number), (1, 2));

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
            .block_on(add_manifest(
                &store,
                &dir,
                live.clone(),
                &MemoryHold::default(),
            ))
            .unwrap();

        live.pop_first();
        live.insert(changed);
        store.collect_after_next_query();
        let hold = MemoryHold::default();
        let top = runtime.block_on(add_manifest(&store, &dir, live.clone(), &hold));
        let top = top.expect("the add failed on a manifest it had found valid");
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
