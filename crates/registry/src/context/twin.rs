//! the twin of a private store: the same copies at another location, for an evaluator that reads a
//! store at its real location, as Lix does (lix 2.95.4 libstore/local-fs-store.hh:70-74 and
//! libexpr/eval.cc:566-572, 2.96.0 local-fs-store.hh:70-74 and eval.cc:563-569). what the twin is
//! for, and how evaluations use it, are in
//! docs/architecture/context-cache.md.
//!
//! the twin is real directories holding hard links to the store's files, not links to the store:
//! every implementation refuses a store whose root, or a directory above it, is a symlink (cppnix
//! 2.35.3 libstore/local-store.cc:186-197, determinate 3.24.2 246-256, lix 2.95.4 and 2.96.0
//! 160-173), and Lix reads a symlinked store path at the copy it points to (lix 2.95.4
//! libexpr/eval.cc:503-515, 2.96.0 500-512), outside the twin, which pure mode refuses. a hard link
//! shares its file's filesystem, so the twin lies in the cache beside the store, at a path of
//! another depth and length.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use rayon::prelude::*;

use super::{CacheError, io_at, store_directory};

/// a private store's twin.
#[derive(Debug, Clone)]
pub(crate) struct Twin {
    root: PathBuf,
    /// the locks a copy is mirrored under, beside the root so the store's listing holds none.
    mirroring: PathBuf,
    /// the dead copies a miss moved out of the root, each one rename, for the upkeep lane to
    /// remove a file at a time.
    aside: PathBuf,
}

/// the twin's root under its directory, a level below it so the root's path differs in depth from
/// the store's as well as in length.
const LOCATED: &str = "located";

const MIRRORING: &str = "mirroring";
const ASIDE: &str = "aside";

impl Twin {
    /// the twin kept in `directory`, which the cache names for the store it mirrors.
    pub(crate) fn at(directory: PathBuf) -> Self {
        Self {
            root: directory.join(LOCATED),
            mirroring: directory.join(MIRRORING),
            aside: directory.join(ASIDE),
        }
    }

    /// the twin's root, which `local?root=` takes.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// mirrors each of `paths`, store paths whose copies lie under `store`, into the twin, unless
    /// it's there already. a copy is mirrored under a name of this process's and renamed into place,
    /// so a run that finds it there finds it whole. it's mirrored in turn, under its lock, so runs
    /// that start together don't each stage a whole tree of it, an inode per file, beside the
    /// others for all but one to throw away: the next finds it there.
    pub(crate) fn mirror(&self, store: &Path, paths: &[&str]) -> Result<(), CacheError> {
        let directory = store_directory(&self.root);
        std::fs::create_dir_all(&directory).map_err(io_at("making", &directory))?;
        std::fs::create_dir_all(&self.mirroring).map_err(io_at("making", &self.mirroring))?;
        for path in paths {
            let name = Path::new(path).file_name().ok_or_else(|| {
                io_at("mirroring", Path::new(path))(io::Error::other("it isn't a store path"))
            })?;
            let target = directory.join(name);
            let _turn = self.turn(path)?;
            if std::fs::symlink_metadata(&target).is_ok() {
                continue;
            }
            let staging = directory.join(super::owned(".mirror"));
            let source = store_directory(store).join(name);
            let mirrored = link_tree(&source, &staging).and_then(|()| {
                match std::fs::rename(&staging, &target).map_err(io_at("mirroring", &target)) {
                    // another run mirrored the same copy first; either is the same tree.
                    Err(_) if target.exists() => {
                        let _ = shikumi_tree::remove_tree(&staging);
                        Ok(())
                    }
                    other => other,
                }
            });
            if mirrored.is_err() {
                let _ = shikumi_tree::remove_tree(&staging);
            }
            mirrored?;
        }
        Ok(())
    }

    /// holds, until what it returns is dropped, the turn to mirror `path`.
    fn turn(&self, path: &str) -> Result<Vec<File>, CacheError> {
        super::striped(&self.mirroring, &[path])
    }

