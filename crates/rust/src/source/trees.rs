//! each source read from disk, kept as a tree under the workspace's sources cache: a directory
//! laid out as the source's NAR, named for its store path, which the owned sandbox shows a unit
//! in the store path's place. a build that changes a source then sends the store none of it
//! unless an output it keeps refers to it, which [`shikumi_engine::Input`] describes, so what an
//! edit costs grows with what it changed, not with the package.
//!
//! a tree's files are hard links into one directory of files named by their digests, each copied
//! from the checkout once and held to the digest its source was addressed by as it's copied, so a
//! new tree costs a link per file and the bytes of the files that changed. a tree sits in a
//! directory of its package's own, beside a list of the files it links. it's made under a
//! temporary name and renamed into place whole, and never written again, since its name is its
//! bytes' address. its files are read-only. its directories stay writable by their owner, as a
//! checkout's are, so whatever removes a worktree, `rm -r` or `git worktree remove`, removes its
//! trees too: only the owner's own processes could add to one, as they could to its `.git`.
//!
//! what's reused is trusted by its name alone. a file gets its digest's name only once it's
//! whole, and a tree its store path's only once it's made, so a build that dies, or a tree that
//! fails part way, leaves only temporaries. nothing is synced, since the cache is rebuilt from
//! the checkout whenever it can't be trusted, and an unclean end of the system is the one time
//! it can't: a file or a tree renamed into place may come back short or empty. so the cache
//! records the [`shikumi_stat::boot`] it was made in, and the first build of another boot
//! discards it whole and makes it again.
//!
//! a build holds the trees' lock shared for as long as its plan lives, through each input's
//! [`shikumi_engine::Tree`]. one that can take the lock alone makes its trees, then removes every
//! other tree of the packages it built, every package the workspace doesn't have, and every
//! file only those trees linked, as their lists name them. a package this build didn't select
//! keeps its tree, so builds of different selections don't undo each other's. where a list can't
//! say what its tree linked, because temporaries were left or a list is missing or names
//! something that isn't a stored file, the sweep removes every stored file no tree links.

use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shikumi_derivation::{Hashing, Sha256, SourceAddress};
use shikumi_engine::Tree;
use shikumi_parallel::rayon::prelude::*;
use shikumi_stat::Temporary;

use super::{Entry, Laid, Placed};
use crate::RustError;

/// where under the sources cache the trees are, in a directory per package.
const TREES: &str = "trees";
/// where under the sources cache the trees' files are, each named for its digest.
const FILES: &str = "files";
/// where under the sources cache what's being made is, so a sweep finds what a build left
/// without listing every file.
const MAKING: &str = "making";
const LOCK: &str = "trees.lock";
/// the boot the trees and their files were made in.
const BOOT: &str = "boot";
/// what a tree's list of the files it links is named, beside it.
const LIST: &str = ".list";

/// the trees' lock, held shared, so no other build removes a tree this one's plan shows.
#[derive(Debug)]
struct Kept {
    _lock: File,
}

/// each of `sources`' tree, in their order, made where it isn't kept yet, under `caches`, each
/// holding the lock that keeps it. `workspace` is every package id the workspace has.
pub(super) fn keep(
    caches: &Path,
    sources: &[(&Laid, &SourceAddress)],
    workspace: &[&str],
) -> Result<Vec<Tree>, RustError> {
    let cache = Cache {
        trees: caches.join(TREES),
        files: caches.join(FILES),
        making: caches.join(MAKING),
    };
    for dir in [&cache.trees, &cache.files, &cache.making] {
        fs::create_dir_all(dir).map_err(failed(dir))?;
    }
    let at = caches.join(LOCK);
    let placed: Vec<Site> = sources
        .iter()
        .map(|(laid, address)| Site {
            laid,
            package: package(&laid.id),
            name: address.path().base_name(),
        })
        .collect();
    let boot = shikumi_stat::boot();
    let stamp = caches.join(BOOT);
    let workspace: HashSet<String> = workspace.iter().map(|id| package(id)).collect();
    // a sweep needs the lock alone, and is skipped while another build holds it. the lock alone
    // is given up before the shared one is taken, since a second lock on one file through
    // another handle would wait for it; a tree another build's sweep removed in between is made
    // again under the shared lock, which no sweep runs beside.
    let shared = loop {
        let alone = shikumi_state::lock::try_take(&at).map_err(failed(&at))?;
        if alone.is_some() {
            // nothing else holds the lock, so whatever is being made was left by a build that
            // ended part way, or a tree that failed, and may have left a file no tree links.
            if !stamped(&stamp, boot.as_deref()) {
                cache.forget()?;
                if let Some(boot) = &boot {
                    shikumi_stat::replace(&stamp, boot.as_bytes()).map_err(failed(&stamp))?;
                }
            }
            let crashed = cache.clear_making()?;
            cache.make_all(&placed)?;
            cache.sweep(&placed, &workspace, crashed)?;
        }
        drop(alone);
        let shared = shikumi_state::lock::share(&at).map_err(failed(&at))?;
        // whoever held the lock alone has discarded an earlier boot's cache, unless it failed
        // first, which leaves it to this build. with no boot to tell by, every build that holds
        // the lock alone discards it.
        if boot.is_none() || stamped(&stamp, boot.as_deref()) {
            break shared;
        }
    };
    let kept: Arc<dyn std::any::Any + Send + Sync> = Arc::new(Kept { _lock: shared });
    Ok(cache
        .make_all(&placed)?
        .into_iter()
        .map(|path| Tree::new(path, Arc::clone(&kept), at.clone()))
        .collect())
}

