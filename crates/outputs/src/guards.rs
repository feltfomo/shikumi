//! the guards a no-op build decides on without the daemon. when every one holds, what the build
//! would root is what the worktree roots already, rooted in a way the next collection keeps, and
//! the build asks the store nothing. when any fails, the build asks the store, as
//! docs/architecture/scale.md says. every check reads files, never the store's database, as
//! docs/architecture/roots-and-state.md says.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use shikumi_derivation::{StoreDir, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_transport::LocalRoots;

use crate::roots::{Generation, Generations, Rooted, Top, Tree, root_over};

shikumi_contract::closed_set! {
    /// one guard of a no-op that asks no daemon. a test fails each in turn and expects the store
    /// asked, so a guard added here fails it until it says how.
    Guard {
        Store = "store": "nothing is rooted, or the store is the local daemon's, at the directory its files are in",
        Plan = "plan": "the plan came from its cache, so nothing it was made from changed",
        Links = "links": "the links name manifests on disk, and the root names the kept ones",
        Set = "set": "every unit was found, and their outputs, as the cache holds them or not, are the newest generation's set",
        Registered = "registered": "the daemon's registration of the root points back at its link",
        Outputs = "outputs": "every output is on disk, in the store or where the cache holds it",
    }
}

impl Generations {
    /// the newest generation when every [`Guard`] holds, else the first guard that fails.
    ///
    /// `outputs` is the build's outputs, none when a unit wasn't found. `cached` says the plan came
    /// from its cache. `copies` says where the cache holds each output it's home to. the guards are
    /// checked under the directory's lock, so no writer moves a link meanwhile. `on_wait` is
    /// called on a wait for that lock, as [`shikumi_state::lock::take`] calls it.
    pub async fn rooted<H: shikumi_state::lock::Held>(
        &self,
        dir: &StoreDir,
        local: Option<LocalRoots>,
        cached: bool,
        (outputs, copies): (Option<BTreeSet<StorePath>>, &BTreeMap<StorePath, PathBuf>),
        on_wait: impl FnOnce(&std::path::Path) -> H + Send + 'static,
    ) -> Result<Generation, Guard> {
        if !cached {
            return Err(Guard::Plan);
        }
        let held = self.lock(dir, on_wait).await.map_err(|_| Guard::Links)?;
        let (newest, before) = held.generations.split_last().ok_or(Guard::Links)?;
        let unreadable = |linked: &crate::roots::Linked| linked.top == Top::Unreadable;
        if held.generations.iter().any(unreadable) {
            return Err(Guard::Links);
        }
        let top = &newest.top;
        let (stale, kept) = self.split(before);
        if !stale.is_empty() || root_over(dir, kept, top).await != held.root {
            return Err(Guard::Links);
        }
        let outputs = outputs.ok_or(Guard::Set)?;
        let rooted = Rooted::new(outputs, |path| copies.contains_key(path));
        let (identity, listed) = self.identity_of(&newest.generation).ok_or(Guard::Set)?;
        let tree = Tree::of(dir, rooted.store_part()).await;
        if tree.stored() != *top
            || *Tree::of(dir, rooted.outputs().clone()).await.top() != identity
            || listed != *rooted.local()
        {
            return Err(Guard::Set);
        }
        // a directory with nothing in the store has no root, and needs no daemon's files to say so.
        let in_store = match &held.root {
            None => None,
            Some(root) => {
                let manifests: Vec<StorePath> = held
                    .generations
                    .iter()
                    .filter_map(|linked| linked.top.manifest())
                    .chain([root])
                    .cloned()
                    .collect();
                let link = self.root_link().map_err(|_| Guard::Registered)?;
                Some((local.ok_or(Guard::Store)?, manifests, link))
            }
        };
        let copied: Vec<PathBuf> = rooted
            .local()
            .iter()
            .map(|path| copies[path].clone())
            .collect();
        let generation = newest.generation.clone();
        // a stat per output, which a wide workspace has thousands of, so they run side by side.
        let checked = shikumi_parallel::run(move || {
            if let Some((local, manifests, link)) = in_store {
                if !on_disk(&local, &manifests) {
                    return Err(Guard::Links);
                }
                if !local.registered(&link) {
                    return Err(Guard::Registered);
                }
                if !on_disk(&local, tree.live()) {
                    return Err(Guard::Outputs);
                }
            }
            if !copied
                .par_iter()
                .all(|copy| std::fs::symlink_metadata(copy).is_ok())
            {
                return Err(Guard::Outputs);
            }
            Ok(())
        })
        .await;
        drop(held);
        checked.map(|()| generation)
    }
}