    /// moves every mirrored copy whose original `store` doesn't hold out of the root, and what a
    /// run that died left mirroring, one rename each, for [`Twin::remove_aside`]; a miss pays a
    /// rename per copy where removing it is one per file. returns each move that failed.
    pub(crate) fn set_aside(&self, store: &Path) -> Vec<super::UpkeepFailed> {
        let directory = store_directory(&self.root);
        super::sweep(&directory);
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return Vec::new();
        };
        let mut failed = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            // a copy still being mirrored, under a live run's own name, isn't the store's.
            if name.to_str().and_then(super::owner).is_some() {
                continue;
            }
            if std::fs::symlink_metadata(store_directory(store).join(&name)).is_ok() {
                continue;
            }
            // a name of this process's, so two misses setting the same name aside don't meet.
            let moved = std::fs::create_dir_all(&self.aside).and_then(|()| {
                std::fs::rename(entry.path(), self.aside.join(super::owned("copy")))
            });
            if let Err(error) = moved {
                failed.push(super::UpkeepFailed::Prune {
                    entry: entry.path(),
                    error: error.to_string(),
                });
            }
        }
        failed
    }

    /// removes what misses set aside, a step at a time under `quiet`'s look, stopping at the first
    /// look that finds a run sharing the store's collection lock or waiting for it. returns each
    /// removal that failed.
    pub(crate) fn remove_aside(
        &self,
        quiet: &shikumi_state::lane::Quiet,
    ) -> Vec<super::UpkeepFailed> {
        let Ok(entries) = std::fs::read_dir(&self.aside) else {
            return Vec::new();
        };
        let mut failed = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            match quiet.remove(&entry.path(), || {}) {
                Ok(()) => {}
                Err(shikumi_state::lane::Halt::Stopped(_)) => break,
                Err(shikumi_state::lane::Halt::Failed(error)) => {
                    failed.push(super::UpkeepFailed::Prune {
                        entry: entry.path(),
                        error: error.to_string(),
                    });
                }
            }
        }
        failed
    }

    /// removes the whole twin, with the store it mirrors.
    pub(crate) fn remove(&self) {
        if let Some(twin) = self.root.parent() {
            let _ = shikumi_tree::remove_tree(twin);
        }
    }
}

/// a tree at `to` whose directories are new and whose files are hard links to `from`'s, and whose
/// symlinks say what `from`'s say.
fn link_tree(from: &Path, to: &Path) -> Result<(), CacheError> {
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut links = Vec::new();
    walk(
        from,
        Path::new(""),
        &mut directories,
        &mut files,
        &mut links,
    )
    .map_err(io_at("reading", from))?;
    std::fs::create_dir(to).map_err(io_at("mirroring", to))?;
    for directory in &directories {
        std::fs::create_dir(to.join(directory)).map_err(io_at("mirroring", &to.join(directory)))?;
    }
    for (link, target) in &links {
        std::os::unix::fs::symlink(target, to.join(link))
            .map_err(io_at("mirroring", &to.join(link)))?;
    }
    files.par_iter().try_for_each(|file| {
        std::fs::hard_link(from.join(file), to.join(file))
            .map_err(io_at("mirroring", &to.join(file)))
    })
}