/// a source with where its tree goes: its package's directory and its store path's base name.
struct Site<'a> {
    laid: &'a Laid,
    package: String,
    name: &'a str,
}

/// whether the cache was made in the boot `boot`.
fn stamped(stamp: &Path, boot: Option<&str>) -> bool {
    boot.is_some_and(|boot| fs::read(stamp).is_ok_and(|made| made == boot.as_bytes()))
}

/// the directory a package's trees are kept in, named for its id, which may hold any character.
fn package(id: &str) -> String {
    Sha256::digest(id.as_bytes()).to_hex()
}

struct Cache {
    trees: PathBuf,
    files: PathBuf,
    making: PathBuf,
}

impl Cache {
    fn tree(&self, placed: &Site<'_>) -> PathBuf {
        self.trees.join(&placed.package).join(placed.name)
    }

    fn make_all(&self, placed: &[Site<'_>]) -> Result<Vec<PathBuf>, RustError> {
        placed
            .par_iter()
            .map(|placed| {
                let tree = self.tree(placed);
                if fs::symlink_metadata(&tree).is_err() {
                    self.make(&tree, placed)?;
                }
                Ok(tree)
            })
            .collect()
    }

    /// discards every tree and stored file, which an earlier boot made and an unclean end may
    /// have torn.
    fn forget(&self) -> Result<(), RustError> {
        for dir in [&self.trees, &self.files, &self.making] {
            shikumi_tree::remove_tree(dir).map_err(failed(dir))?;
            fs::create_dir_all(dir).map_err(failed(dir))?;
        }
        Ok(())
    }

    /// removes everything being made, and says whether there was any.
    fn clear_making(&self) -> Result<bool, RustError> {
        let mut any = false;
        for entry in fs::read_dir(&self.making).map_err(failed(&self.making))? {
            let path = entry.map_err(failed(&self.making))?.path();
            shikumi_tree::remove_tree(&path).map_err(failed(&path))?;
            any = true;
        }
        Ok(any)
    }

    /// removes every tree of `placed`'s packages but theirs, every package not in `workspace`,
    /// and every file only the removed trees linked, or, after a build that ended part way,
    /// every file no tree links.
    fn sweep(
        &self,
        placed: &[Site<'_>],
        workspace: &HashSet<String>,
        crashed: bool,
    ) -> Result<(), RustError> {
        let mut gone: Vec<PathBuf> = Vec::new();
        for entry in fs::read_dir(&self.trees).map_err(failed(&self.trees))? {
            let entry = entry.map_err(failed(&self.trees))?;
            if !workspace.contains(entry.file_name().to_string_lossy().as_ref()) {
                gone.push(entry.path());
            }
        }
        let mut gone: Vec<(PathBuf, Option<&str>)> =
            gone.into_iter().map(|package| (package, None)).collect();
        gone.extend(
            placed
                .iter()
                .map(|placed| (self.trees.join(&placed.package), Some(placed.name))),
        );
        let pruned: Vec<Pruned> = gone
            .par_iter()
            .map(|(package, kept)| prune(package, *kept))
            .collect::<Result<_, _>>()?;
        // a file several removed trees linked is named in each of their lists, and removed once.
        let mut unlinked: HashSet<String> = HashSet::new();
        let mut unknown = crashed;
        for pruned in pruned {
            match pruned {
                Pruned::Listed(names) => unlinked.extend(names),
                Pruned::Unknown => unknown = true,
            }
        }
        let unlinked: Vec<PathBuf> = if unknown {
            fs::read_dir(&self.files)
                .map_err(failed(&self.files))?
                .map(|entry| entry.map(|entry| entry.path()).map_err(failed(&self.files)))
                .collect::<Result<_, _>>()?
        } else {
            unlinked.iter().map(|name| self.files.join(name)).collect()
        };
        unlinked
            .par_iter()
            .try_for_each(|path| remove_unlinked(path))
    }

    /// makes `placed`'s tree at `tree`, its files linked from the files, and its list beside
    /// it. another build that made the same tree first leaves this one's to go.
    fn make(&self, tree: &Path, placed: &Site<'_>) -> Result<(), RustError> {
        let parent = tree.parent().expect("a tree is in its package's directory");
        fs::create_dir_all(parent).map_err(failed(parent))?;
        let making = self.making.join(placed.name);
        let (temp, ()) = shikumi_stat::fresh(&making, Temporary::Making, |at| fs::create_dir(at))
            .map_err(failed(&making))?;
        let made = (|| {
            // a package can hold thousands of files, and an edit copies only those it changed.
            let stored: Vec<Option<String>> = placed
                .laid
                .files
                .par_iter()
                .map(|file| match &file.entry {
                    Entry::File { digest, executable } => {
                        self.stored(&file.disk, digest, *executable).map(Some)
                    }
                    Entry::Symlink { .. } => Ok(None),
                })
                .collect::<Result<_, _>>()?;
            let mut linked: BTreeSet<String> = BTreeSet::new();
            for index in nar_order(&placed.laid.files) {
                let (file, stored) = (&placed.laid.files[index], stored[index].clone());
                let at = temp.join(&file.path);
                let mut missing: Vec<&Path> = Vec::new();
                for dir in at.ancestors().skip(1).take_while(|dir| *dir != temp) {
                    if fs::symlink_metadata(dir).is_ok() {
                        break;
                    }
                    missing.push(dir);
                }
                for dir in missing.into_iter().rev() {
                    fs::create_dir(dir).map_err(failed(dir))?;
                }
                match &file.entry {
                    Entry::File { .. } => {
                        let name = stored.expect("a file's copy is stored above");
                        link(&self.files.join(&name), &at)?;
                        linked.insert(name);
                    }
                    Entry::Symlink { target } => {
                        std::os::unix::fs::symlink(target, &at).map_err(failed(&at))?;
                    }
                }
            }
            let list = tree.with_file_name(format!("{}{LIST}", placed.name));
            let mut listed = String::new();
            for name in &linked {
                listed.push_str(name);
                listed.push('\n');
            }
            let (listing, mut file) =
                shikumi_stat::fresh(&making, Temporary::Making, |at| File::create_new(at))
                    .map_err(failed(&making))?;
            io::Write::write_all(&mut file, listed.as_bytes()).map_err(failed(&listing))?;
            fs::rename(&listing, &list).map_err(failed(&list))?;
            Ok::<_, RustError>(())
        })();
        // a tree that failed stays where it was being made, holding the files it stored, for the
        // next build that holds the lock alone, which removes it and then every stored file no
        // tree links, as it does a crashed build's.
        made.and_then(|()| match fs::rename(&temp, tree) {
            Ok(()) => Ok(()),
            Err(_) if fs::symlink_metadata(tree).is_ok() => {
                shikumi_tree::remove_tree(&temp).map_err(failed(&temp))
            }
            Err(error) => Err(failed(tree)(error)),
        })
    }

    /// the name in the files of the file with `digest`'s bytes, copied from `disk` if it isn't
    /// there yet and held to the digest as it's copied: a file changed since its source was
    /// addressed is refused, since its tree would show other bytes than the address says.
    fn stored(&self, disk: &Path, digest: &Sha256, executable: bool) -> Result<String, RustError> {
        let name = stored_name(digest, executable);
        let at = self.files.join(&name);
        if fs::symlink_metadata(&at).is_ok() {
            return Ok(name);
        }
        let changed = || {
            RustError::Workspace(format!(
                "{} changed after it was read for its source; build again",
                disk.display()
            ))
        };
        let making = self.making.join(&name);
        let (temp, to) = shikumi_stat::fresh(&making, Temporary::Making, |at| File::create_new(at))
            .map_err(failed(&making))?;
        let copied = (|| {
            // opened without waiting, so a file turned into a pipe since it was read is refused
            // as changed rather than read from until something writes to it.
            let mut from = File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(disk)
                .map_err(failed(disk))?;
            if !from.metadata().map_err(failed(disk))?.is_file() {
                return Err(changed());
            }
            let mut to = Hashing::new(to);
            io::copy(&mut from, &mut to).map_err(failed(disk))?;
            let (got, _, to) = to.finish();
            if got != *digest {
                return Err(changed());
            }
            let mode = if executable { 0o555 } else { 0o444 };
            to.set_permissions(fs::Permissions::from_mode(mode))
                .map_err(failed(&temp))?;
            // linked in rather than renamed over, so a stored file is never replaced: a build
            // linking it into a tree while another's copy took its name would find its inode
            // with no links left, and Linux refuses to link that.
            match fs::hard_link(&temp, &at) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                    Err(failed(&at)(error))
                }
                _ => Ok(()),
            }
        })();
        let _ = fs::remove_file(&temp);
        copied.map(|()| name)
    }
}