fn on_disk(local: &LocalRoots, paths: &[StorePath]) -> bool {
    paths
        .par_iter()
        .all(|path| std::fs::symlink_metadata(local.on_disk(path)).is_ok())
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use shikumi_derivation::{NarNode, References, StoreName};
    use shikumi_transport::{MemoryHold, MemoryStore, StoreTransport};

    use super::*;
    use crate::roots::{Asking, Written, WrittenBy};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    /// a store on disk holding `count` outputs, and a worktree whose newest generation roots
    /// them, written as a build writes it.
    struct World {
        store: MemoryStore,
        worktree: tempfile::TempDir,
        live: BTreeSet<StorePath>,
    }

    impl World {
        fn new(count: u64) -> Self {
            let store = MemoryStore::on_disk().unwrap();
            let live = (0..count).map(|seed| output(&store, seed)).collect();
            let world = Self {
                store,
                worktree: tempfile::tempdir().unwrap(),
                live,
            };
            world.write(world.worktree.path());
            world
        }

        fn generations(&self, worktree: &Path) -> Generations {
            Generations::for_worktree(worktree, NonZeroUsize::new(2).unwrap())
        }

        /// a build of the same outputs, through the store, in `worktree`.
        fn write(&self, worktree: &Path) -> Generation {
            let hold = MemoryHold::default();
            runtime()
                .block_on(self.generations(worktree).write(
                    &self.store,
                    self.store.dir(),
                    self.live.clone(),
                    &hold,
                ))
                .unwrap()
        }

        fn rooted(&self, local: Option<LocalRoots>, cached: bool) -> Result<Generation, Guard> {
            runtime().block_on(self.generations(self.worktree.path()).rooted(
                self.store.dir(),
                local,
                cached,
                (Some(self.live.clone()), &BTreeMap::new()),
                |_| {},
            ))
        }

        fn local(&self) -> LocalRoots {
            self.store.local_roots().unwrap()
        }

        fn root_link(&self, worktree: &Path) -> std::path::PathBuf {
            crate::worktree_dir(worktree).join("roots/root")
        }
    }

    fn output(store: &MemoryStore, seed: u64) -> StorePath {
        let nar = NarNode::regular(false, format!("output {seed}\n").into_bytes())
            .to_nar()
            .unwrap();
        let path = store
            .dir()
            .source_address(
                &StoreName::new("unit").unwrap(),
                nar.hash,
                References::default(),
            )
            .unwrap()
            .path()
            .clone();
        store.insert(path.clone(), BTreeSet::new(), nar.bytes);
        path
    }

    // the guarded no-op asks the store nothing: every guard holding gives the newest generation,
    // and failing any one gives that guard, which sends the build to the store. the match is
    // exhaustive, so a guard added fails to build here until it says how it fails.
    #[test]
    fn each_guard_that_fails_sends_the_build_to_the_store() {
        let world = World::new(3);
        let asked = world.store.calls(shikumi_transport::Operation::Hold);
        let newest = world.rooted(Some(world.local()), true).unwrap();
        assert_eq!(newest.number, 1);
        assert_eq!(world.store.calls(shikumi_transport::Operation::Hold), asked);
        for &guard in Guard::ALL {
            let world = World::new(3);
            let mut local = Some(world.local());
            let mut cached = true;
            match guard {
                Guard::Store => local = None,
                Guard::Plan => cached = false,
                Guard::Links => {
                    std::fs::remove_file(world.root_link(world.worktree.path())).unwrap();
                }
                Guard::Set => {
                    output(&world.store, 99);
                    let other: BTreeSet<StorePath> = world.live.iter().skip(1).cloned().collect();
                    let failed =
                        runtime().block_on(world.generations(world.worktree.path()).rooted(
                            world.store.dir(),
                            local.clone(),
                            cached,
                            (Some(other), &BTreeMap::new()),
                            |_| {},
                        ));
                    assert_eq!(failed.unwrap_err(), guard);
                    let unfound =
                        runtime().block_on(world.generations(world.worktree.path()).rooted(
                            world.store.dir(),
                            local.clone(),
                            cached,
                            (None, &BTreeMap::new()),
                            |_| {},
                        ));
                    assert_eq!(unfound.unwrap_err(), guard);
                    continue;
                }
                Guard::Registered => {
                    let link = world.root_link(world.worktree.path());
                    std::fs::remove_file(world.local().registration(&link)).unwrap();
                }
                Guard::Outputs => {
                    world.store.remove(world.live.first().unwrap());
                }
            }
            assert_eq!(world.rooted(local, cached).unwrap_err(), guard, "{guard}");
        }
    }

    impl World {
        /// writes a generation of one output the cache is home to, named `name`, in `worktree` by
        /// files alone.
        fn write_local(&self, worktree: &Path, name: &str) -> Option<Written> {
            self.write_beside(worktree, BTreeSet::new(), name, false)
        }

        /// writes a generation of `stored`, which the store is home to, and of one output the
        /// cache is, named `name`: by files alone, or through the store where `store` says.
        fn write_beside(
            &self,
            worktree: &Path,
            stored: BTreeSet<StorePath>,
            name: &str,
            store: bool,
        ) -> Option<Written> {
            let hold = MemoryHold::default();
            let asking = if store {
                Asking::Store {
                    store: &self.store,
                    hold: &hold,
                    valid: &BTreeSet::new(),
                }
            } else {
                Asking::Files {
                    local: Some(self.local()),
                }
            };
            let cached = local(name);
            let outputs = stored.into_iter().chain([cached.clone()]).collect();
            let set = Rooted::new(outputs, |path| *path == cached);
            runtime()
                .block_on(self.generations(worktree).write_rooted(
                    self.store.dir(),
                    &set,
                    asking,
                    |_| {},
                ))
                .unwrap()
        }
    }

    fn local(name: &str) -> StorePath {
        StorePath::from_base_name(&format!("00000000000000000000000000000000-{name}")).unwrap()
    }

    // a worktree whose outputs are all the cache's has nothing for a collection to keep, so its
    // generations are files alone, with no root, and its no-op needs no daemon's files.
    #[test]
    fn a_generation_with_nothing_in_the_store_leaves_no_root_and_asks_nothing() {
        let world = World::new(0);
        let elsewhere = tempfile::tempdir().unwrap();
        let written = world
            .write_local(elsewhere.path(), "a")
            .expect("nothing in the store is the build's to write");
        assert_eq!(written.by, WrittenBy::Files);
        assert!(!world.root_link(elsewhere.path()).is_symlink());
        let copy = elsewhere.path().join("copy");
        std::fs::write(&copy, "a").unwrap();
        let rooted = runtime().block_on(world.generations(elsewhere.path()).rooted(
            world.store.dir(),
            None,
            true,
            (
                Some(BTreeSet::from([local("a")])),
                &BTreeMap::from([(local("a"), copy)]),
            ),
            |_| {},
        ));
        assert_eq!(rooted.unwrap(), written.generation);
        for operation in shikumi_transport::Operation::ALL {
            assert_eq!(world.store.calls(*operation), 0, "{operation:?}");
        }
    }

    // the root goes only with the last kept generation that has something in the store, so
    // switching back to that one finds what it rooted.
    #[test]
    fn a_directory_keeps_its_root_while_a_kept_generation_has_something_in_the_store() {
        let world = World::new(3);
        let worktree = world.worktree.path();
        let written = world.write_local(worktree, "a").unwrap();
        assert_eq!(
            (written.generation.number, written.by),
            (2, WrittenBy::Files)
        );
        world.store.collect_garbage();
        assert!(world.live.iter().all(|path| world.store.holds(path)));
        let written = world.write_local(worktree, "b").unwrap();
        assert_eq!(
            (written.generation.number, written.by),
            (3, WrittenBy::Files)
        );
        assert!(!world.root_link(worktree).is_symlink());
        world.store.collect_garbage();
        assert!(!world.live.iter().any(|path| world.store.holds(path)));
    }

    // a write by files alone never leaves a moved worktree's root unregistered, though the store
    // part is what the root names already. it's the owner's, which registers the root where the
    // worktree is.
    #[test]
    fn a_moved_worktree_s_write_by_files_waits_for_its_root_s_registration() {
        let world = World::new(3);
        let write = |worktree: &Path, name: &str, store: bool| {
            world.write_beside(worktree, world.live.clone(), name, store)
        };
        assert!(write(world.worktree.path(), "a", false).is_some());
        let moved = tempfile::tempdir().unwrap();
        let to = moved.path().join("w");
        std::fs::rename(world.worktree.path(), &to).unwrap();
        for name in ["a", "b"] {
            assert_eq!(write(&to, name, false), None, "{name}");
        }
        write(&to, "b", true).unwrap();
        assert!(world.local().registered(&world.root_link(&to)));
        world.store.collect_garbage();
        assert!(world.live.iter().all(|path| world.store.holds(path)));
    }

    // a worktree moved keeps its links, but the daemon's registration names where the root was
    // made, so the next collection drops it and takes every output. a no-op through the store
    // registers the root again, and the outputs outlive a collection.
    #[test]
    fn a_moved_worktree_s_no_op_registers_its_root_again() {
        let world = World::new(3);
        let moved = tempfile::tempdir().unwrap();
        let to = moved.path().join("w");
        std::fs::rename(world.worktree.path(), &to).unwrap();
        let rooted = runtime().block_on(world.generations(&to).rooted(
            world.store.dir(),
            Some(world.local()),
            true,
            (Some(world.live.clone()), &BTreeMap::new()),
            |_| {},
        ));
        assert_eq!(rooted.unwrap_err(), Guard::Registered);
        let generation = world.write(&to);
        assert_eq!(generation.number, 1, "a no-op added a generation");
        assert!(world.local().registered(&world.root_link(&to)));
        world.store.collect_garbage();
        for path in &world.live {
            assert!(world.store.holds(path), "{path} was collected");
        }
    }
}