fn walk(
    root: &Path,
    relative: &Path,
    directories: &mut Vec<PathBuf>,
    files: &mut Vec<PathBuf>,
    links: &mut Vec<(PathBuf, PathBuf)>,
) -> io::Result<()> {
    for entry in std::fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let path = relative.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            directories.push(path.clone());
            walk(root, &path, directories, files, links)?;
        } else if kind.is_symlink() {
            links.push((path.clone(), std::fs::read_link(root.join(&path))?));
        } else {
            files.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::layer::STORE_NAMES;

    // a keyed copy's store path and the copy of it in the store at `store`.
    fn keyed(store: &Path, hash: &str) -> (String, PathBuf) {
        let name = format!("{hash}-{}", STORE_NAMES.keyed);
        (
            format!(
                "{}/{name}",
                shikumi_derivation::StoreDir::default().as_str()
            ),
            store_directory(store).join(name),
        )
    }

    fn tree(root: &Path) {
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/c.nix"), "1").unwrap();
        std::fs::write(root.join("d.nix"), "2").unwrap();
        std::os::unix::fs::symlink("d.nix", root.join("e")).unwrap();
    }

    // the twin holds the same tree, NAR for NAR, at another location, sharing the files' inodes.
    #[test]
    fn a_mirrored_copy_is_the_same_tree_elsewhere() {
        let cache = tempfile::tempdir().unwrap();
        let store = cache.path().join("stores/0123456789abcdef");
        let (path, copy) = keyed(&store, "aaaa");
        tree(&copy);
        let twin = Twin::at(cache.path().join("twins/0123456789abcdef"));
        twin.mirror(&store, &[&path]).unwrap();
        let (_, mirrored) = keyed(twin.root(), "aaaa");
        assert_eq!(
            super::super::tree::directory(&copy).unwrap(),
            super::super::tree::directory(&mirrored).unwrap()
        );
        assert_eq!(
            std::fs::metadata(copy.join("d.nix")).unwrap().ino(),
            std::fs::metadata(mirrored.join("d.nix")).unwrap().ino()
        );
        assert_ne!(
            twin.root().to_string_lossy().len(),
            store.to_string_lossy().len()
        );
        // a second mirror of the same copy finds it there.
        twin.mirror(&store, &[&path]).unwrap();
    }

    // a run that finds another mirroring a copy waits for it to land and then finds it there,
    // rather than staging its own tree beside it.
    #[test]
    fn mirrors_of_one_copy_take_turns() {
        let cache = tempfile::tempdir().unwrap();
        let store = cache.path().join("stores/0123456789abcdef");
        let (path, copy) = keyed(&store, "aaaa");
        tree(&copy);
        let twin = Twin::at(cache.path().join("twins/0123456789abcdef"));
        std::fs::create_dir_all(&twin.mirroring).unwrap();
        let held = twin.turn(&path).unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let waiting = {
            let (twin, store, path) = (twin.clone(), store.clone(), path.clone());
            std::thread::spawn(move || {
                twin.mirror(&store, &[&path]).unwrap();
                let _ = done.send(());
            })
        };
        assert!(
            finished
                .recv_timeout(std::time::Duration::from_millis(500))
                .is_err(),
            "a second run mirrored the copy while another held its turn"
        );
        assert_eq!(
            std::fs::read_dir(store_directory(twin.root()))
                .unwrap()
                .count(),
            0,
            "a run waiting for its turn staged a tree"
        );
        drop(held);
        finished
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        waiting.join().unwrap();
        assert!(keyed(twin.root(), "aaaa").1.join("d.nix").exists());
    }

    // a copy the store has let go goes from the twin with the next maintenance; one a live run is
    // still mirroring stays.
    #[test]
    fn a_copy_the_store_lost_is_pruned() {
        let cache = tempfile::tempdir().unwrap();
        let store = cache.path().join("stores/0123456789abcdef");
        let (lost, lost_copy) = keyed(&store, "aaaa");
        let (kept, kept_copy) = keyed(&store, "bbbb");
        tree(&lost_copy);
        tree(&kept_copy);
        let twin = Twin::at(cache.path().join("twins/0123456789abcdef"));
        twin.mirror(&store, &[&lost, &kept]).unwrap();
        let mirroring = store_directory(twin.root()).join(super::super::owned(".mirror"));
        std::fs::create_dir(&mirroring).unwrap();
        shikumi_tree::remove_tree(&lost_copy).unwrap();
        assert_eq!(twin.set_aside(&store), []);
        let mut left: Vec<_> = std::fs::read_dir(store_directory(twin.root()))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        left.sort();
        assert_eq!(left, [mirroring, keyed(twin.root(), "bbbb").1]);
        // the miss moved the lost copy aside whole; the lane removes it, with no run sharing the
        // store's collection lock.
        let aside = cache.path().join("twins/0123456789abcdef/aside");
        assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 1);
        let lane = shikumi_state::lane::Lane::new(shikumi_state::turns::Turns::at(
            &cache.path().join("gc.lock"),
        ));
        assert_eq!(twin.remove_aside(&lane.quiet().unwrap()), []);
        assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 0);
    }

    // the lane gives way to a run: with the store's collection lock shared, as a run holds it
    // between collections, the lane removes nothing it set aside and leaves it for a later lane.
    #[test]
    fn the_lane_leaves_what_was_set_aside_while_a_run_shares_the_lock() {
        let cache = tempfile::tempdir().unwrap();
        let store = cache.path().join("stores/0123456789abcdef");
        let (lost, lost_copy) = keyed(&store, "aaaa");
        tree(&lost_copy);
        let twin = Twin::at(cache.path().join("twins/0123456789abcdef"));
        twin.mirror(&store, &[&lost]).unwrap();
        shikumi_tree::remove_tree(&lost_copy).unwrap();
        assert_eq!(twin.set_aside(&store), []);
        let turns = shikumi_state::turns::Turns::at(&cache.path().join("gc.lock"));
        let _run = turns.share().unwrap();
        let lane = shikumi_state::lane::Lane::new(turns.clone());
        assert_eq!(twin.remove_aside(&lane.quiet().unwrap()), []);
        let aside = cache.path().join("twins/0123456789abcdef/aside");
        assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 1);
    }

    // a mirrored copy a miss can't set aside comes back naming it and why, and stays for a later
    // run's upkeep: here the twin's store directory can't be written.
    #[test]
    fn a_copy_the_prune_cant_remove_is_said() {
        use std::os::unix::fs::PermissionsExt;
        let cache = tempfile::tempdir().unwrap();
        let store = cache.path().join("stores/0123456789abcdef");
        let (lost, lost_copy) = keyed(&store, "aaaa");
        tree(&lost_copy);
        let twin = Twin::at(cache.path().join("twins/0123456789abcdef"));
        twin.mirror(&store, &[&lost]).unwrap();
        shikumi_tree::remove_tree(&lost_copy).unwrap();
        let directory = store_directory(twin.root());
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();
        let failed = twin.set_aside(&store);
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        let [super::super::UpkeepFailed::Prune { entry, .. }] = failed.as_slice() else {
            panic!("one failed removal, not {failed:?}");
        };
        assert_eq!(*entry, keyed(twin.root(), "aaaa").1);
        assert!(
            failed[0]
                .to_string()
                .contains("stays until a later run's upkeep")
        );
    }
}