/// the indices of `files` in the order a NAR holds them: depth first, each directory's entries
/// by name. a tree is made in this order, as Nix unpacks a store path, so a filesystem that lists
/// a directory in the order its entries were made, as btrfs does, lists the tree as it lists the
/// store path, and a build script that lists its source reads the same under both executors. a
/// laid source is sorted by its paths' bytes, where `src/unicode.h` comes before
/// `src/unicode/arabic.h`, since `.` sorts before `/`; a NAR has the directory `unicode` first.
fn nar_order(files: &[Placed]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|&a, &b| Path::new(&files[a].path).cmp(Path::new(&files[b].path)));
    order
}

/// what removing a package directory's trees left in the files to check.
enum Pruned {
    /// the names of the stored files the removed trees' lists say they linked.
    Listed(Vec<String>),
    /// a removed tree had no list, or one that doesn't parse as stored files' names, so only a
    /// check of every stored file finds what it linked.
    Unknown,
}

/// the name in the files of the file with `digest`'s bytes, executable or not.
fn stored_name(digest: &Sha256, executable: bool) -> String {
    format!("{}{}", digest.to_hex(), if executable { "-x" } else { "" })
}

/// whether `name` is one [`stored_name`] gives, so a list's line joins the files to name a file in
/// them and nothing else.
fn is_stored_name(name: &str) -> bool {
    let hex = name.strip_suffix("-x").unwrap_or(name);
    hex.len() == 64
        && hex
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// removes every entry of the package directory `package` but the tree `kept` and its list, or
/// the whole directory with no `kept`, and says what the removed trees linked.
fn prune(package: &Path, kept: Option<&str>) -> Result<Pruned, RustError> {
    let entries = match fs::read_dir(package) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Pruned::Listed(Vec::new()));
        }
        Err(error) => return Err(failed(package)(error)),
    };
    let list = kept.map(|kept| format!("{kept}{LIST}"));
    let mut removed: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(failed(package))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if Some(name.as_str()) != kept && Some(name.as_str()) != list.as_deref() {
            removed.push((name, entry.path()));
        }
    }
    let lists: HashSet<&str> = removed
        .iter()
        .filter_map(|(name, _)| name.strip_suffix(LIST))
        .collect();
    let mut linked = Some(Vec::new());
    for (name, path) in &removed {
        match name.strip_suffix(LIST) {
            Some(_) => {
                let names = fs::read_to_string(path)
                    .ok()
                    .filter(|listed| listed.lines().all(is_stored_name));
                match (names, &mut linked) {
                    (Some(listed), Some(linked)) => {
                        linked.extend(listed.lines().map(str::to_owned));
                    }
                    _ => linked = None,
                }
            }
            None if !lists.contains(name.as_str()) => linked = None,
            None => {}
        }
    }
    for (_, path) in &removed {
        shikumi_tree::remove_tree(path).map_err(failed(path))?;
    }
    if kept.is_none() {
        shikumi_tree::remove_tree(package).map_err(failed(package))?;
    }
    Ok(linked.map_or(Pruned::Unknown, Pruned::Listed))
}

