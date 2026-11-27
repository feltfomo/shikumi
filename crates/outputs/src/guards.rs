//! the guards a no-op build decides on without the daemon: when every one holds, what the build
//! would root is what the worktree roots already, rooted in a way the next collection keeps, and
//! the build opens no connection. when any fails, the build asks the store, as
//! docs/explanation/architecture.md says under Scale. every check reads files: the links, the
//! generation's lists, the daemon's registration, the store's paths and the cache's copies, never
//! the store's database.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use shikumi_derivation::{StoreDir, StoreName, StorePath};
use shikumi_parallel::rayon::prelude::*;
use shikumi_transport::LocalRoots;

use crate::roots::{Generation, Generations, Rooted, Tree};

shikumi_contract::closed_set! {
    /// one guard of a no-op that asks no daemon. a test fails each in turn and expects the store
    /// asked, so a guard added here fails it until it says how.
    Guard {
        Store = "store": "the store is the local daemon's, at the directory its files are in",
        Plan = "plan": "the plan came from its cache, so nothing it was made from changed",
        Links = "links": "the links name manifests on disk, and the root names the kept ones",
        Set = "set": "every unit was found, and their outputs, as the cache holds them or not, are the newest generation's set",
        Registered = "registered": "the daemon's registration of the root points back at its link",
        Outputs = "outputs": "every output is on disk, in the store or where the cache holds it",
    }
}

impl Generations {
    /// the newest generation, when every [`Guard`] holds for a build whose outputs are `outputs`,
    /// none when a unit wasn't found, of units whose snapshots are named `names`, with a plan
    /// that came from its cache when `cached`, `copies` saying where the cache holds each of them
    /// it's home to; else the first guard that fails. such a build publishes no snapshot, so it
    /// roots what [`Rooted::new`] keeps of the newest generation's. checked under the directory's
    /// lock, so no writer moves a link meanwhile, `on_wait` called on a wait for it as
    /// [`shikumi_state::lock::take`] calls it.
    pub async fn rooted<H: shikumi_state::lock::Held>(
        &self,
        dir: &StoreDir,
        local: Option<LocalRoots>,
        cached: bool,
        (outputs, names, copies): (
            Option<BTreeSet<StorePath>>,
            &BTreeSet<StoreName>,
            &BTreeMap<StorePath, PathBuf>,
        ),
        on_wait: impl FnOnce(&std::path::Path) -> H + Send + 'static,
    ) -> Result<Generation, Guard> {
        let local = local.ok_or(Guard::Store)?;
        if !cached {
            return Err(Guard::Plan);
        }
        let held = self.lock(dir, on_wait).await.map_err(|_| Guard::Links)?;
        let manifests: Vec<StorePath> = held
            .generations
            .iter()
            .map(|linked| linked.top.clone())
            .chain([held.root.clone()])
            .collect::<Option<_>>()
            .ok_or(Guard::Links)?;
        let newest = held.generations.last().ok_or(Guard::Links)?;
        let top = newest.top.clone().ok_or(Guard::Links)?;
        let (stale, kept) = self.split(&held.generations[..held.generations.len() - 1]);
        let root = held.root.as_ref().ok_or(Guard::Links)?;
        if !stale.is_empty() || Tree::of(dir, crate::roots::named(kept, &top)).await.top() != root {
            return Err(Guard::Links);
        }
        let outputs = outputs.ok_or(Guard::Set)?;
        let had = self.snapshots_of(newest.generation.number);
        let rooted = Rooted::new(outputs, BTreeSet::new(), &had, names, |path| {
            copies.contains_key(path)
        });
        let (identity, listed) = self
            .identity_of(dir, &newest.generation)
            .ok_or(Guard::Set)?;
        let tree = Tree::of(dir, rooted.store_part()).await;
        if *tree.top() != top
            || *Tree::of(dir, rooted.live()).await.top() != identity
            || listed != *rooted.local()
        {
            return Err(Guard::Set);
        }
        let copied: Vec<PathBuf> = rooted
            .local()
            .iter()
            .map(|path| copies[path].clone())
            .collect();
        let generation = newest.generation.clone();
        let link = self.root_link().map_err(|_| Guard::Registered)?;
        // a stat per output, which a wide workspace has thousands of, so they run side by side.
        let checked = shikumi_parallel::run(move || {
            if !on_disk(&local, &manifests) {
                return Err(Guard::Links);
            }
            if !local.registered(&link) {
                return Err(Guard::Registered);
            }
            if !on_disk(&local, tree.live())
                || !copied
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

/// whether every path in `paths` is on disk.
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
                (Some(self.live.clone()), &BTreeSet::new(), &BTreeMap::new()),
                |_| {},
            ))
        }

        fn local(&self) -> LocalRoots {
            self.store.local_roots().unwrap()
        }

        fn root_link(&self, worktree: &Path) -> std::path::PathBuf {
            worktree.join(".shikumi/roots/root")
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
                            (Some(other), &BTreeSet::new(), &BTreeMap::new()),
                            |_| {},
                        ));
                    assert_eq!(failed.unwrap_err(), guard);
                    let unfound =
                        runtime().block_on(world.generations(world.worktree.path()).rooted(
                            world.store.dir(),
                            local.clone(),
                            cached,
                            (None, &BTreeSet::new(), &BTreeMap::new()),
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
            (Some(world.live.clone()), &BTreeSet::new(), &BTreeMap::new()),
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