/// removes the stored file at `path` if no tree links it.
fn remove_unlinked(path: &Path) -> Result<(), RustError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.nlink() == 1 => fs::remove_file(path).map_err(failed(path)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(failed(path)(error)),
    }
}

/// `stored` at `at`, as a link, or as a copy once the file has as many links as its filesystem
/// takes.
fn link(stored: &Path, at: &Path) -> Result<(), RustError> {
    match fs::hard_link(stored, at) {
        Err(error) if error.kind() == io::ErrorKind::TooManyLinks => {
            fs::copy(stored, at).map(drop).map_err(failed(at))
        }
        linked => linked.map_err(failed(at)),
    }
}

fn failed(path: &Path) -> impl Fn(io::Error) -> RustError + '_ {
    move |error| RustError::Workspace(format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Placed;
    use shikumi_derivation::{References, StoreDir, StoreName};

    /// `files`, each a path, its bytes and whether it's executable, written under `root` and laid
    /// out as the source of the package `id`, with the address its NAR gives.
    fn laid_as(root: &Path, id: &str, files: &[(&str, &[u8], bool)]) -> (Laid, SourceAddress) {
        let mut placed = Vec::new();
        for &(path, bytes, executable) in files {
            let disk = root.join(id).join(path);
            fs::create_dir_all(disk.parent().unwrap()).unwrap();
            fs::write(&disk, bytes).unwrap();
            placed.push(Placed {
                path: path.to_owned(),
                key: path.to_owned(),
                disk,
                entry: Entry::File {
                    digest: Sha256::digest(bytes),
                    executable,
                },
            });
        }
        let laid = Laid {
            id: id.to_owned(),
            name: format!("{id}-0.1.0-source"),
            rel: String::new(),
            files: placed,
        };
        let address = StoreDir::default()
            .source_address(
                &StoreName::new(laid.name.clone()).unwrap(),
                laid.nar().unwrap().hash,
                References::default(),
            )
            .unwrap();
        (laid, address)
    }

    fn laid(root: &Path, files: &[(&str, &[u8], bool)]) -> (Laid, SourceAddress) {
        laid_as(root, "p", files)
    }

    // a tree is made in the order a NAR holds its entries, as tree-sitter v0.27.2's lib/src was
    // unpacked: the directory `unicode` and what's in it before the file `unicode.h`, though the
    // laid source's bytes order puts `unicode.h` first. a build script listing the tree on a
    // filesystem that lists in creation order then reads what it reads from the store path.
    #[test]
    fn a_tree_is_made_in_its_nar_s_order() {
        let dir = tempfile::tempdir().unwrap();
        let (laid, _) = laid(
            dir.path(),
            &[
                ("src/ts_assert.h", b"a", false),
                ("src/unicode.h", b"b", false),
                ("src/unicode/arabic.h", b"c", false),
                ("src/unicode/umachine.h", b"d", false),
                ("src/wasm-stdlib/x.h", b"e", false),
                ("src/wasm_store.c", b"f", false),
            ],
        );
        let made: Vec<&str> = nar_order(&laid.files)
            .into_iter()
            .map(|index| laid.files[index].path.as_str())
            .collect();
        assert_eq!(
            made,
            [
                "src/ts_assert.h",
                "src/unicode/arabic.h",
                "src/unicode/umachine.h",
                "src/unicode.h",
                "src/wasm-stdlib/x.h",
                "src/wasm_store.c",
            ]
        );
    }

    fn inode(path: &Path) -> u64 {
        fs::symlink_metadata(path).unwrap().ino()
    }

    fn nar_hash(tree: &Path) -> Sha256 {
        let mut hashing = Hashing::new(io::sink());
        shikumi_derivation::dump_into(tree, &mut hashing).unwrap();
        hashing.finish().0
    }

    fn count(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    // a tree holds its source's NAR exactly, so the store gets the bytes its address says; an
    // edit's tree links every file the edit didn't change from the one it replaces and copies
    // only the edited one, and the replaced tree goes once nothing holds the lock beside it.
    #[test]
    fn an_edit_s_tree_links_what_it_didn_t_change_and_holds_its_nar() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let files: [(&str, &[u8], bool); 3] = [
            ("src/lib.rs", b"pub fn a() {}\n", false),
            ("src/b.rs", b"pub fn b() {}\n", false),
            ("run.sh", b"#!/bin/sh\n", true),
        ];
        let (first, first_at) = laid(checkout.path(), &files);
        let trees = keep(caches.path(), &[(&first, &first_at)], &["p"]).unwrap();
        let before = trees[0].path().to_owned();
        assert_eq!(nar_hash(&before), first.nar().unwrap().hash);
        let lib = inode(&before.join("src/lib.rs"));
        drop(trees);
        let mut edited = files;
        edited[1].1 = b"pub fn b() -> u8 { 1 }\n";
        let (second, second_at) = laid(checkout.path(), &edited);
        let trees = keep(caches.path(), &[(&second, &second_at)], &["p"]).unwrap();
        let after = trees[0].path();
        assert_eq!(nar_hash(after), second.nar().unwrap().hash);
        assert_eq!(
            inode(&after.join("src/lib.rs")),
            lib,
            "an unchanged file was copied"
        );
        assert!(!before.exists(), "the replaced tree was kept");
        assert_eq!(
            count(&caches.path().join(FILES)),
            3,
            "the edited file's old bytes were kept, or a file twice"
        );
    }

    // a tree another build's plan still shows isn't swept, and goes once that build lets go.
    #[test]
    fn a_tree_another_build_holds_is_kept_until_it_lets_go() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (first, first_at) = laid(checkout.path(), &[("a.rs", b"a", false)]);
        let held = keep(caches.path(), &[(&first, &first_at)], &["p"]).unwrap();
        let (second, second_at) = laid(checkout.path(), &[("a.rs", b"b", false)]);
        drop(keep(caches.path(), &[(&second, &second_at)], &["p"]).unwrap());
        assert!(held[0].path().exists(), "a tree a build holds was swept");
        let first_tree = held[0].path().to_owned();
        drop(held);
        drop(keep(caches.path(), &[(&second, &second_at)], &["p"]).unwrap());
        assert!(!first_tree.exists(), "a tree nothing names was kept");
    }

    // a file that changed after its source was addressed is refused, naming it, and leaves no
    // tree and nothing under a digest's name; what it was making stays for the next sweep.
    #[test]
    fn a_file_changed_after_its_source_was_addressed_is_refused() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (laid, address) = laid(checkout.path(), &[("a.rs", b"before", false)]);
        fs::write(checkout.path().join("p/a.rs"), b"after").unwrap();
        let refused = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap_err();
        assert!(refused.to_string().contains("a.rs changed"), "{refused}");
        assert_eq!(count(&caches.path().join(FILES)), 0);
        let package = caches.path().join(TREES).join(package("p"));
        assert!(!package.exists() || count(&package) == 0, "a tree was left");
    }

    // builds of different selections keep each other's trees: building `a`, then `b`, then `a`
    // again finds `a`'s tree where the first build left it, and copies nothing.
    #[test]
    fn a_build_of_another_selection_keeps_this_one_s_trees() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, a_at) = laid_as(checkout.path(), "a", &[("lib.rs", b"a", false)]);
        let (b, b_at) = laid_as(checkout.path(), "b", &[("lib.rs", b"b", false)]);
        let workspace = ["a", "b"];
        let first = keep(caches.path(), &[(&a, &a_at)], &workspace).unwrap();
        let (tree, file) = (
            first[0].path().to_owned(),
            inode(&first[0].path().join("lib.rs")),
        );
        drop(first);
        drop(keep(caches.path(), &[(&b, &b_at)], &workspace).unwrap());
        assert!(tree.exists(), "building another selection removed a's tree");
        let again = keep(caches.path(), &[(&a, &a_at)], &workspace).unwrap();
        assert_eq!(again[0].path(), tree);
        assert_eq!(
            inode(&tree.join("lib.rs")),
            file,
            "a's file was copied again"
        );
    }

    // a package the workspace doesn't have loses its trees, and their files go with them.
    #[test]
    fn a_package_the_workspace_dropped_loses_its_trees() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, a_at) = laid_as(checkout.path(), "a", &[("lib.rs", b"a", false)]);
        let (b, b_at) = laid_as(checkout.path(), "b", &[("lib.rs", b"b", false)]);
        let gone = keep(caches.path(), &[(&a, &a_at)], &["a", "b"]).unwrap()[0]
            .path()
            .to_owned();
        drop(keep(caches.path(), &[(&b, &b_at)], &["b"]).unwrap());
        assert!(!gone.exists(), "a dropped package's tree was kept");
        assert_eq!(count(&caches.path().join(FILES)), 1, "its file was kept");
    }

    // a tree's files are read-only, and the trees go with whatever removes a worktree: `rm -r`
    // of the caches succeeds.
    #[test]
    fn a_tree_s_files_are_read_only_and_its_caches_remove_like_a_checkout() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (laid, address) = laid(checkout.path(), &[("src/deep/lib.rs", b"x", false)]);
        let trees = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap();
        let file = trees[0].path().join("src/deep/lib.rs");
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o444
        );
        drop(trees);
        let removed = std::process::Command::new("rm")
            .arg("-r")
            .arg("-f")
            .arg(caches.path())
            .output()
            .unwrap();
        assert!(
            removed.status.success(),
            "{}",
            String::from_utf8_lossy(&removed.stderr)
        );
    }

    // what a build that ended part way left being made goes with the next build that holds the
    // lock alone, with any file it stored that no tree links; a short copy it left is never
    // taken for the file, since only a whole copy gets a digest's name.
    #[test]
    fn what_a_build_left_part_way_goes_and_is_never_reused() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let bytes = b"pub fn whole() {}\n";
        let (laid, address) = laid(checkout.path(), &[("lib.rs", bytes, false)]);
        drop(keep(caches.path(), &[], &["p"]).unwrap());
        let making = caches.path().join(MAKING);
        let digest = Sha256::digest(bytes).to_hex();
        let (_, mut short) = shikumi_stat::fresh(&making.join(&digest), Temporary::Making, |at| {
            File::create_new(at)
        })
        .unwrap();
        io::Write::write_all(&mut short, &bytes[..4]).unwrap();
        let (half, ()) = shikumi_stat::fresh(&making.join("tree"), Temporary::Making, |at| {
            fs::create_dir(at)
        })
        .unwrap();
        fs::create_dir(half.join("src")).unwrap();
        let orphan = caches
            .path()
            .join(FILES)
            .join(Sha256::digest(b"orphan").to_hex());
        fs::write(&orphan, b"orphan").unwrap();
        let trees = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap();
        assert_eq!(fs::read(trees[0].path().join("lib.rs")).unwrap(), bytes);
        assert_eq!(count(&making), 0, "a leftover was kept");
        assert!(!orphan.exists(), "a file no tree links was kept");
    }

    // two builds making the same tree at once both end with it, whole, and nothing of either's
    // temporary left.
    #[test]
    fn two_builds_making_one_tree_at_once_both_get_it() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let files: Vec<(String, Vec<u8>)> = (0..200)
            .map(|i| {
                (
                    format!("src/m{i}.rs"),
                    format!("fn f{i}() {{}}\n").into_bytes(),
                )
            })
            .collect();
        let shaped: Vec<(&str, &[u8], bool)> = files
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice(), false))
            .collect();
        let (laid, address) = laid(checkout.path(), &shaped);
        let made = Cache {
            trees: caches.path().join(TREES),
            files: caches.path().join(FILES),
            making: caches.path().join(MAKING),
        };
        for dir in [&made.trees, &made.files, &made.making] {
            fs::create_dir_all(dir).unwrap();
        }
        let placed = Site {
            laid: &laid,
            package: package("p"),
            name: address.path().base_name(),
        };
        let barrier = std::sync::Barrier::new(2);
        let trees: Vec<PathBuf> = std::thread::scope(|scope| {
            let making = [(); 2].map(|()| {
                scope.spawn(|| {
                    barrier.wait();
                    made.make_all(std::slice::from_ref(&placed)).unwrap()
                })
            });
            making
                .into_iter()
                .flat_map(|making| making.join().unwrap())
                .collect()
        });
        assert_eq!(trees[0], trees[1]);
        assert_eq!(nar_hash(&trees[0]), laid.nar().unwrap().hash);
        assert_eq!(count(&made.making), 0, "a temporary was left");
    }

    /// the list beside `tree`.
    fn list_of(tree: &Path) -> PathBuf {
        tree.with_file_name(format!(
            "{}{LIST}",
            tree.file_name().unwrap().to_string_lossy()
        ))
    }

    // two files of one tree with the same bytes link one stored file, which the tree's list names
    // once, so the sweep that removes the tree removes that file once.
    #[test]
    fn a_tree_s_list_names_each_file_once() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (laid, address) = laid(
            checkout.path(),
            &[("a/mod.rs", b"", false), ("b/mod.rs", b"", false)],
        );
        let trees = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap();
        let listed = fs::read_to_string(list_of(trees[0].path())).unwrap();
        assert_eq!(listed.lines().count(), 1, "{listed:?}");
    }

    // many packages that share a file and leave the workspace at once go in one sweep, each of
    // their files removed once, so no removal finds another's already done.
    #[test]
    fn packages_sharing_a_file_leave_the_workspace_together() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ids: Vec<String> = (0..64).map(|n| format!("p{n}")).collect();
        let laid: Vec<(Laid, SourceAddress)> = ids
            .iter()
            .map(|id| laid_as(checkout.path(), id, &[("LICENSE", b"shared", false)]))
            .collect();
        let sources: Vec<(&Laid, &SourceAddress)> = laid.iter().map(|(l, a)| (l, a)).collect();
        let workspace: Vec<&str> = ids.iter().map(String::as_str).collect();
        drop(keep(caches.path(), &sources, &workspace).unwrap());
        let (kept, kept_at) = laid_as(checkout.path(), "q", &[("lib.rs", b"q", false)]);
        keep(caches.path(), &[(&kept, &kept_at)], &["q"]).unwrap();
        assert_eq!(
            count(&caches.path().join(FILES)),
            1,
            "a dropped package's file was kept"
        );
    }

    // a tree refused part way leaves what it stored for the next build that holds the lock alone,
    // which removes every stored file no tree links, so a refused build leaks nothing.
    #[test]
    fn what_a_refused_tree_stored_goes_with_the_next_build_alone() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (refused, refused_at) = laid(
            checkout.path(),
            &[("a.rs", b"stored", false), ("b.rs", b"before", false)],
        );
        fs::write(checkout.path().join("p/b.rs"), b"after").unwrap();
        keep(caches.path(), &[(&refused, &refused_at)], &["p"]).unwrap_err();
        let (good, good_at) = laid(
            checkout.path(),
            &[("a.rs", b"other", false), ("b.rs", b"after", false)],
        );
        let trees = keep(caches.path(), &[(&good, &good_at)], &["p"]).unwrap();
        assert_eq!(nar_hash(trees[0].path()), good.nar().unwrap().hash);
        assert_eq!(
            count(&caches.path().join(FILES)),
            2,
            "the refused tree's file was kept"
        );
        assert_eq!(
            count(&caches.path().join(MAKING)),
            0,
            "the refused tree was kept"
        );
    }

    // a checkout file turned into a pipe after it was read is refused as changed, at once, rather
    // than read from until something writes to it.
    #[test]
    fn a_file_turned_into_a_pipe_is_refused_not_waited_on() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (laid, address) = laid(checkout.path(), &[("a.rs", b"a", false)]);
        let disk = checkout.path().join("p/a.rs");
        fs::remove_file(&disk).unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(&disk)
            .status()
            .unwrap();
        assert!(made.success());
        let (tell, told) = std::sync::mpsc::channel();
        let caches_path = caches.path().to_owned();
        std::thread::spawn(move || {
            let _ = tell
                .send(keep(&caches_path, &[(&laid, &address)], &["p"]).map(|trees| trees.len()));
        });
        let kept = told
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the build waited on a pipe");
        let refused = kept.unwrap_err();
        assert!(refused.to_string().contains("a.rs changed"), "{refused}");
    }

    // another process's temporaries can carry the names this one's would, from a pid reused or
    // a pid namespace of its own: this build takes other names, and leaves those alone.
    #[test]
    fn a_temporary_named_as_this_build_s_would_be_is_neither_taken_nor_removed() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (held, held_at) = laid_as(checkout.path(), "h", &[("lib.rs", b"h", false)]);
        let holding = keep(caches.path(), &[(&held, &held_at)], &["h", "p"]).unwrap();
        let (laid, address) = laid(checkout.path(), &[("lib.rs", b"p", false)]);
        let making = caches.path().join(MAKING);
        // the name this process takes next, given and left unmade.
        let (probe, ()) = shikumi_stat::fresh(
            &making.join(address.path().base_name()),
            Temporary::Making,
            |_| Ok(()),
        )
        .unwrap();
        let probe = probe.to_string_lossy().into_owned();
        let (stem, next) = probe.rsplit_once('-').unwrap();
        let next: usize = next.parse().unwrap();
        let planted: Vec<PathBuf> = (next + 1..next + 65)
            .map(|count| PathBuf::from(format!("{stem}-{count}")))
            .collect();
        for dir in &planted {
            fs::create_dir(dir).unwrap();
            fs::write(dir.join("theirs"), b"theirs").unwrap();
        }
        let trees = keep(caches.path(), &[(&laid, &address)], &["h", "p"]).unwrap();
        assert_eq!(nar_hash(trees[0].path()), laid.nar().unwrap().hash);
        for dir in &planted {
            assert_eq!(
                fs::read(dir.join("theirs")).unwrap(),
                b"theirs",
                "{dir:?} was taken"
            );
        }
        drop(holding);
    }

    // a list is read only for the names of stored files: a line that names anything else, such as
    // a path outside the files, removes nothing, and the sweep falls back to every stored file no
    // tree links.
    #[test]
    fn a_list_line_that_isn_t_a_stored_file_s_name_removes_nothing_outside() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let outside = checkout.path().join("outside");
        fs::write(&outside, b"mine").unwrap();
        let (first, first_at) = laid(checkout.path(), &[("a.rs", b"one", false)]);
        let trees = keep(caches.path(), &[(&first, &first_at)], &["p"]).unwrap();
        let list = list_of(trees[0].path());
        drop(trees);
        let mut listed = fs::read_to_string(&list).unwrap();
        listed.push_str(&format!("{}\n", outside.display()));
        fs::set_permissions(&list, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&list, listed).unwrap();
        let (second, second_at) = laid(checkout.path(), &[("a.rs", b"two", false)]);
        keep(caches.path(), &[(&second, &second_at)], &["p"]).unwrap();
        assert!(
            outside.exists(),
            "a list's line removed a file outside the cache"
        );
        assert_eq!(
            count(&caches.path().join(FILES)),
            1,
            "the old tree's file was kept"
        );
    }

    // a list that can't be read, or a tree whose list is gone, neither fails the build nor keeps
    // the tree's files: the sweep removes every stored file no tree links.
    #[test]
    fn a_damaged_or_missing_list_neither_fails_the_build_nor_keeps_its_files() {
        for damage in ["unreadable", "missing"] {
            let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
            let (first, first_at) = laid(checkout.path(), &[("a.rs", b"one", false)]);
            let trees = keep(caches.path(), &[(&first, &first_at)], &["p"]).unwrap();
            let list = list_of(trees[0].path());
            drop(trees);
            if damage == "unreadable" {
                fs::set_permissions(&list, fs::Permissions::from_mode(0o644)).unwrap();
                fs::write(&list, [0xff, 0xfe, b'\n']).unwrap();
            } else {
                fs::remove_file(&list).unwrap();
            }
            for bytes in [&b"two"[..], &b"three"[..]] {
                let (next, next_at) = laid(checkout.path(), &[("a.rs", bytes, false)]);
                keep(caches.path(), &[(&next, &next_at)], &["p"])
                    .unwrap_or_else(|error| panic!("{damage}: {error}"));
            }
            assert_eq!(
                count(&caches.path().join(FILES)),
                1,
                "{damage}: a file was kept"
            );
        }
    }

    /// a source shaped as each of gen03's crates is: a manifest, a crate root and six modules.
    fn crate_files(id: &str, edit: u32) -> Vec<(String, Vec<u8>, bool)> {
        let mut files = vec![
            (
                "Cargo.toml".to_owned(),
                format!("[package]\nname = \"{id}\"\n").into_bytes(),
                false,
            ),
            (
                "src/lib.rs".to_owned(),
                (0..6)
                    .map(|m| format!("pub mod m{m};\n"))
                    .collect::<String>()
                    .into_bytes(),
                false,
            ),
        ];
        for module in 0..6 {
            let body = format!("pub fn f{module}() -> u32 {{ {edit} }}\n");
            files.push((format!("src/m{module}.rs"), body.into_bytes(), false));
        }
        files
    }

    // the cache is never synced file by file: a gen03-shaped workspace's first keep, 240
    // crates, and an edit of its hub crate's module make no sync at all, counted from every
    // thread the keep runs on.
    #[test]
    fn a_gen03_shaped_first_keep_and_hub_edit_sync_nothing() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ids: Vec<String> = (0..240).map(|n| format!("c{n}")).collect();
        let workspace: Vec<&str> = ids.iter().map(String::as_str).collect();
        let lay = |edit: u32| -> Vec<(Laid, SourceAddress)> {
            ids.iter()
                .map(|id| {
                    let files = crate_files(id, if id == "c0" { edit } else { 0 });
                    let shaped: Vec<(&str, &[u8], bool)> = files
                        .iter()
                        .map(|(path, bytes, executable)| {
                            (path.as_str(), bytes.as_slice(), *executable)
                        })
                        .collect();
                    laid_as(checkout.path(), id, &shaped)
                })
                .collect()
        };
        let synced = |laid: &[(Laid, SourceAddress)]| {
            let sources: Vec<(&Laid, &SourceAddress)> = laid.iter().map(|(l, a)| (l, a)).collect();
            let ((), counts) = shikumi_sandbox::count::count(|| {
                // a pool of the keep's own, whose threads end with it, so the count ends too.
                let pool = shikumi_parallel::rayon::ThreadPoolBuilder::new()
                    .num_threads(4)
                    .build()
                    .unwrap();
                drop(pool.install(|| keep(caches.path(), &sources, &workspace).unwrap()));
            })
            .unwrap();
            counts.get(shikumi_sandbox::count::Operation::Fsync)
        };
        let first = lay(0);
        assert_eq!(synced(&first), 0, "the first keep synced");
        let edited = lay(1);
        assert_eq!(synced(&edited), 0, "the hub edit's keep synced");
    }

    // a cache an earlier boot made is never trusted: a stored file that an unclean end left
    // short, under its digest's name and linked from its tree, is discarded with every tree, and
    // the next build's tree holds the checkout's bytes.
    #[test]
    fn a_tree_an_earlier_boot_left_torn_is_made_again() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let bytes = b"pub fn whole() {}\n";
        let (laid, address) = laid(checkout.path(), &[("lib.rs", bytes, false)]);
        let tree = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap()[0]
            .path()
            .to_owned();
        let stored = caches
            .path()
            .join(FILES)
            .join(stored_name(&Sha256::digest(bytes), false));
        fs::set_permissions(&stored, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(&stored, b"").unwrap();
        fs::write(caches.path().join(BOOT), b"an earlier boot").unwrap();
        let trees = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap();
        assert_eq!(trees[0].path(), tree);
        assert_eq!(
            fs::read(tree.join("lib.rs")).unwrap(),
            bytes,
            "the torn file was kept"
        );
        assert_eq!(nar_hash(&tree), laid.nar().unwrap().hash);
    }

    // within one boot the cache is kept: a second build finds the tree the first made and copies
    // nothing.
    #[test]
    fn a_tree_this_boot_made_is_kept() {
        let (checkout, caches) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (laid, address) = laid(checkout.path(), &[("lib.rs", b"x", false)]);
        let first = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap();
        let file = inode(&first[0].path().join("lib.rs"));
        drop(first);
        let again = keep(caches.path(), &[(&laid, &address)], &["p"]).unwrap();
        assert_eq!(
            inode(&again[0].path().join("lib.rs")),
            file,
            "the tree was made again"
        );
    }
}
